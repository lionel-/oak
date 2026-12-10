use std::collections::HashSet;
use std::rc::Rc;

use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::use_def_map::Bindings;
use oak_semantic::DefinitionId;
use oak_semantic::ScopeId;
use oak_semantic::UseId;

use crate::file_imports::CollationView;
use crate::file_imports::LookupLayer;
use crate::imports::attached_package_may_bind;
use crate::lookup_counts::count_work;
use crate::use_lookup::EnvironmentSource;
use crate::use_lookup::UseLookup;
use crate::Db;
use crate::Definition;
use crate::ExportEntry;
use crate::ExportStatus;
use crate::File;
use crate::ImportLayer;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;

/// What can supply a bare name at a position, from [`File::suppliers_at()`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupplierReport<'db> {
    /// Definitions searched before every alternative, in lookup order.
    /// Function-local bindings and parameters come first. File-scope
    /// definitions follow the loader environments' lookup order, with this
    /// file at its load position.
    pub prefix: Vec<Definition<'db>>,
    /// The file's own fallback context, unless the loader environments
    /// definitely bind the name, then the inherited sourcing alternatives unless
    /// the file itself definitely binds the name. The contexts match those
    /// walked by [`File::resolve_at()`].
    pub alternatives: Vec<SupplierAlternative<'db>>,
    /// A local eager attach could change this lookup. This includes missing
    /// package metadata; it is not proof of a competing supplier.
    pub uncertain_eager_attach: bool,
    /// The installed packages ([`Package::is_installed()`]) the alternatives'
    /// walks consulted, with their re-export chains, in first-encounter
    /// order. Pending sources in any of them can change
    /// the report.
    pub packages: Vec<Package>,
}

impl SupplierReport<'_> {
    /// Whether the resolver found a binding or evidence that one may exist.
    /// Uncertain evidence, such as a conditional export, counts even without a
    /// definition. A report with no alternatives means the prefix established
    /// a binding, even if no definition resolved.
    ///
    /// `false` means none of the layers searched supplied evidence. It does
    /// not check whether the inputs to lookup were complete.
    pub fn has_evidence(&self) -> bool {
        !self.prefix.is_empty() ||
            self.alternatives.is_empty() ||
            self.alternatives
                .iter()
                .any(|alternative| !alternative.suppliers.is_empty())
    }

    /// The package that supplies the bare name according to effect
    /// resolution's rule, which registry lookups by package name use. Unlike
    /// help candidates, this skips evidence that may not bind the name instead
    /// of declining.
    ///
    /// - An unresolved local eager attach that could change the answer gives `None`.
    /// - A definition in the prefix or in a file layer, or a binding the
    ///   prefix establishes, gives `None`: user code supplies the name.
    /// - In each alternative, evidence that is not definite, pattern
    ///   exports and lazy data are skipped, as effect resolution skips a
    ///   package layer that doesn't certainly bind the name. The first other
    ///   evidence names the package at the end of its route, or the
    ///   `importFrom()` source when that package is unknown.
    /// - An alternative without such evidence is neutral. Alternatives that
    ///   name different packages give `None`.
    /// - When no alternative names a package, the result is `base`, which is
    ///   always on the search path, unless a consulted `base` with known
    ///   exports does not bind the name.
    pub fn supplying_package<'a>(&'a self, db: &'a dyn Db) -> Option<&'a str> {
        if self.uncertain_eager_attach || !self.prefix.is_empty() || self.alternatives.is_empty() {
            return None;
        }

        let mut supplier = None;
        for alternative in &self.alternatives {
            let Some(package) = alternative_package(db, alternative)? else {
                continue;
            };
            match supplier {
                Some(previous) if previous != package => return None,
                _ => supplier = Some(package),
            }
        }
        if supplier.is_some() {
            return supplier;
        }

        let base_consulted = self
            .packages
            .iter()
            .any(|package| package.name(db) == "base");
        let base_unindexed = self
            .alternatives
            .iter()
            .flat_map(|alternative| &alternative.suppliers)
            .any(|supplier| {
                matches!(
                    supplier.evidence,
                    SupplierEvidence::Unindexed { package } if package.name(db) == "base"
                )
            });
        if base_consulted && !base_unindexed {
            return None;
        }
        Some("base")
    }
}

/// The package that supplies the name in `alternative` for
/// [`SupplierReport::supplying_package()`]. `None` when a file layer supplies
/// it, `Some(None)` when no package evidence counts.
fn alternative_package<'a>(
    db: &'a dyn Db,
    alternative: &'a SupplierAlternative<'_>,
) -> Option<Option<&'a str>> {
    for supplier in &alternative.suppliers {
        match &supplier.evidence {
            SupplierEvidence::Definitions { route, .. } if route.is_empty() => return None,
            _ if !supplier.definite => {},
            SupplierEvidence::Definitions { route, .. } | SupplierEvidence::Exported { route } => {
                return Some(route.last().map(|package| package.name(db).as_str()));
            },
            SupplierEvidence::UnknownPackage { name } => return Some(Some(name.as_str())),
            SupplierEvidence::LazyData { .. } |
            SupplierEvidence::PatternExport { .. } |
            SupplierEvidence::ConditionalExport { .. } |
            SupplierEvidence::Unindexed { .. } => {},
        }
    }
    Some(None)
}

