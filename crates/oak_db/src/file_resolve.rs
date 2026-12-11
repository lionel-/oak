use std::collections::HashSet;
use std::iter;
use std::ops::Deref;
use std::rc::Rc;
use std::slice;

use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::DefinitionId;
use oak_semantic::ScopeId;
use oak_semantic::UseId;

use crate::imports::attached_package_may_bind;
use crate::lookup_counts::count_work;
use crate::lookup_walk::Coverage;
use crate::lookup_walk::CursorLookup;
use crate::lookup_walk::ExportClaim;
use crate::lookup_walk::LookupWalk;
use crate::lookup_walk::PackageSupplier;
use crate::lookup_walk::Segment;
use crate::lookup_walk::Step;
use crate::lookup_walk::StopRule;
use crate::lookup_walk::Visit;
use crate::use_lookup::UseLookup;
use crate::Db;
use crate::Definition;
use crate::ExportEntry;
use crate::File;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;

/// What can supply a bare name at a position, from [`File::suppliers_at()`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupplierReport<'db> {
    /// The file's own context, then one path per sourcing context, each
    /// whole from the use's function-local bindings and parameters to the
    /// evidence that ends it. The contexts match those walked by
    /// [`File::resolve_at()`]. There is always at least one path.
    ///
    /// Every path starts with the use's non-file scopes. The own context
    /// then walks the loader environments, in their lookup order with this
    /// file's own top level at its load position, then its fallback layers.
    /// When this file's own top level may leave the name unbound, each
    /// sourcing context walks that top level, then its layers. The loader
    /// environments' other files aren't steps of a sourcing context, though
    /// the same file can be one of its layers in another role, as a file the
    /// sourcing file sources.
    ///
    /// When that top level binds the name on every path and the use is
    /// lazy, each file that sources this one at its top level gives one path:
    /// the non-file scopes, that file's end-of-file binding, then this file's
    /// own top level unless that binding binds the name on every path. The
    /// caller's binding comes first because the two top levels are one
    /// environment and the binding is its later state. Apart from those
    /// paths, only the own context is present when a non-file scope binds
    /// the name on every path, or when the own context reaches this file's
    /// own top level and it binds the name on every path: a sourcing context
    /// would hold only steps the own context ends with. When a loader sibling
    /// ended the own context before that top level and the top level binds
    /// the name on every path, each other sourcing file gives one path
    /// holding the non-file scopes and that top level.
    pub paths: SupplierPaths<'db>,
    /// A local eager attach could change this lookup. This includes missing
    /// package metadata; it is not proof of a competing supplier.
    pub uncertain_eager_attach: bool,
    /// The installed packages ([`Package::is_installed()`]) the paths'
    /// walks consulted, with their re-export chains, in first-encounter
    /// order. Pending sources in any of them can change
    /// the report.
    pub packages: Vec<Package>,
}