/// One lookup alternative of a [`SupplierReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupplierAlternative<'db> {
    /// The file whose `source()` calls give this alternative, `None` for the
    /// file's own context.
    pub sourcing_file: Option<File>,
    /// Evidence in lookup order, up to and including the first entry for
    /// which [`Supplier::stops()`] is true. Empty when this alternative has
    /// no evidence about the name.
    pub suppliers: Vec<Supplier<'db>>,
}

/// Evidence about a name from one layer of a lookup alternative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supplier<'db> {
    pub evidence: SupplierEvidence<'db>,
    /// Whether the report treats this evidence as unconditional. False for
    /// conditional bindings and direct layers of function-body sourcing
    /// calls. Definite evidence can still leave the existence of a binding
    /// unknown, as a pattern export does.
    pub definite: bool,
}

impl Supplier<'_> {
    /// Whether this evidence covers the name definitely, so later layers can
    /// be omitted from this alternative's report. Coverage is definite for
    /// definite evidence that binds the name on every path: definitions, an
    /// explicit or listed export, or an `importFrom()` of an unknown package.
    ///
    /// Other evidence is a possible binding and keeps the candidates behind
    /// it. A pattern export may not bind the name at all. Lazy data does not
    /// mask callees, since R's lookup for a call skips non-functions.
    /// [`SupplierEvidence::ConditionalExport`] and
    /// [`SupplierEvidence::Unindexed`] are never definite.
    pub fn stops(&self) -> bool {
        self.definite &&
            matches!(
                self.evidence,
                SupplierEvidence::Definitions { .. } |
                    SupplierEvidence::Exported { .. } |
                    SupplierEvidence::UnknownPackage { .. }
            )
    }
}

/// The kinds of [`Supplier`] evidence.
///
/// A route runs from the layer's package toward the supplier, in resolution
/// lookup order ([`Package::reexport_chain()`]). It is `[pkg]` when `pkg`
/// defines or exports the name itself, or `[wrapper, donor]` when `wrapper`
/// re-exports `donor`'s binding through `importFrom()`. For an `importFrom()`
/// layer, the route starts at the imported package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupplierEvidence<'db> {
    /// Definitions reached in a file layer (empty `route`) or through a
    /// package's exports, as [`Package::resolve()`] finds them.
    Definitions {
        definitions: Vec<Definition<'db>>,
        route: Vec<Package>,
    },
    /// The layer's package exports the name explicitly
    /// ([`ExportStatus::Explicit`]) or lists it in its known export names
    /// ([`ExportStatus::Listed`]), as do the re-exporters along the route,
    /// but no definition resolves: sources not fetched yet or failed to
    /// fetch, or a binding created at run time. The route's last package is
    /// the `importFrom()` source and isn't checked for an export.
    ///
    /// For an `importFrom()` layer, the imported package also counts when
    /// its export is otherwise unknown without sources (a matching
    /// `exportPattern()`, or `base`), since R refuses to install the importer
    /// unless the source package exports the name.
    Exported { route: Vec<Package> },
    /// The name is only a lazy dataset of an attached package. A bulk
    /// `import()` doesn't bring in lazy data, so it never reports this.
    LazyData { package: Package },
    /// The package can export the name only through `exportPattern()`
    /// ([`ExportStatus::Pattern`]) and its exports aren't known from fetched
    /// sources or export names ([`Package::exports_known()`]), so whether it
    /// binds the name is unknown. This evidence does not stop lookup.
    PatternExport { package: Package },
    /// A conditional `NAMESPACE` directive lists the name in
    /// [`Namespace::possible_exports`], but the package's export list is
    /// unavailable. This evidence does not stop lookup.
    ///
    /// [`Namespace::possible_exports`]: oak_package_metadata::namespace::Namespace::possible_exports
    ConditionalExport { package: Package },
    /// An `importFrom()` entry binds the name from a package absent from
    /// the importer's environment. The entry comes from the layer itself or, when no
    /// definition resolves, the one at the end of a re-export route.
    UnknownPackage { name: String },
    /// `base` has no `NAMESPACE` ([`ExportStatus::Unrestricted`]) and its
    /// exports aren't known from fetched sources or export names
    /// ([`Package::exports_known()`]). Its generated stubs cover only
    /// primitives, so other bindings remain unknown. This evidence is never
    /// definite.
    Unindexed { package: Package },
}

#[salsa::tracked]
impl<'db> File {
    /// Resolve `name` against this file's lazy / end-of-file state.
    ///
    /// "Lazy" because this is the binding view a *function body* would see
    /// when it actually runs: by then the file has executed end-to-end, all
    /// `library()` calls have attached, and `source()` chains have been
    /// followed. We can't do full call-site analysis, so we over-approximate
    /// to the EOF state of the file.
    ///
    /// Lookup order:
    /// 1. Loader environments, child before parent, with each environment's
    ///    files in reverse load order. This file contributes its `exports()`
    ///    at its load position, including `source()`-forwarded entries.
    ///    Cycles in `source()` resolve to empty exports via `exports`'s `cycle_result`.
    /// 2. **`loader_fallback()`**: namespace imports, visible attaches, and the
    ///    search-path tail when the loader environments do not definitely bind
    ///    the name.
    /// 3. **`imports_by_sourcing_file()` walk**: one alternative per file that
    ///    sources it, each checked in priority order and the results unioned
    ///    across contexts. `File` siblings are checked via their
    ///    exports chain only (not their full `resolve`), to avoid the cycle
    ///    that recursing would create. `Package` and `From` layers call
    ///    [`Package::resolve`] with `Exported` visibility.
    ///
    /// Conditional bindings retain candidates from lower-priority layers;
    /// a definitely-bound layer ends lookup in that context. Files that source
    /// this one supply alternative contexts, whose results are unioned (see
    /// [`resolve_per_sourcing_file`]).
    ///
    /// Each returned `Definition` is keyed by `(file, scope, name)`, so
    /// downstream queries that only depend on identity stay cached across
    /// edits that shift the binding's source position. Consumers that need
    /// a position or the bound expression read `def.kind(db)` and project
    /// per-variant.
    ///
    /// Uses end-of-file visibility: every collation sibling and only
    /// unconditional top-level attaches are visible, including `library()`
    /// calls after the query's source position. [`File::resolve_at`] applies
    /// position-specific visibility.
    #[salsa::tracked(returns(clone))]
    pub fn resolve(self, db: &'db dyn Db, name: Name<'db>) -> Vec<Definition<'db>> {
        // Depend on `cross_file_layers()` and sibling `exports()` projections,
        // not the `no_eq` semantic index, so position-only edits can backdate
        // this query.
        // Recording packages would read each walked package's `importFrom()`
        // chain and root, dependencies this query's result doesn't need.
        let mut lookup = Lookup::default();
        let own_bound = self.export_is_bound(db, name);
        let own = self.resolve_export(db, name);
        let environment_bound = resolve_environments(
            db,
            self,
            CollationView::Deferred,
            name,
            &own,
            own_bound,
            &mut lookup,
        );
        if environment_bound && own_bound {
            return lookup.definitions;
        }
        if !environment_bound {
            resolve_import_layers(db, self.loader_fallback(db), name, &mut lookup);
        }
        if !own_bound {
            resolve_per_sourcing_file(db, self.imports_by_sourcing_file(db), name, &mut lookup);
        }
        lookup.definitions
    }

    /// Resolve the name at `offset` to its definition(s).
    ///
    /// Returns every binding that could reach the use, so a name defined on
    /// both arms of an `if`/`else` yields two. A cursor on a binding's own name
    /// resolves to that binding. Empty means no binding with a definition
    /// reaches the use: nothing binds the name, or the binding R finds has no
    /// definition, like a package export whose sources aren't available.
    ///
    /// Definitions come in lookup order, inner scopes and earlier layers
    /// first. Within one scope they come as the use-def map holds them, in
    /// source order, without singling out the one R would pick at runtime.
    /// [`File::visible_names_at()`] instead puts a scope's latest binding
    /// first.
    ///
    /// Not `#[salsa::tracked]` because keying on `(self, offset)` would
    /// balloon the cache. The `Definition` entities it returns are minted by
    /// the tracked [`File::definitions()`] and looked up via
    /// [`File::definition()`], so they stay cached and identity-stable even
    /// though this lookup isn't.
    pub fn resolve_at(self, db: &'db dyn Db, offset: TextSize) -> Vec<Definition<'db>> {
        let index = self.semantic_index(db);
        let Some((scope, use_id, _)) = index.use_at(offset) else {
            // Cursor on a binding's own name (a def site, not a use): jump to
            // it, like rust-analyzer / ty.
            let Some((scope, def_id, _)) = index.definition_at(offset) else {
                return Vec::new();
            };
            return self.definition(db, scope, def_id).into_iter().collect();
        };
        self.resolve_use(db, scope, use_id)
    }

    /// Resolve the use at `(scope, use_id)` as [`File::resolve_at()`] resolves
    /// a cursor on it.
    pub(crate) fn resolve_use(
        self,
        db: &'db dyn Db,
        scope: ScopeId,
        use_id: UseId,
    ) -> Vec<Definition<'db>> {
        let mut lookup = Lookup::default();
        let Prefix::Open {
            use_lookup,
            environment_bound,
            own_bound,
        } = lookup_prefix(db, self.use_lookup(db, scope, use_id), &mut lookup)
        else {
            return lookup.definitions;
        };
        let name = use_lookup.name();
        for (_, layers) in use_lookup.alternatives(!environment_bound, !own_bound) {
            for position in layers {
                count_work!(StepEvaluation);
                let Some((layer, certain)) = position.into_visible() else {
                    continue;
                };
                if resolve_visible_layer(db, &layer, certain, name, &mut lookup) {
                    break;
                }
            }
        }
        lookup.definitions
    }

    /// Report possible suppliers of the bare name at `offset`, grouped by
    /// the lookup contexts used by [`File::resolve_at()`]. Returns `None`
    /// when `offset` is not on a name.
    ///
    /// Unlike [`File::resolve_at()`], this reports evidence without a
    /// definition. Explicit exports and imports from unknown packages can stop
    /// an alternative's walk ([`Supplier::stops()`]), while matching export
    /// patterns without sources are possible bindings that don't. Direct layers of a function-body sourcing call can contribute
    /// candidates without stopping lookup.
    ///
    /// Not tracked, like [`File::resolve_at()`], to avoid caching each offset.
    pub fn suppliers_at(self, db: &'db dyn Db, offset: TextSize) -> Option<SupplierReport<'db>> {
        let mut lookup = Lookup::default();
        let prefix = self.lookup_prefix_at(db, offset, &mut lookup)?;
        let mut report = SupplierReport {
            prefix: lookup.definitions,
            alternatives: Vec::new(),
            uncertain_eager_attach: false,
            packages: Vec::new(),
        };
        let Prefix::Open {
            use_lookup,
            environment_bound,
            own_bound,
        } = prefix
        else {
            return Some(report);
        };

        let name = use_lookup.name();
        for (sourcing_file, layers) in use_lookup.alternatives(!environment_bound, !own_bound) {
            let suppliers = report_layers(db, layers, name, &mut report);
            report.alternatives.push(SupplierAlternative {
                sourcing_file,
                suppliers,
            });
        }
        Some(report)
    }

    /// Collect definitions searched before all fallback and sourcing
    /// alternatives. Returns `None` when `offset` is not on a name.
    fn lookup_prefix_at(
        self,
        db: &'db dyn Db,
        offset: TextSize,
        lookup: &mut Lookup<'db>,
    ) -> Option<Prefix<'db>> {
        let index = self.semantic_index(db);
        let Some((scope, use_id, _)) = index.use_at(offset) else {
            // Cursor on a binding's own name (a def site, not a use): jump to
            // it, like rust-analyzer / ty.
            let (scope, def_id, _) = index.definition_at(offset)?;
            lookup.extend(self.definition(db, scope, def_id));
            return Some(Prefix::Bound);
        };
        Some(lookup_prefix(
            db,
            self.use_lookup(db, scope, use_id),
            lookup,
        ))
    }

    /// Return the definition at `(scope_id, def_id)`, or, for a `source()`
    /// import, the definitions it forwards to in the sourced file.
    pub(crate) fn resolve_definition(
        self,
        db: &'db dyn Db,
        scope_id: ScopeId,
        def_id: DefinitionId,
    ) -> Vec<Definition<'db>> {
        let index = self.semantic_index(db);
        if let DefinitionKind::Import {
            file: target_url,
            name: forwarded,
            ..
        } = index.definitions(scope_id)[def_id].kind()
        {
            let Some(target) = db.file_by_path(&FilePath::from_url(target_url)) else {
                return Vec::new();
            };
            return target.resolve_export(db, Name::new(db, forwarded.as_str()));
        }
        self.definition(db, scope_id, def_id).into_iter().collect()
    }

    /// Walk this file's exports for `name`, chasing `source()`-forwarded
    /// `Import` entries through target exports until they land on `Local`
    /// definitions. Returns every definition the name reaches, so a name with
    /// two top-level bindings, or forwards from two different sourced files,
    /// yields all of them.
    ///
    /// Order follows `exports()`: entries are visited in definition order and
    /// imports are chased in place, so the last element is normally the
    /// binding R picks at runtime (statements run in order, last write wins).
    /// Several top-level locals collapse to one `Local` marker at the first
    /// one's position, so they come out grouped there rather than each at its
    /// own offset. When conditional locals sit on both sides of a conditional
    /// `source()`, the forwarded definitions then come after a local that
    /// runs later, and the last element isn't the latest write.
    ///
    /// Cycles resolve to empty via `exports`'s `cycle_result`.
    #[salsa::tracked(returns(clone))]
    pub(crate) fn resolve_export(self, db: &'db dyn Db, name: Name<'db>) -> Vec<Definition<'db>> {
        let mut results = Vec::new();

        // `visited` keys on `(file, name)` so each binding is minted once even
        // when several forwards converge on it, and so an `Import` cycle (which
        // `exports()`'s `cycle_result` already breaks) can't loop here. The
        // `Rc<str>` is cheap to clone (refcount bump).
        let mut visited: HashSet<(File, Rc<str>)> = HashSet::new();
        self.collect_exports(
            db,
            Rc::from(name.text(db).as_str()),
            &mut visited,
            &mut results,
        );

        results
    }

    /// Append every definition `name` reaches in `self`'s exports to `results`,
    /// in `exports()` order, recursing into `Import` forwards in place. See
    /// [`File::resolve_export`] for the ordering contract.
    fn collect_exports(
        self,
        db: &'db dyn Db,
        name: Rc<str>,
        visited: &mut HashSet<(File, Rc<str>)>,
        results: &mut Vec<Definition<'db>>,
    ) {
        if !visited.insert((self, name.clone())) {
            return;
        }

        let Some(entries) = self.exports(db).get(name.as_ref()) else {
            return;
        };

        for entry in entries {
            match entry {
                ExportEntry::Local => {
                    // The `Local` marker doesn't carry a `def_id`, so recover
                    // from the semantic index the file-scope `def_id`s still in
                    // effect once the file has run top to bottom, and mint each
                    // through the single site. Usually that's one def; a name
                    // still bound on several paths (both arms of a top-level
                    // `if`/`else`) fans out to several here.
                    //
                    // `exports()` also lists the `Import`-kind defs that
                    // `source()` emits at file scope. Skip them: they're the
                    // forwards already chased through the `Import` entries, and
                    // minting one here would add a bogus target at the empty
                    // `source()` call span.
                    let index = self.semantic_index(db);
                    for (def_id, def) in index.export(name.as_ref()) {
                        if matches!(def.kind(), DefinitionKind::Import { .. }) {
                            continue;
                        }
                        results.extend(self.definition(db, ScopeId::from(0), def_id));
                    }
                },

                ExportEntry::Import {
                    file,
                    name: forwarded,
                } => {
                    file.collect_exports(db, Rc::from(forwarded.as_str()), visited, results);
                },
            }
        }
    }
}