impl SupplierReport<'_> {
    /// Whether the resolver found a binding or evidence that one may exist.
    /// Uncertain evidence, such as a conditional export, counts even without a
    /// definition, as does a scope that binds the name with no definition
    /// resolved.
    ///
    /// `false` means none of the layers searched supplied evidence. It does
    /// not check whether the inputs to lookup were complete.
    pub fn has_evidence(&self) -> bool {
        self.paths.iter().any(|path| !path.suppliers.is_empty())
    }

    /// The package that supplies the bare name according to effect
    /// resolution's rule, which registry lookups by package name use. Like
    /// help, this passes over a package's possible bindings; unlike help, it
    /// also skips pattern exports and other evidence it can't check instead
    /// of declining, and any definition in user code gives `None`, possible
    /// or not.
    ///
    /// - An unresolved local eager attach that could change the answer gives `None`.
    /// - A definition in a scope or file layer, possible or not, gives
    ///   `None`: user code supplies the name. So does a scope that binds the
    ///   name with no definition resolved.
    /// - In each path, evidence that is not definite, pattern exports and
    ///   lazy data are skipped, as effect resolution skips a package layer
    ///   that doesn't certainly bind the name. The first other evidence names
    ///   the package at the end of its route, or the `importFrom()` source
    ///   when that package is unknown.
    /// - A path without such evidence is neutral. Paths that name different
    ///   packages give `None`.
    /// - When no path names a package, the result is `base`, which is
    ///   always on the search path, unless a consulted `base` with known
    ///   exports does not bind the name.
    pub fn supplying_package<'a>(&'a self, db: &'a dyn Db) -> Option<&'a str> {
        if self.uncertain_eager_attach {
            return None;
        }

        let mut supplier = None;
        for path in &self.paths {
            let Some(package) = alternative_package(db, path)? else {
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
            .paths
            .iter()
            .flat_map(|path| &path.suppliers)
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

/// The package that supplies the name in `path` for
/// [`SupplierReport::supplying_package()`]. `None` when a scope or file layer
/// supplies it, `Some(None)` when no package evidence counts.
fn alternative_package<'a>(db: &'a dyn Db, path: &'a SupplierPath<'_>) -> Option<Option<&'a str>> {
    for supplier in &path.suppliers {
        match &supplier.evidence {
            SupplierEvidence::Definitions { route, .. } if route.is_empty() => return None,
            _ if !supplier.ends_path() => {},
            SupplierEvidence::Definitions { route, .. } | SupplierEvidence::Exported { route } => {
                return Some(route.last().map(|package| package.name(db).as_str()));
            },
            SupplierEvidence::UnknownPackage { name } => return Some(Some(name.as_str())),
            // Never ends a path, so skipped by the guard above.
            SupplierEvidence::LazyData { .. } |
            SupplierEvidence::PatternExport { .. } |
            SupplierEvidence::ConditionalExport { .. } |
            SupplierEvidence::Unindexed { .. } => {},
        }
    }
    Some(None)
}

/// The paths of a [`SupplierReport`], never empty. Reads as a slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupplierPaths<'db>(Vec<SupplierPath<'db>>);

impl<'db> SupplierPaths<'db> {
    pub fn new(
        first: SupplierPath<'db>,
        rest: impl IntoIterator<Item = SupplierPath<'db>>,
    ) -> Self {
        Self(iter::once(first).chain(rest).collect())
    }
}

impl<'db> Deref for SupplierPaths<'db> {
    type Target = [SupplierPath<'db>];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'a, 'db> IntoIterator for &'a SupplierPaths<'db> {
    type Item = &'a SupplierPath<'db>;
    type IntoIter = slice::Iter<'a, SupplierPath<'db>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// One lookup path of a [`SupplierReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupplierPath<'db> {
    /// The file whose `source()` calls give this path, `None` for the
    /// file's own context.
    pub sourcing_file: Option<File>,
    /// Evidence in lookup order, up to and including the evidence of the
    /// first scope or layer that covers the name definitely
    /// ([`Supplier::ends_path()`]): one certainly in front of the use with
    /// definite evidence that binds the name on every path, that is
    /// definitions, an explicit or listed export, or an `importFrom()` of an
    /// unknown package. Empty when this path has no
    /// evidence about the name. A step that more than one path walks gives
    /// evidence on each, and each scope or layer lists every definition it
    /// reaches, even one an earlier entry lists, so the entry that ends the
    /// path alone shows whether its definitions agree.
    ///
    /// Other evidence is a possible binding and keeps the evidence behind it.
    /// A pattern export may not bind the name at all. Lazy data does not
    /// mask callees, since R's lookup for a call skips non-functions.
    /// [`SupplierEvidence::ConditionalExport`] and
    /// [`SupplierEvidence::Unindexed`] are never definite.
    pub suppliers: Vec<Supplier<'db>>,
}

/// Evidence about a name from one scope or layer of a lookup path.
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
    /// Whether this evidence ends its [`SupplierPath`]: definite evidence
    /// that binds the name, that is definitions, an explicit or listed
    /// export, or an `importFrom()` of an unknown package. A definite pattern
    /// export or lazy dataset doesn't, since the export may not bind the name
    /// and lazy data doesn't mask callees.
    pub fn ends_path(&self) -> bool {
        self.definite && self.evidence.binds_name()
    }
}

impl SupplierEvidence<'_> {
    /// Whether this kind of evidence binds the name: definitions, an
    /// explicit or listed export, or an `importFrom()` of an unknown package.
    /// Such evidence is definite when its step covers the name definitely,
    /// and then ends its path ([`Supplier::ends_path()`]).
    pub fn binds_name(&self) -> bool {
        matches!(
            self,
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
    /// Definitions reached in a scope or file layer (empty `route`) or
    /// through a package's exports, as [`Package::resolve()`] finds them.
    ///
    /// The list is empty for a scope that binds the name on every path
    /// though none of its definitions resolves. The scope still ends the
    /// path. At a use, this needs a `source()` import that resolves to
    /// nothing, which the resolver doesn't create today: it injects imports
    /// only for names the target file exports. A definition site with no
    /// definition gives the same evidence.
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
    ///
    /// [`ExportStatus::Explicit`]: crate::ExportStatus::Explicit
    /// [`ExportStatus::Listed`]: crate::ExportStatus::Listed
    Exported { route: Vec<Package> },
    /// The name is only a lazy dataset of an attached package. A bulk
    /// `import()` doesn't bring in lazy data, so it never reports this.
    LazyData { package: Package },
    /// The package can export the name only through `exportPattern()`
    /// ([`ExportStatus::Pattern`]) and its exports aren't known from fetched
    /// sources or export names ([`Package::exports_known()`]), so whether it
    /// binds the name is unknown. This evidence does not stop lookup.
    ///
    /// [`ExportStatus::Pattern`]: crate::ExportStatus::Pattern
    PatternExport { package: Package },
    /// A conditional `NAMESPACE` directive lists the name in
    /// [`Namespace::possible_exports`], but the package's export list is
    /// unavailable and no definition of the name resolves in its sources.
    /// When one does, the layer reports not-definite
    /// [`SupplierEvidence::Definitions`] instead, as a conditional write
    /// does. This evidence does not stop lookup.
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
    ///
    /// [`ExportStatus::Unrestricted`]: crate::ExportStatus::Unrestricted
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
    ///    [`Package::resolve`] with `Exported` visibility, and with
    ///    `Internal` visibility for a conditional export.
    ///
    /// Conditional bindings retain candidates from lower-priority layers;
    /// a definitely-bound layer ends lookup in that context. Unlike
    /// [`File::resolve_at()`], a layer without definitions never ends lookup,
    /// even when its package exports the name explicitly
    /// ([`StopRule::Definitions`]). This file's own exports are not a layer:
    /// they end lookup when the name is bound on every path, even with no
    /// definitions, as in a `source()` cycle, whose `exports()` fallback is
    /// empty. Files that source this one supply alternative contexts, which
    /// read this file's own exports even when a loader sibling hides them in
    /// step 1, unless an earlier step of the context ends it. When those
    /// exports may leave the name unbound, a context
    /// starts at them and goes on into step 3's layers. When they bind the
    /// name on every path, step 3 builds no layers: each file that sources
    /// this one at its top level gives a context that starts with that
    /// file's end-of-file exports, the later state of the environment the
    /// two files share, then this file's own exports unless the caller's
    /// bind the name on every path. Their results are unioned: two files
    /// sourcing the same target do not mask each other, and contexts
    /// converging on one binding (a shared sourced file, a search-path
    /// package) dedupe.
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
        // The end-of-file walk depends on `cross_file_layers()` and sibling
        // `exports()` projections, not the `no_eq` semantic index, so
        // position-only edits can backdate this query. Unlike the supplier
        // report, it records no packages, which would read each walked
        // package's `importFrom()` chain and root.
        let mut lookup = Lookup::new(db);
        LookupWalk::at_end_of_file(db, self, name, StopRule::Definitions).run(&mut lookup);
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
        match self.cursor_lookup(db, offset) {
            Some(CursorLookup::Use(use_lookup)) => resolve_lookup(use_lookup),
            Some(CursorLookup::DefinitionSite(definition)) => definition.into_iter().collect(),
            None => Vec::new(),
        }
    }

    /// Resolve the use at `(scope, use_id)` as [`File::resolve_at()`] resolves
    /// a cursor on it.
    pub(crate) fn resolve_use(
        self,
        db: &'db dyn Db,
        scope: ScopeId,
        use_id: UseId,
    ) -> Vec<Definition<'db>> {
        resolve_lookup(self.use_lookup(db, scope, use_id))
    }

    /// Report possible suppliers of the bare name at `offset`, grouped by
    /// the lookup contexts used by [`File::resolve_at()`]. Returns `None`
    /// when `offset` is not on a name.
    ///
    /// Unlike [`File::resolve_at()`], this reports evidence without a
    /// definition, from the same walk. Explicit exports and imports from
    /// unknown packages end an alternative's walk, while matching export
    /// patterns without sources are possible bindings that don't. Direct
    /// layers of a function-body sourcing call can contribute candidates
    /// without stopping lookup.
    ///
    /// Not tracked, like [`File::resolve_at()`], to avoid caching each offset.
    pub fn suppliers_at(self, db: &'db dyn Db, offset: TextSize) -> Option<SupplierReport<'db>> {
        let use_lookup = match self.cursor_lookup(db, offset)? {
            CursorLookup::Use(use_lookup) => use_lookup,
            CursorLookup::DefinitionSite(definition) => {
                // The site binds the name, so it ends the path even when no
                // definition resolves there.
                let supplier = Supplier {
                    evidence: SupplierEvidence::Definitions {
                        definitions: definition.into_iter().collect(),
                        route: Vec::new(),
                    },
                    definite: true,
                };
                return Some(SupplierReport {
                    paths: SupplierPaths::new(
                        SupplierPath {
                            sourcing_file: None,
                            suppliers: vec![supplier],
                        },
                        Vec::new(),
                    ),
                    uncertain_eager_attach: false,
                    packages: Vec::new(),
                });
            },
        };

        let mut projection = SupplierProjection::new(db, use_lookup.name());
        LookupWalk::at_use(use_lookup, StopRule::Coverage).run(&mut projection);
        Some(projection.into_report())
    }

    /// Return the definition at `(scope_id, def_id)`, or, for a `source()`
    /// import, the definitions it forwards to in the sourced file. Empty when
    /// the sourced file is unknown.
    pub fn resolve_definition(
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
    pub fn resolve_export(self, db: &'db dyn Db, name: Name<'db>) -> Vec<Definition<'db>> {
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

    /// Whether this file's end-of-file exports bind `name`, as a file layer
    /// of a lookup walk covers it: `binds` when [`File::resolve_export()`]
    /// gives a definition, and `bound` when one does and
    /// [`File::export_is_bound()`] holds.
    ///
    /// The walk reads this for a file layer's coverage instead of the
    /// definitions, so a reader that never asks for a step's candidates, such
    /// as the value reader, doesn't depend on the file's definition
    /// identities. An edit that changes them but not these two answers, as
    /// `x <- 1` to `if (cond) x <- 1 else x <- 1`, backdates here.
    ///
    /// In a `source()` cycle, `exports()` falls back to empty, so `binds` and
    /// `bound` are both false even when [`File::export_is_bound()`] holds.
    /// The file layer then has no candidates and doesn't cover the name, as
    /// with the definitions read directly. Reads only `resolve_export()` and
    /// `export_is_bound()`, which reach `exports()` and `semantic_index()`
    /// but no lookup walk, so it cannot take part in a cycle.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn export_binding(self, db: &'db dyn Db, name: Name<'db>) -> ExportBinding {
        let binds = !self.resolve_export(db, name).is_empty();
        let bound = binds && self.export_is_bound(db, name);
        ExportBinding { binds, bound }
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

/// What a file's end-of-file exports bind a name to, from
/// [`File::export_binding()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct ExportBinding {
    /// Some definition of the name resolves.
    pub(crate) binds: bool,
    /// Some definition resolves and the name is bound on every path through
    /// the file.
    pub(crate) bound: bool,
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

/// Goto's projection of a use's [`LookupWalk`]: every candidate of every
/// step, in lookup order.
fn resolve_lookup(use_lookup: UseLookup<'_>) -> Vec<Definition<'_>> {
    let mut lookup = Lookup::new(use_lookup.db());
    LookupWalk::at_use(use_lookup, StopRule::Coverage).run(&mut lookup);
    lookup.definitions
}

/// The candidates a lookup collects across steps.
pub(crate) struct Lookup<'db> {
    db: &'db dyn Db,
    definitions: Vec<Definition<'db>>,
}

impl<'db> Visit<'db> for Lookup<'db> {
    fn step(&mut self, step: Step<'db>) {
        self.add(step);
    }
}

impl<'db> Lookup<'db> {
    pub(crate) fn new(db: &'db dyn Db) -> Self {
        Self {
            db,
            definitions: Vec::new(),
        }
    }

    /// Add a step's candidates. A lexical scope's candidates are kept as the
    /// scope gives them, so two `source()` imports forwarding to the same
    /// definition list it twice. Later steps skip definitions already listed.
    fn add(&mut self, step: Step<'db>) {
        let segment = step.segment;
        let candidates = step.into_candidates(self.db);
        match segment {
            Segment::Lexical => self.definitions.extend(candidates),
            Segment::Alternative => self.extend(candidates),
        }
    }

    fn extend(&mut self, candidates: impl IntoIterator<Item = Definition<'db>>) {
        // `Vec::contains()` preserves lookup order; each layer yields few definitions.
        for def in candidates {
            if !self.definitions.contains(&def) {
                self.definitions.push(def);
            }
        }
    }
}

/// The supplier report's projection of a use's [`LookupWalk`]. Each path
/// gives one [`SupplierPath`], which starts with the lexical scopes'
/// evidence and stays empty when no step on it has evidence. A walk that
/// ends in the lexical scopes gives the file's own context alone.
pub(crate) struct SupplierProjection<'db> {
    db: &'db dyn Db,
    name: Name<'db>,
    /// The lexical scopes' evidence, which starts every path.
    lexical: Vec<Supplier<'db>>,
    /// The paths after the lexical scopes, without their evidence.
    paths: Vec<SupplierPath<'db>>,
    uncertain_eager_attach: bool,
    /// The installed packages ([`Package::is_installed()`]) on the re-export
    /// chains of the package steps visited so far, in first-encounter order.
    consulted: Vec<Package>,
}

impl<'db> Visit<'db> for SupplierProjection<'db> {
    const READ_CLAIMS: bool = true;

    fn step(&mut self, step: Step<'db>) {
        match step.segment {
            Segment::Lexical => self.add_lexical(step),
            Segment::Alternative => self.add_supplier(step),
        }
    }

    fn path(&mut self, sourcing_file: Option<File>) {
        self.paths.push(SupplierPath {
            sourcing_file,
            suppliers: Vec::new(),
        });
    }

    /// A reached gap adds no supplier but means a local eager attach could
    /// change the lookup.
    fn gap(&mut self) {
        self.uncertain_eager_attach = true;
    }
}