/// Both [`File::resolve_at()`] and [`File::suppliers_at()`] use this lexical
/// and loader prefix. Definite loader bindings suppress the own fallback,
/// while this file's definite top-level bindings suppress sourcing alternatives.
fn lookup_prefix<'db>(
    db: &'db dyn Db,
    use_lookup: UseLookup<'db>,
    lookup: &mut Lookup<'db>,
) -> Prefix<'db> {
    let file = use_lookup.file();
    for (scope, bindings) in use_lookup.lexical() {
        count_work!(StepEvaluation);
        lookup
            .definitions
            .extend(resolve_bindings(db, file, scope, bindings));
        if !bindings.may_be_unbound() {
            return Prefix::Bound;
        }
    }

    // Only this file's own definite bindings exclude sourcing contexts. A
    // later sibling can stop the environment walk before these are visited.
    let own_bound = use_lookup
        .top_level()
        .is_some_and(|bindings| !bindings.may_be_unbound());
    let name = use_lookup.name();
    let mut environment_bound = false;
    for source in use_lookup.environment() {
        count_work!(StepEvaluation);
        let bound = match source {
            EnvironmentSource::OwnTopLevel(bindings) => {
                lookup.extend(resolve_bindings(db, file, ScopeId::from(0), bindings));
                !bindings.may_be_unbound()
            },
            EnvironmentSource::Sibling(member) => {
                resolve_visible_layer(db, &ImportLayer::File(member), true, name, lookup)
            },
        };
        if bound {
            environment_bound = true;
            break;
        }
    }
    if environment_bound && own_bound {
        return Prefix::Bound;
    }
    Prefix::Open {
        use_lookup,
        environment_bound,
        own_bound,
    }
}