impl<'db> SupplierProjection<'db> {
    pub(crate) fn new(db: &'db dyn Db, name: Name<'db>) -> Self {
        Self {
            db,
            name,
            lexical: Vec::new(),
            paths: Vec::new(),
            uncertain_eager_attach: false,
            consulted: Vec::new(),
        }
    }

    fn add_lexical(&mut self, step: Step<'db>) {
        if let Some(supplier) = step_supplier(self.db, self.name, step, &mut self.consulted) {
            self.lexical.push(supplier);
        }
    }

    /// Add the evidence of a step of the current path. A possible attach
    /// adds its evidence like any step, without repeating evidence the path
    /// already lists, and makes the attach uncertain when its package
    /// supplies or may supply the name.
    fn add_supplier(&mut self, step: Step<'db>) {
        let possible_attach = step.possible_attach;
        let supplier = step_supplier(self.db, self.name, step, &mut self.consulted);
        if let Some(package) = possible_attach {
            self.uncertain_eager_attach |= supplier.is_some() ||
                attached_package_may_bind(self.db, package, self.name.text(self.db));
        }
        let Some(supplier) = supplier else {
            return;
        };
        let Some(path) = self.paths.last_mut() else {
            return;
        };
        if possible_attach.is_none() || !path.suppliers.contains(&supplier) {
            path.suppliers.push(supplier);
        }
    }

    /// The report, with the lexical scopes' evidence in front of each path.
    fn into_report(self) -> SupplierReport<'db> {
        let lexical = self.lexical;
        let with_lexical = |path: SupplierPath<'db>| SupplierPath {
            sourcing_file: path.sourcing_file,
            suppliers: lexical.iter().cloned().chain(path.suppliers).collect(),
        };
        let mut rest = self.paths.into_iter();
        let paths = match rest.next() {
            None => SupplierPaths::new(
                SupplierPath {
                    sourcing_file: None,
                    suppliers: lexical,
                },
                Vec::new(),
            ),
            Some(first) => SupplierPaths::new(with_lexical(first), rest.map(with_lexical)),
        };
        SupplierReport {
            paths,
            uncertain_eager_attach: self.uncertain_eager_attach,
            packages: self.consulted,
        }
    }
}

/// The evidence `step` gives about `name`. `None` when the step has none: no
/// definition resolves in a scope or file layer that doesn't cover the name
/// definitely, or the package's metadata says nothing about the name or
/// wasn't read.
fn step_supplier<'db>(
    db: &'db dyn Db,
    name: Name<'db>,
    step: Step<'db>,
    consulted: &mut Vec<Package>,
) -> Option<Supplier<'db>> {
    let coverage = step.coverage;
    let certain = step.certain;
    let evidence = step_evidence(db, name, step, consulted)?;
    let definite = match &evidence {
        // Evidence that binds the name is definite when the step covers it.
        evidence if evidence.binds_name() => coverage == Coverage::Definite,
        // The report's own classification, not the walk's coverage: a pattern
        // export or a lazy dataset of a certain step is definite evidence,
        // though it covers the name only possibly, since a pattern export
        // may not bind it and lazy data doesn't mask callees.
        SupplierEvidence::PatternExport { .. } | SupplierEvidence::LazyData { .. } => certain,
        // Conditional exports and unindexed layers.
        _ => false,
    };
    Some(Supplier { evidence, definite })
}