/// The definitions of `bindings` in `scope`, with `source()` imports
/// forwarded to the sourced file's definitions.
fn resolve_bindings<'db>(
    db: &'db dyn Db,
    file: File,
    scope: ScopeId,
    bindings: &Bindings,
) -> Vec<Definition<'db>> {
    bindings
        .definitions()
        .iter()
        .flat_map(|&def_id| file.resolve_definition(db, scope, def_id))
        .collect()
}

/// Walk loader environments without resolving the current file recursively.
/// Its contribution comes from the caller's position-specific reaching
/// definitions or EOF exports, not from a full-file lookup.
fn resolve_environments<'db>(
    db: &'db dyn Db,
    file: File,
    view: CollationView,
    name: Name<'db>,
    own: &[Definition<'db>],
    own_bound: bool,
    lookup: &mut Lookup<'db>,
) -> bool {
    let layers = file.cross_file_layers(db, view);
    for member in layers.environments.lookup_files() {
        if member == layers.current_file {
            lookup.extend(own.iter().copied());
            if own_bound {
                return true;
            }
        } else if resolve_import_layers(db, &[ImportLayer::File(member)], name, lookup) {
            return true;
        }
    }
    false
}

/// Resolve `name` against a single import layer, returning every definition it
/// reaches there. Shared by [`File::resolve`] and [`File::resolve_at`], which
/// each decide whether lookup continues past the layer. An empty result means
/// the layer has no definition, not that it doesn't bind the name: an
/// explicit export without sources or an `importFrom()` of a package that
/// isn't installed binds it, and goto stops there.
///
/// `File` siblings are chased through their exports only, not their full
/// `resolve`: recursing would walk the sibling's own imports, which include
/// *this* file, and salsa would cycle on any unbound name. Exports-only is also
/// what R's namespace semantics asks for, a package's namespace is the merged
/// exports of its collation files.
pub(crate) fn resolve_import_layer<'db>(
    db: &'db dyn Db,
    layer: &ImportLayer,
    name: Name<'db>,
) -> Vec<Definition<'db>> {
    // Reduce the layer to the package it binds `name` to, then resolve against
    // that package's exports. A `File` sibling is the exception, resolved
    // through its own exports chain.
    match layer {
        ImportLayer::File(file) => file.resolve_export(db, name),
        ImportLayer::SourcingFile(view) => view.binding(db, name).definitions,
        // Lazy data has no definition to resolve to, so import and attach
        // layers both resolve exports only.
        ImportLayer::Import(_) | ImportLayer::Package(_) | ImportLayer::From(_) => {
            match layer_package(db, layer, name) {
                Some(package) => package.resolve(db, name, NamespaceVisibility::Exported),
                None => Vec::new(),
            }
        },
    }
}

/// The package a NAMESPACE import, attach or search-path layer binds `name`
/// to. `None` for file layers, and for an `importFrom()` layer that doesn't
/// import `name` or imports it from a package absent from the importer's
/// environment.
fn layer_package(db: &dyn Db, layer: &ImportLayer, name: Name) -> Option<Package> {
    match layer {
        ImportLayer::File(_) | ImportLayer::SourcingFile(_) => None,
        ImportLayer::Import(package) | ImportLayer::Package(package) => Some(*package),
        ImportLayer::From(importer) => importer.import_source(db, name.text(db).as_str()),
    }
}