/// The report's evidence kind for `step`, with its route for a package step.
/// A package step's route starts from the supplier's re-export chain, which
/// is consulted ([`consult()`]) whether or not the step has evidence.
fn step_evidence<'db>(
    db: &'db dyn Db,
    name: Name<'db>,
    mut step: Step<'db>,
    consulted: &mut Vec<Package>,
) -> Option<SupplierEvidence<'db>> {
    let coverage = step.coverage;
    let package = step.package.take();
    let candidates = step.into_candidates(db);
    let Some(package_step) = package else {
        // Only a scope covers the name without candidates: it binds the name
        // on every path through writes none of which resolves. It ends the
        // path, so it stays as evidence with no definitions.
        if candidates.is_empty() && coverage != Coverage::Definite {
            return None;
        }
        return Some(SupplierEvidence::Definitions {
            definitions: candidates,
            route: Vec::new(),
        });
    };
    let package = match package_step.supplier {
        PackageSupplier::Package(package) => package,
        PackageSupplier::Missing(source) => {
            return Some(SupplierEvidence::UnknownPackage {
                name: source.to_string(),
            });
        },
    };
    let text = name.text(db).as_str();
    let chain = consult(db, package, text, consulted);

    if !candidates.is_empty() {
        let route = defining_route(db, chain, &candidates);
        return Some(SupplierEvidence::Definitions {
            definitions: candidates,
            route,
        });
    }

    let evidence = match package_step.claim? {
        ExportClaim::Explicit => match unknown_import_source(db, &chain, text) {
            Some(name) => SupplierEvidence::UnknownPackage { name },
            None => SupplierEvidence::Exported { route: chain },
        },
        ExportClaim::Listed => SupplierEvidence::Exported { route: chain },
        ExportClaim::Imported => SupplierEvidence::Exported {
            route: vec![package],
        },
        ExportClaim::Pattern => SupplierEvidence::PatternExport { package },
        ExportClaim::Unindexed => SupplierEvidence::Unindexed { package },
        ExportClaim::Conditional => SupplierEvidence::ConditionalExport { package },
        ExportClaim::LazyData => SupplierEvidence::LazyData { package },
    };
    Some(evidence)
}

/// Read `package`'s full re-export chain for `name` and record its installed
/// packages in `consulted`, in first-encounter order. The report records them
/// whether or not the step resolves the name, since pending sources in any of
/// them can change where resolution stops.
fn consult(
    db: &dyn Db,
    package: Package,
    name: &str,
    consulted: &mut Vec<Package>,
) -> Vec<Package> {
    // The export visibility of `Package::resolve()` here, so that an
    // unexported import does not extend the chain.
    let chain = package.reexport_chain(db, name, NamespaceVisibility::Exported);
    for member in &chain {
        if member.is_installed(db) && !consulted.contains(member) {
            consulted.push(*member);
        }
    }
    chain
}