/// Resolve `name` in every context of [`File::imports_by_sourcing_file`] and
/// union the results.
///
/// Two files sourcing the same target do not mask each other: they provide
/// alternative contexts. Contexts converging on one binding (a shared sourced
/// file, a search-path package) dedupe.
fn resolve_per_sourcing_file<'db>(
    db: &'db dyn Db,
    contexts: &[Vec<ImportLayer>],
    name: Name<'db>,
    lookup: &mut Lookup<'db>,
) {
    for context in contexts {
        resolve_import_layers(db, context, name, lookup);
    }
}

/// Collect candidates until a layer definitely binds `name`. A conditional
/// file export cannot hide bindings from earlier files or parent environments.
/// Returns whether lookup stopped at a definitely-bound layer.
fn resolve_import_layers<'db>(
    db: &'db dyn Db,
    layers: &[ImportLayer],
    name: Name<'db>,
    lookup: &mut Lookup<'db>,
) -> bool {
    layers
        .iter()
        .any(|layer| resolve_lazy_layer(db, layer, name, lookup))
}

/// Resolve `name` in one layer for the tracked [`File::resolve()`]. Returns
/// whether lookup stops there. Unlike goto's [`resolve_visible_layer()`], a
/// layer that resolves no definition never stops lookup, even when its
/// package exports the name explicitly.
fn resolve_lazy_layer<'db>(
    db: &'db dyn Db,
    layer: &ImportLayer,
    name: Name<'db>,
    lookup: &mut Lookup<'db>,
) -> bool {
    count_work!(VisibleLayerResolution);
    let (definitions, definite) = layer_definitions(db, layer, name);
    if definitions.is_empty() {
        return false;
    }
    lookup.extend(definitions);
    definite
}

/// Resolve `name` in one layer for goto. Returns whether the layer covers the
/// name definitely, so lookup stops there: the layer is `certain` to be in
/// front of the use, and the report's evidence for it would stop the walk
/// ([`Supplier::stops()`]).
///
/// A package layer can cover the name without a definition: an explicit or
/// listed export whose sources aren't available, or an `importFrom()` of a
/// package that isn't installed. R finds the binding there, so goto offers
/// no deeper definition. Goto decides this from the export metadata
/// ([`undefined_layer_covers()`]) and builds no routes.
fn resolve_visible_layer<'db>(
    db: &'db dyn Db,
    layer: &ImportLayer,
    certain: bool,
    name: Name<'db>,
    lookup: &mut Lookup<'db>,
) -> bool {
    count_work!(VisibleLayerResolution);
    let (definitions, definite) = layer_definitions(db, layer, name);
    if definitions.is_empty() {
        return certain && undefined_layer_covers(db, layer, name);
    }
    lookup.extend(definitions);
    certain && definite
}

/// `name`'s definitions in `layer`, and whether they bind it on every path
/// through the layer, regardless of the layer's certainty. Package
/// definitions always do.
fn layer_definitions<'db>(
    db: &'db dyn Db,
    layer: &ImportLayer,
    name: Name<'db>,
) -> (Vec<Definition<'db>>, bool) {
    match file_layer_binding(db, layer, name) {
        Some(binding) => (binding.definitions, binding.definite),
        None => (resolve_import_layer(db, layer, name), true),
    }
}

/// What a file layer binds a name to, from [`file_layer_binding()`].
struct FileLayerBinding<'db> {
    definitions: Vec<Definition<'db>>,
    /// The name is bound on every path through the file, or to every call of
    /// a [`SourceCallView`](crate::SourceCallView). The layer's certainty is
    /// separate.
    definite: bool,
}

/// `name`'s definitions and boundness in a file layer: a sibling's
/// end-of-file exports, or a sourcing file's bindings at its calls. `None` for
/// package layers.
///
/// Callers skip a layer whose definitions are empty, even when the name is
/// bound there to an import that resolves to nothing. Effect resolution counts
/// such a name as bound.
fn file_layer_binding<'db>(
    db: &'db dyn Db,
    layer: &ImportLayer,
    name: Name<'db>,
) -> Option<FileLayerBinding<'db>> {
    match layer {
        ImportLayer::File(file) => {
            count_work!(FileLayerBinding);
            let definitions = file.resolve_export(db, name);
            // `export_is_bound()` is memoized per name, so it is read only for
            // a layer callers don't skip.
            let definite = !definitions.is_empty() && file.export_is_bound(db, name);
            Some(FileLayerBinding {
                definitions,
                definite,
            })
        },
        ImportLayer::SourcingFile(view) => {
            count_work!(FileLayerBinding);
            let binding = view.binding(db, name);
            let definite = binding.is_definite();
            Some(FileLayerBinding {
                definitions: binding.definitions,
                definite,
            })
        },
        ImportLayer::Import(_) | ImportLayer::Package(_) | ImportLayer::From(_) => None,
    }
}

/// Which alternatives remain after [`File::lookup_prefix_at()`].
enum Prefix<'db> {
    /// The prefix definitely binds the name, so no alternative is walked.
    Bound,
    Open {
        use_lookup: UseLookup<'db>,
        /// The loader environments definitely bind the name, so the file's own
        /// context isn't walked.
        environment_bound: bool,
        /// The file itself definitely binds the name, so the sourcing
        /// contexts aren't walked.
        own_bound: bool,
    },
}

/// Collect supplier evidence until [`Supplier::stops()`] is true. A layer
/// contributed by a function-body sourcing call cannot stop the walk.
/// `packages` records installed packages and their re-export chains
/// for tracking pending sources.
fn report_layers<'db>(
    db: &'db dyn Db,
    layers: Vec<LookupLayer>,
    name: Name<'db>,
    report: &mut SupplierReport<'db>,
) -> Vec<Supplier<'db>> {
    let mut suppliers = Vec::new();
    for position in layers {
        count_work!(StepEvaluation);
        let (layer, certain, possible_attach) = match position {
            LookupLayer::Import { layer, certain } => (layer, certain, None),
            LookupLayer::PossibleAttach(package) => {
                (ImportLayer::Package(package), false, Some(package))
            },
            LookupLayer::UnknownAttaches => {
                report.uncertain_eager_attach = true;
                continue;
            },
        };
        consult_packages(db, &layer, name, &mut report.packages);
        let supplier = layer_supplier(db, &layer, name);
        if let Some(package) = possible_attach {
            report.uncertain_eager_attach |=
                supplier.is_some() || attached_package_may_bind(db, package, name.text(db));
        }
        let Some(mut supplier) = supplier else {
            continue;
        };
        supplier.definite &= certain;
        let stops = supplier.stops();
        if possible_attach.is_none() || !suppliers.contains(&supplier) {
            suppliers.push(supplier);
        }
        if stops {
            break;
        }
    }
    suppliers
}

/// Like [`resolve_import_layer()`], but also reports exports and uncertain
/// bindings without definitions. Returns `None` when the layer has no
/// evidence about `name`.
fn layer_supplier<'db>(
    db: &'db dyn Db,
    layer: &ImportLayer,
    name: Name<'db>,
) -> Option<Supplier<'db>> {
    count_work!(LayerSupplier);
    if let Some(binding) = file_layer_binding(db, layer, name) {
        if binding.definitions.is_empty() {
            return None;
        }
        return Some(Supplier {
            evidence: SupplierEvidence::Definitions {
                definitions: binding.definitions,
                route: Vec::new(),
            },
            definite: binding.definite,
        });
    }

    match layer {
        // Answered by `file_layer_binding()`.
        ImportLayer::File(_) | ImportLayer::SourcingFile(_) => None,
        ImportLayer::Import(package) => package_supplier(db, *package, name, ExportAccess::Import),
        ImportLayer::Package(package) => package_supplier(db, *package, name, ExportAccess::Attach),
        ImportLayer::From(importer) => {
            let source = importer.imported_from(db).get(name.text(db).as_str())?;
            let Some(package) = importer.dependency(db, source) else {
                return Some(Supplier {
                    evidence: SupplierEvidence::UnknownPackage {
                        name: source.clone(),
                    },
                    definite: true,
                });
            };
            package_supplier(db, package, name, ExportAccess::ImportFrom)
        },
    }
}

/// Whether a layer that resolves no definition of `name` still covers it
/// definitely, as [`layer_supplier()`]'s evidence would, but from the export
/// metadata alone ([`ExportClaim::covers()`]), without routes. False for
/// file layers.
fn undefined_layer_covers(db: &dyn Db, layer: &ImportLayer, name: Name) -> bool {
    let text = name.text(db).as_str();
    let covers = |package: Package, access: ExportAccess| {
        export_claim(db, package, text, access).is_some_and(ExportClaim::covers)
    };
    match layer {
        ImportLayer::File(_) | ImportLayer::SourcingFile(_) => false,
        ImportLayer::Import(package) => covers(*package, ExportAccess::Import),
        ImportLayer::Package(package) => covers(*package, ExportAccess::Attach),
        ImportLayer::From(importer) => {
            let Some(source) = importer.imported_from(db).get(text) else {
                return false;
            };
            match importer.dependency(db, source) {
                Some(package) => covers(package, ExportAccess::ImportFrom),
                // Reported as `SupplierEvidence::UnknownPackage`, which covers
                // the name.
                None => true,
            }
        },
    }
}

/// How a package layer reaches the package whose exports it searches.
#[derive(Clone, Copy)]
enum ExportAccess {
    /// A bulk `import()`, which doesn't bring in lazy data.
    Import,
    /// An attach, which also finds lazy datasets.
    Attach,
    /// An `importFrom()` of the name. R refuses to install the importer
    /// unless the package exports the name, so the import binds it even when
    /// the package's metadata alone can't confirm the export.
    ImportFrom,
}

/// What a package's export metadata says about a name when no definition
/// resolves, from [`export_claim()`].
#[derive(Clone, Copy)]
enum ExportClaim {
    /// [`ExportStatus::Explicit`], which can re-export an import.
    Explicit,
    /// [`ExportStatus::Listed`].
    Listed,
    /// An `importFrom()` of a pattern export or of unindexed `base`.
    Imported,
    Pattern,
    Unindexed,
    Conditional,
    LazyData,
}

impl ExportClaim {
    /// Whether the claim covers the name definitely when its layer is
    /// certainly in front of the use. This agrees with [`Supplier::stops()`]
    /// on the evidence [`package_supplier()`] builds from the claim: an
    /// explicit export becomes [`SupplierEvidence::Exported`] or, when its
    /// route ends at a package that isn't installed,
    /// [`SupplierEvidence::UnknownPackage`], which both cover the name.
    fn covers(self) -> bool {
        matches!(
            self,
            ExportClaim::Explicit | ExportClaim::Listed | ExportClaim::Imported
        )
    }
}

/// Classify `package`'s export metadata for `name`, read through `access`.
/// `None` when the metadata gives no evidence about `name`.
fn export_claim(
    db: &dyn Db,
    package: Package,
    name: &str,
    access: ExportAccess,
) -> Option<ExportClaim> {
    let exports_known = package.exports_known(db);
    let is_lazy_data = || {
        matches!(access, ExportAccess::Attach) &&
            package
                .lazy_data(db)
                .binary_search_by(|lazy| lazy.as_str().cmp(name))
                .is_ok()
    };
    // When the export list is known, it settles both presence and absence.
    let is_possible_export = || {
        package.export_names(db).is_none() &&
            package.namespace(db).possible_exports.contains_str(name)
    };
    let claim = match package.export_status(db, name) {
        ExportStatus::Explicit => ExportClaim::Explicit,
        ExportStatus::Listed => ExportClaim::Listed,
        ExportStatus::Pattern if !exports_known => ExportClaim::Pattern,
        ExportStatus::Unrestricted if !exports_known => ExportClaim::Unindexed,
        _ if is_possible_export() => ExportClaim::Conditional,
        _ if is_lazy_data() => ExportClaim::LazyData,
        _ => return None,
    };
    match (access, claim) {
        (ExportAccess::ImportFrom, ExportClaim::Pattern | ExportClaim::Unindexed) => {
            Some(ExportClaim::Imported)
        },
        _ => Some(claim),
    }
}

/// Query one name through [`Package::resolve()`] and
/// [`Package::export_status()`]. Enumerating [`Package::names()`] instead
/// would parse every file in each consulted package, even for a lookup miss.
fn package_supplier<'db>(
    db: &'db dyn Db,
    package: Package,
    name: Name<'db>,
    access: ExportAccess,
) -> Option<Supplier<'db>> {
    let text = name.text(db).as_str();
    let route = package.reexport_chain(db, text, NamespaceVisibility::Exported);

    let definitions = package.resolve(db, name, NamespaceVisibility::Exported);
    if !definitions.is_empty() {
        let route = defining_route(db, route, &definitions);
        return Some(Supplier {
            evidence: SupplierEvidence::Definitions { definitions, route },
            definite: true,
        });
    }

    let evidence = match export_claim(db, package, text, access)? {
        ExportClaim::Explicit => match unknown_import_source(db, &route, text) {
            Some(name) => SupplierEvidence::UnknownPackage { name },
            None => SupplierEvidence::Exported { route },
        },
        ExportClaim::Listed => SupplierEvidence::Exported { route },
        ExportClaim::Imported => SupplierEvidence::Exported {
            route: vec![package],
        },
        ExportClaim::Pattern => SupplierEvidence::PatternExport { package },
        ExportClaim::Unindexed => SupplierEvidence::Unindexed { package },
        ExportClaim::Conditional => SupplierEvidence::ConditionalExport { package },
        ExportClaim::LazyData => SupplierEvidence::LazyData { package },
    };
    let definite = !matches!(
        evidence,
        SupplierEvidence::Unindexed { .. } | SupplierEvidence::ConditionalExport { .. }
    );
    Some(Supplier { evidence, definite })
}

/// The package that the route's last hop re-exports `name` from, when that
/// package is absent from the last hop's environment.
/// [`Package::reexport_chain()`] stops there without recording the missing
/// package, so callers cannot distinguish this case from a local export
/// using the route alone.
fn unknown_import_source(db: &dyn Db, route: &[Package], name: &str) -> Option<String> {
    let last = route.last()?;
    if !last.export_status(db, name).follows_imports() {
        return None;
    }
    let source = last.imported_from(db).get(name)?;
    last.dependency(db, source)
        .is_none()
        .then(|| source.clone())
}

/// Keep the route only through the package holding a resolved definition.
/// [`Package::reexport_chain()`] uses metadata alone, so it can include hops
/// beyond a package that defines the name itself.
pub(crate) fn defining_route(
    db: &dyn Db,
    mut route: Vec<Package>,
    definitions: &[Definition<'_>],
) -> Vec<Package> {
    count_work!(DefiningRoute);
    let defines = |package: &Package| {
        definitions
            .iter()
            .any(|definition| definition.file(db).package(db) == Some(*package))
    };
    if let Some(position) = route.iter().position(defines) {
        route.truncate(position + 1);
    }
    route
}

/// What a lookup collects across layers.
#[derive(Default)]
struct Lookup<'db> {
    definitions: Vec<Definition<'db>>,
}

impl<'db> Lookup<'db> {
    fn extend(&mut self, candidates: impl IntoIterator<Item = Definition<'db>>) {
        // `Vec::contains()` preserves lookup order; each layer yields few definitions.
        for def in candidates {
            if !self.definitions.contains(&def) {
                self.definitions.push(def);
            }
        }
    }
}

/// Record the installed package `layer` resolves `name` through, plus its
/// full re-export chain. Pending sources can change where resolution stops.
fn consult_packages(db: &dyn Db, layer: &ImportLayer, name: Name, packages: &mut Vec<Package>) {
    count_work!(PackageConsultation);
    let Some(package) = layer_package(db, layer, name) else {
        return;
    };
    // Match `resolve_import_layer()`'s export visibility so an unexported
    // import does not extend the dependency chain.
    for package in package.reexport_chain(db, name.text(db), NamespaceVisibility::Exported) {
        if package.is_installed(db) && !packages.contains(&package) {
            packages.push(package);
        }
    }
}
