use std::collections::HashSet;
use std::iter;
use std::ops::Deref;
use std::rc::Rc;
use std::slice;

use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::FrameCoverage;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::DefinitionId;
use oak_semantic::ScopeId;
use oak_semantic::UseId;

use crate::file_imports::SourcingPath;
use crate::lookup_counts::count_work;
use crate::lookup_walk::Coverage;
use crate::lookup_walk::CursorLookup;
use crate::lookup_walk::LookupWalk;
use crate::lookup_walk::Segment;
use crate::lookup_walk::Step;
use crate::lookup_walk::StepSource;
use crate::lookup_walk::Visit;
use crate::package_resolve::Binding;
use crate::package_resolve::Condition;
use crate::package_resolve::Missing;
use crate::package_resolve::NoSite;
use crate::package_resolve::Origin;
use crate::package_resolve::PackageResolution;
use crate::use_lookup::UseLookup;
use crate::Db;
use crate::Definition;
use crate::ExportEntry;
use crate::File;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;

/// What can supply a bare name at a position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupplierReport<'db> {
    /// The file's own context, then one path per sourcing context, each
    /// whole from the use's function-local bindings and parameters to the
    /// evidence that ends it. There is always at least one path.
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
    /// A possible attach could change this lookup. This includes missing
    /// package metadata; it is not proof of a competing supplier.
    pub uncertain_attach: bool,
    /// The installed packages ([`Package::is_installed()`]) the paths'
    /// walks consulted, with their re-export chains, in first-encounter
    /// order. Pending sources in any of them can change
    /// the report.
    pub packages: Vec<Package>,
}

impl SupplierReport<'_> {
    /// Whether the resolver found a binding or evidence that one may exist.
    /// An unidentified environment counts even without a known binding, as
    /// do conditional exports and bindings with no resolved definition.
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
    /// This looks through an unidentified environment to find a candidate
    /// for argument hints or help.
    ///
    /// - A possible attach that could change the answer gives `None`.
    /// - A definition in a scope or file layer, possible or not, gives
    ///   `None`: user code supplies the name. So does a scope that binds the
    ///   name with no definition resolved.
    /// - Skip package evidence that leaves the path open, including patterns
    ///   and datasets in callee position. A shipped declaration names the
    ///   package even when the sites follow a re-export. Otherwise use the
    ///   package at the end of the route, the `importFrom()` source when that
    ///   package is unknown, or the package that supplies a dataset.
    /// - Without a declaration a terminating mixed re-export gives `None`:
    ///   its own definition and its import need not have the same supplier.
    /// - A path without such evidence is neutral. Paths that name different
    ///   packages give `None`.
    /// - With no definite supplier, the registry defaults to `base` unless
    ///   a consulted installation with known exports rules the name out.
    pub fn supplying_package<'a>(&'a self, db: &'a dyn Db) -> Option<&'a str> {
        if self.uncertain_attach {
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

        let base_consulted = self.packages.iter().any(|package| package.is_base(db));
        let base_unindexed = self
            .paths
            .iter()
            .flat_map(|path| &path.suppliers)
            .any(|supplier| matches!(supplier.evidence, SupplierEvidence::Unindexed { .. }));
        (!base_consulted || base_unindexed).then_some("base")
    }
}

/// The package that supplies the name in `path` for
/// [`SupplierReport::supplying_package()`]. `None` when a scope or file layer
/// supplies it, `Some(None)` when no package evidence counts. An unidentified
/// environment has no known binding, so lookup continues past it.
fn alternative_package<'a>(db: &'a dyn Db, path: &'a SupplierPath<'_>) -> Option<Option<&'a str>> {
    for supplier in &path.suppliers {
        if let Some(package) = supplier.declared_by.filter(|_| supplier.ends_path()) {
            return Some(Some(package.name(db)));
        }
        match &supplier.evidence {
            SupplierEvidence::Definitions { route, .. } if route.is_empty() => return None,
            _ if !supplier.ends_path() => {},
            SupplierEvidence::MixedReexport { .. } => return None,
            SupplierEvidence::LazyData { package, .. } => return Some(Some(package.name(db))),
            SupplierEvidence::Definitions { route, .. } | SupplierEvidence::Exported { route } => {
                return Some(route.last().map(|package| package.name(db).as_str()));
            },
            SupplierEvidence::UnknownPackage { name } => return Some(Some(name.as_str())),
            // Never ends a path, so skipped by the guard above.
            SupplierEvidence::UnidentifiedEnvironment |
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
    /// Evidence in lookup order through the first step that ends the path
    /// ([`Supplier::ends_path()`]). Each path lists all the
    /// definitions it reaches, even ones an earlier step already listed.
    /// A path with no evidence has an empty list.
    ///
    /// A pattern may not bind the name. An attached dataset binds a value
    /// use. For a callee it replaces any export in the attached environment
    /// but does not end the path (see [`UseLookup`]).
    /// Conditional exports and unindexed layers are never definite.
    pub suppliers: Vec<Supplier<'db>>,
}

/// Evidence about a name from one scope or layer of a lookup path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supplier<'db> {
    /// A declaration identifies the supplier independently of the route
    /// to the definitions used for navigation and help.
    pub declared_by: Option<Package>,
    pub evidence: SupplierEvidence<'db>,
    /// For binding evidence, whether the frame ends the path here. A
    /// definite write can leave a callee path open if any reaching member
    /// skips the frame. For other evidence, such as a matching pattern,
    /// certainty does not mean that the name is bound.
    pub definite: bool,
}

impl Supplier<'_> {
    /// Whether the walk stopped here. For binding evidence `definite`
    /// records the frame outcome. Other evidence, such as a known export
    /// pattern, can be certain without ending the path.
    pub fn ends_path(&self) -> bool {
        self.definite && self.evidence.binds_name()
    }
}

impl SupplierEvidence<'_> {
    /// Definitions, mixed re-exports, explicit and listed exports, named
    /// imports and base stub declarations bind the name. A dataset binds
    /// it in value position.
    /// Such evidence ends the path when definite ([`Supplier::ends_path()`]).
    pub fn binds_name(&self) -> bool {
        matches!(
            self,
            SupplierEvidence::Definitions { .. } |
                SupplierEvidence::MixedReexport { .. } |
                SupplierEvidence::Exported { .. } |
                SupplierEvidence::UnknownPackage { .. } |
                SupplierEvidence::LazyData { binds: true, .. }
        )
    }
}

/// The kinds of [`Supplier`] evidence.
///
/// A route runs from the layer's package toward the real sites, in resolution
/// lookup order ([`Package::reexport_chain()`]). It is `[pkg]` when `pkg`
/// defines or exports the name itself, or `[wrapper, donor]` when `wrapper`
/// re-exports `donor`'s binding through `importFrom()`. For an `importFrom()`
/// layer, the route starts at the imported package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupplierEvidence<'db> {
    /// An unidentified environment may supply the name. In typed reports
    /// this includes an unread attach or Depends list. It provides no site.
    UnidentifiedEnvironment,
    /// Definitions reached in a scope or file layer (empty `route`) or
    /// through a package's exports, including conditional directives.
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
    /// A conditional own write and an import can both supply the name.
    /// The layer binds it, but no one route identifies the supplier. The
    /// imported value need not have a known definition.
    MixedReexport { definitions: Vec<Definition<'db>> },
    /// An explicit or listed export or a matching `importFrom()` binds the
    /// name, but no definition resolves. A named import establishes the
    /// binding even when the donor's metadata cannot confirm the export.
    Exported { route: Vec<Package> },
    /// A lazy dataset of an attached package. `binds` is the walk's
    /// decision for this use, independent of the certainty of the attach.
    LazyData { package: Package, binds: bool },
    /// An `exportPattern()` matches ([`ExportStatus::Pattern`]) and the
    /// package's exports aren't known from fetched sources or export names
    /// ([`Package::exports_known()`]). The pattern may bind the name even
    /// if a conditional `export()` does not run. Lookup continues.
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
    /// The supplying package is known by name only: a declaration in the
    /// missing base's stub, or an `importFrom()` of an absent package,
    /// directly or at the end of a re-export route.
    UnknownPackage { name: String },
    /// `base` has no `NAMESPACE` ([`ExportStatus::Unrestricted`]) and its
    /// exports aren't known from fetched sources or export names
    /// ([`Package::exports_known()`]). The bundled stub does not declare
    /// the name and no generated file defines it. With no base package,
    /// this covers names the bundled stub does not declare. Never definite.
    ///
    /// [`ExportStatus::Unrestricted`]: crate::ExportStatus::Unrestricted
    Unindexed { package: Option<Package> },
}

#[salsa::tracked]
impl<'db> File {
    /// Untyped database probe at `offset`.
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
    #[cfg(any(test, feature = "fuzz"))]
    pub(crate) fn resolve_at(self, db: &'db dyn Db, offset: TextSize) -> Vec<Definition<'db>> {
        match self.cursor_lookup(db, offset) {
            Some(CursorLookup::Occurrence(lookups)) => resolve_lookup(lookups.ordinary()),
            Some(CursorLookup::DefinitionSite(definition)) => definition.into_iter().collect(),
            None => Vec::new(),
        }
    }

    /// Untyped lookup for replacement roots. These are value uses, never callees.
    pub(crate) fn resolve_use(
        self,
        db: &'db dyn Db,
        scope: ScopeId,
        use_id: UseId,
    ) -> Vec<Definition<'db>> {
        resolve_lookup(self.use_lookup(db, scope, use_id))
    }

    /// Test the fetch-hint rule alongside the typed readers, without
    /// exposing untyped lookup to the IDE.
    #[cfg(feature = "testing")]
    pub fn untyped_supplying_package_at(self, db: &'db dyn Db, offset: TextSize) -> Option<String> {
        self.suppliers_at(db, offset)?
            .supplying_package(db)
            .map(str::to_owned)
    }

    /// Untyped evidence for name existence and fetch demand. Neither
    /// depends on which bindings can be called.
    pub(crate) fn suppliers_at(
        self,
        db: &'db dyn Db,
        offset: TextSize,
    ) -> Option<SupplierReport<'db>> {
        Some(self.cursor_lookup(db, offset)?.suppliers_without_skipping())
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

impl Package {
    /// The route to a single supplier for a qualified name. The full
    /// [`Self::reexport_chain()`] remains relevant for pending sources.
    /// Only resolve definitions when an import can change attribution.
    pub fn supplying_route(
        self,
        db: &dyn Db,
        name: &str,
        visibility: NamespaceVisibility,
    ) -> Option<Vec<Package>> {
        let chain = self.reexport_chain(db, name, visibility);
        if visibility == NamespaceVisibility::Internal ||
            (chain.len() == 1 &&
                (!self.export_status(db, name).follows_imports() ||
                    !self.imported_from(db).contains_key(name)))
        {
            return Some(chain);
        }
        let sites = self.namespace_sites(db, Name::new(db, name), visibility);
        if sites.competing_import() {
            return None;
        }
        Some(defining_route(db, chain, sites.definitions()))
    }
}

/// Keep the route only through the package holding a resolved definition.
/// [`Package::reexport_chain()`] uses metadata alone, so it can include hops
/// beyond a package that defines the name itself.
fn defining_route(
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

impl<'db> SupplierReport<'db> {
    fn definition(definition: Option<Definition<'db>>) -> Self {
        // The site binds the name, so it ends the path even when no
        // definition resolves there.
        let supplier = Supplier {
            declared_by: None,
            evidence: SupplierEvidence::Definitions {
                definitions: definition.into_iter().collect(),
                route: Vec::new(),
            },
            definite: true,
        };
        SupplierReport {
            paths: SupplierPaths::new(
                SupplierPath {
                    sourcing_file: None,
                    suppliers: vec![supplier],
                },
                Vec::new(),
            ),
            uncertain_attach: false,
            packages: Vec::new(),
        }
    }
}

/// The raw sites reaching a use, with the evidence that cannot be
/// represented by a target. A replacement is itself a write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolution<'db> {
    pub definitions: Vec<Definition<'db>>,
    pub without_site: Option<NoSite<'db>>,
    /// A non-function write that can hide a callable write in the same frame.
    pub masking_write: Option<Definition<'db>>,
    /// A function lookup that applies at an argument reaches no definition
    /// site: no supplier may bind the name, or only suppliers without a site
    /// do. A new name could change which function it selects. Set by
    /// `oak_types::Resolver`, never by a walk.
    pub function_without_site: bool,
}

/// A covered scope or file step, before filtering its writes. The name
/// selects the binding to read at the end of a file or at a source call.
pub struct CalleeStep<'a, 'db> {
    pub name: Name<'db>,
    pub source: &'a StepSource<'db, PackageResolution<'db>>,
    pub definitions: &'a mut Vec<Definition<'db>>,
}

/// Result of classifying a loaded non-package step for navigation. The
/// classifier retains the callable candidates in the supplied vector.
pub struct CalleeWrites<'db> {
    pub callable: bool,
    pub falls_through: bool,
    pub skipped: Option<Definition<'db>>,
}

impl<'db> UseLookup<'db> {
    /// Project sites, asking the type layer to classify reaching writes.
    pub fn resolve_with(
        &self,
        mut classify: impl FnMut(CalleeStep<'_, 'db>) -> CalleeWrites<'db>,
    ) -> Resolution<'db> {
        let db = self.db();
        let mut reader = Classified {
            db,
            classify: move |step: CalleeStep<'_, 'db>| (classify(step), ()),
            inner: Lookup::new(db),
        };
        LookupWalk::at_use(self).run(&mut reader);
        reader.inner.result
    }
}

impl<'db> CursorLookup<'db> {
    /// Evidence for readers that treat any binding as a candidate, even
    /// a non-function in callee position.
    fn suppliers_without_skipping(self) -> SupplierReport<'db> {
        let lookup = match self {
            Self::Occurrence(lookups) => lookups.ordinary(),
            Self::DefinitionSite(definition) => return SupplierReport::definition(definition),
        };
        let db = lookup.db();
        let name = lookup.name();
        let mut projection = SupplierProjection::new(db, name, step_supplier, |segment| {
            (segment == Segment::Lexical).then_some(Supplier {
                declared_by: None,
                evidence: SupplierEvidence::UnidentifiedEnvironment,
                definite: false,
            })
        });
        LookupWalk::at_use(&lookup).run(&mut projection);
        let paths = projection.paths(|sourcing_file, suppliers| SupplierPath {
            sourcing_file,
            suppliers,
        });
        SupplierReport {
            paths: SupplierPaths(paths),
            uncertain_attach: projection.uncertain_attach,
            packages: projection.consulted,
        }
    }

    /// The classifier loads every supplier. Only a non-package callee step
    /// also partitions the writes, as for navigation. A package value already
    /// consists of functions and unknowns.
    ///
    /// An occurrence takes its ordinary lookup. A reader that decides which
    /// of an occurrence's lookups apply calls [`UseLookup::suppliers_with()`]
    /// on each.
    pub fn suppliers_with<T: Clone + PartialEq>(
        self,
        classify: impl FnMut(CalleeStep<'_, 'db>) -> (CalleeWrites<'db>, T),
        mut load: impl FnMut(SupplierSource<'_, 'db>) -> T,
    ) -> TypedSupplierReport<'db, T> {
        match self {
            Self::Occurrence(lookups) => lookups.ordinary().suppliers_with(classify, load),
            Self::DefinitionSite(definition) => {
                let supplier = TypedSupplier {
                    value: load(SupplierSource::Definition(definition)),
                    declared_by: None,
                    outcome: SupplierOutcome::EndsPath,
                    evidence: SupplierEvidence::Definitions {
                        definitions: definition.into_iter().collect(),
                        route: Vec::new(),
                    },
                };
                TypedSupplierReport {
                    paths: vec![TypedSupplierPath {
                        sourcing_file: None,
                        suppliers: vec![supplier],
                    }],
                    uncertain_attach: false,
                    packages: Vec::new(),
                }
            },
        }
    }
}

impl<'db> UseLookup<'db> {
    /// The classifier loads every supplier. Only a non-package callee step
    /// also partitions the writes, as for navigation. A package value already
    /// consists of functions and unknowns.
    pub fn suppliers_with<T: Clone + PartialEq>(
        &self,
        classify: impl FnMut(CalleeStep<'_, 'db>) -> (CalleeWrites<'db>, T),
        mut load: impl FnMut(SupplierSource<'_, 'db>) -> T,
    ) -> TypedSupplierReport<'db, T> {
        let lookup = self;
        let db = lookup.db();
        let unknown = load(SupplierSource::Unknown);
        let gap = move |_| {
            Some(TypedSupplier {
                declared_by: None,
                evidence: SupplierEvidence::UnidentifiedEnvironment,
                outcome: SupplierOutcome::Possible,
                value: unknown.clone(),
            })
        };
        let project =
            move |db: &'db dyn Db, name, step: Step<'db>, consulted: &mut Vec<Package>| {
                let value = load(if step.coverage.is_some() {
                    SupplierSource::Value {
                        name,
                        source: &step.source,
                    }
                } else {
                    SupplierSource::Unknown
                });
                let outcome = match step.coverage {
                    Some(Coverage::Definite) => SupplierOutcome::EndsPath,
                    Some(Coverage::Possible) => SupplierOutcome::Possible,
                    None => SupplierOutcome::NonBinding,
                };
                let Some(supplier) = step_supplier(db, name, step, consulted) else {
                    // A covered step without site evidence still contributes a
                    // value, e.g. an attach with unread export directives.
                    return (outcome != SupplierOutcome::NonBinding).then_some(TypedSupplier {
                        declared_by: None,
                        evidence: SupplierEvidence::UnidentifiedEnvironment,
                        outcome,
                        value,
                    });
                };
                Some(TypedSupplier {
                    declared_by: supplier.declared_by,
                    evidence: supplier.evidence,
                    outcome,
                    value,
                })
            };
        let mut reader = Classified {
            db,
            classify,
            inner: SupplierProjection::new(db, lookup.name(), project, gap),
        };
        LookupWalk::at_use(lookup).run(&mut reader);
        let mut projection = reader.inner;
        TypedSupplierReport {
            paths: projection.paths(|sourcing_file, suppliers| TypedSupplierPath {
                sourcing_file,
                suppliers,
            }),
            uncertain_attach: projection.uncertain_attach,
            packages: projection.consulted,
        }
    }
}

/// The inputs to value loading outside a callee binding step.
pub enum SupplierSource<'a, 'db> {
    Definition(Option<Definition<'db>>),
    Value {
        name: Name<'db>,
        source: &'a StepSource<'db, PackageResolution<'db>>,
    },
    Unknown,
}

/// Supplier paths after classifying the writes at a use. Unlike fetch
/// hints, a single package name cannot describe the callable alternatives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedSupplierReport<'db, T> {
    pub paths: Vec<TypedSupplierPath<'db, T>>,
    pub uncertain_attach: bool,
    pub packages: Vec<Package>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedSupplierPath<'db, T> {
    pub sourcing_file: Option<File>,
    pub suppliers: Vec<TypedSupplier<'db, T>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedSupplier<'db, T> {
    pub declared_by: Option<Package>,
    pub evidence: SupplierEvidence<'db>,
    pub outcome: SupplierOutcome,
    pub value: T,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupplierOutcome {
    EndsPath,
    /// A definite binding in a frame with a non-function alternative.
    Mixed,
    /// Contributes a value but need not bind, including an unknown gap.
    Possible,
    /// Evidence only: no contribution to the type of this use.
    NonBinding,
}

/// Package values contain only function identities and uncertainty. They
/// never skip a frame, including when a site describes a non-function.
struct Classified<'db, C, V> {
    db: &'db dyn Db,
    classify: C,
    inner: V,
}

/// Across steps, only a newer scalar can hide a function. Within one
/// step the index cannot order the reaching writes. Refuse any separate
/// scalar and callable writes there, even in disjoint branches or when
/// a caller snapshot merges an older scalar with a conditional import.
#[derive(Clone, Copy, Default)]
struct FrameWrites<'db> {
    skipped: Option<Definition<'db>>,
    rank: Option<SourceRank>,
}

trait SiteVisit<'db>: Visit<'db> {
    type Value;

    fn classify_step(
        &mut self,
        _step: &Step<'db>,
        _frame: &mut FrameWrites<'db>,
        _writes: &CalleeWrites<'db>,
    ) {
    }

    fn writes(
        &mut self,
        step: &Step<'db>,
        definitions: Vec<Definition<'db>>,
        ends_path: bool,
        value: Self::Value,
    );
}

impl<'db, C, V> Visit<'db> for Classified<'db, C, V>
where
    C: FnMut(CalleeStep<'_, 'db>) -> (CalleeWrites<'db>, V::Value),
    V: SiteVisit<'db>,
{
    type State = FrameWrites<'db>;

    fn step(&mut self, step: Step<'db>) {
        self.inner.step(step);
    }

    fn callee_step(
        &mut self,
        step: Step<'db>,
        state: &mut Self::State,
    ) -> (bool, impl FnOnce(FrameCoverage)) {
        let classified = if matches!(step.source, StepSource::Package(_)) {
            self.inner.step(step);
            None
        } else if step.coverage.is_none() {
            None
        } else {
            let mut definitions = step.candidates(self.db);
            let (writes, value) = (self.classify)(CalleeStep {
                name: step.name,
                source: &step.source,
                definitions: &mut definitions,
            });
            self.inner.classify_step(&step, state, &writes);
            Some((step, definitions, writes, value))
        };
        let skipped = classified
            .as_ref()
            .is_some_and(|(_, _, writes, _)| writes.falls_through);
        (skipped, move |coverage: FrameCoverage| {
            if let Some((step, definitions, writes, value)) = classified {
                if writes.callable || coverage.ends_path() {
                    self.inner
                        .writes(&step, definitions, coverage.ends_path(), value);
                }
            }
        })
    }

    fn after_callers(&mut self, own: &Step<'db>) {
        self.inner.after_callers(own);
    }

    fn path(&mut self, sourcing: Option<SourcingPath>) -> Self::State {
        self.inner.path(sourcing);
        FrameWrites {
            rank: sourcing.and_then(SourcingPath::pinned_rank),
            skipped: None,
        }
    }
    fn consulted(&mut self, package: impl FnOnce() -> Package) {
        self.inner.consulted(package);
    }
    fn gap(&mut self, segment: Segment) {
        self.inner.gap(segment);
    }
}

/// Untyped projection for a replacement root or database probe.
fn resolve_lookup(use_lookup: UseLookup<'_>) -> Vec<Definition<'_>> {
    let mut lookup = Lookup::new(use_lookup.db());
    LookupWalk::at_use(&use_lookup).run(&mut lookup);
    lookup.result.definitions
}

struct Lookup<'db> {
    db: &'db dyn Db,
    result: Resolution<'db>,
    sourcing: SourcingWrites<'db>,
}

/// One caller's pinned calls are consecutive, in run order. Each can
/// have several search-path tails. A lazy use also sees overwrites in
/// callers that ran after the sourced file's own top level.
#[derive(Default)]
struct SourcingWrites<'db> {
    caller: Option<File>,
    first_callable: Option<SourceRank>,
    own_callable: Option<bool>,
    overwrite: Option<Definition<'db>>,
}

impl<'db> Lookup<'db> {
    fn new(db: &'db dyn Db) -> Self {
        Self {
            db,
            result: Resolution::default(),
            sourcing: SourcingWrites::default(),
        }
    }
}

impl<'db> Visit<'db> for Lookup<'db> {
    type State = ();

    fn step(&mut self, step: Step<'db>) {
        if let StepSource::Package(package) = step.source {
            if step.coverage.is_none() {
                return;
            }
            let sites = package.sites(self.db);
            self.result.without_site = self
                .result
                .without_site
                .or_else(|| sites.without_site().first().copied());
            self.add(step.segment, sites.definitions().to_vec());
        } else {
            self.add(step.segment, step.candidates(self.db));
        }
    }

    fn path(&mut self, sourcing: Option<SourcingPath>) {
        let caller = sourcing.map(|path| path.file);
        if self.sourcing.caller != caller {
            self.sourcing.caller = caller;
            self.sourcing.first_callable = None;
        }
    }

    fn after_callers(&mut self, own: &Step<'db>) {
        let Some(overwrite) = self.sourcing.overwrite else {
            return;
        };
        // A later loader sibling may have ended the own path. In that
        // case check whether another caller forwarded this file's write
        // to the call. A sibling or a different caller's own function
        // does not run in the overwriting caller's frame.
        let reached = self.sourcing.own_callable.unwrap_or_else(|| {
            own.candidates(self.db)
                .iter()
                .any(|site| self.result.definitions.contains(site))
        });
        if reached {
            self.result.masking_write.get_or_insert(overwrite);
        }
    }
}

impl<'db> SiteVisit<'db> for Lookup<'db> {
    type Value = ();

    fn classify_step(
        &mut self,
        step: &Step<'db>,
        frame: &mut FrameWrites<'db>,
        writes: &CalleeWrites<'db>,
    ) {
        frame.skipped = frame.skipped.or(writes.skipped);
        if writes.callable {
            self.result.masking_write = self.result.masking_write.or(frame.skipped);
        }
        let sourcing = &mut self.sourcing;
        // Only the shared frame carries the pinned rank. A callable
        // from any of its steps can be hidden on a later call, but not
        // on another search-path tail of the same call.
        if let Some(rank) = frame.rank {
            if sourcing.first_callable.is_some_and(|first| first < rank) {
                self.result.masking_write = self.result.masking_write.or(writes.skipped);
            }
            if writes.callable {
                sourcing.first_callable.get_or_insert(rank);
            }
        }
        match &step.source {
            StepSource::Bindings { scope, .. } if *scope == ScopeId::from(0) => {
                sourcing.own_callable = Some(writes.callable);
            },
            StepSource::EndOfFile(file) if Some(*file) == sourcing.caller => {
                sourcing.overwrite = sourcing.overwrite.or(writes.skipped);
            },
            _ => {},
        }
    }

    fn writes(&mut self, step: &Step<'db>, definitions: Vec<Definition<'db>>, _: bool, _: ()) {
        self.add(step.segment, definitions);
    }
}

impl<'db> Lookup<'db> {
    /// Keep a lexical scope's candidates as given, including duplicate
    /// forwards. Later steps skip definitions already listed.
    fn add(&mut self, segment: Segment, definitions: Vec<Definition<'db>>) {
        let targets = &mut self.result.definitions;
        match segment {
            Segment::Lexical => targets.extend(definitions),
            Segment::Alternative => {
                for definition in definitions {
                    if !targets.contains(&definition) {
                        targets.push(definition);
                    }
                }
            },
        }
    }
}

/// Both readers add evidence to the same paths. Only the step projection
/// differs. In particular a possible attach can be uncertain even when it
/// adds no new evidence to the path.
struct SupplierProjection<'db, S, F, G> {
    db: &'db dyn Db,
    name: Name<'db>,
    project: F,
    gap: G,
    lexical: Vec<S>,
    paths: Vec<(Option<File>, Vec<S>)>,
    uncertain_attach: bool,
    consulted: Vec<Package>,
}

impl<'db, T: Clone + PartialEq, F, G: Fn(Segment) -> Option<TypedSupplier<'db, T>>> SiteVisit<'db>
    for SupplierProjection<'db, TypedSupplier<'db, T>, F, G>
where
    F: FnMut(&'db dyn Db, Name<'db>, Step<'db>, &mut Vec<Package>) -> Option<TypedSupplier<'db, T>>,
{
    type Value = T;

    fn writes(
        &mut self,
        step: &Step<'db>,
        definitions: Vec<Definition<'db>>,
        ends_path: bool,
        value: T,
    ) {
        let outcome = if ends_path {
            SupplierOutcome::EndsPath
        } else if step.coverage == Some(Coverage::Definite) {
            SupplierOutcome::Mixed
        } else {
            SupplierOutcome::Possible
        };
        self.push(step.segment, false, TypedSupplier {
            declared_by: None,
            evidence: SupplierEvidence::Definitions {
                definitions,
                route: Vec::new(),
            },
            outcome,
            value,
        });
    }
}

impl<'db, S: Clone + PartialEq, F, G: Fn(Segment) -> Option<S>> Visit<'db>
    for SupplierProjection<'db, S, F, G>
where
    F: FnMut(&'db dyn Db, Name<'db>, Step<'db>, &mut Vec<Package>) -> Option<S>,
{
    type State = ();

    fn step(&mut self, step: Step<'db>) {
        let possible_attach = step.possible_attach;
        self.uncertain_attach |= possible_attach && step.coverage.is_some();
        let segment = step.segment;
        if let Some(supplier) = (self.project)(self.db, self.name, step, &mut self.consulted) {
            self.push(segment, possible_attach, supplier);
        }
    }

    fn path(&mut self, sourcing: Option<SourcingPath>) {
        self.paths
            .push((sourcing.map(|path| path.file), Vec::new()));
    }

    fn consulted(&mut self, package: impl FnOnce() -> Package) {
        consult(
            self.db,
            package(),
            self.name.text(self.db),
            &mut self.consulted,
        );
    }

    fn gap(&mut self, segment: Segment) {
        self.uncertain_attach |= segment == Segment::Alternative;
        if let Some(gap) = (self.gap)(segment) {
            self.push(segment, false, gap);
        }
    }
}

impl<'db, S: Clone + PartialEq, F, G: Fn(Segment) -> Option<S>> SupplierProjection<'db, S, F, G> {
    fn new(db: &'db dyn Db, name: Name<'db>, project: F, gap: G) -> Self {
        Self {
            db,
            name,
            project,
            gap,
            lexical: Vec::new(),
            paths: Vec::new(),
            uncertain_attach: false,
            consulted: Vec::new(),
        }
    }

    fn push(&mut self, segment: Segment, possible_attach: bool, supplier: S) {
        match segment {
            Segment::Lexical => self.lexical.push(supplier),
            Segment::Alternative => {
                let Some((_, suppliers)) = self.paths.last_mut() else {
                    return;
                };
                if !possible_attach || !suppliers.contains(&supplier) {
                    suppliers.push(supplier);
                }
            },
        }
    }

    /// A walk ending in a lexical frame gives the own path alone.
    fn paths<P>(&mut self, make: impl Fn(Option<File>, Vec<S>) -> P) -> Vec<P> {
        if self.paths.is_empty() {
            return vec![make(None, std::mem::take(&mut self.lexical))];
        }
        std::mem::take(&mut self.paths)
            .into_iter()
            .map(|(file, suppliers)| {
                make(
                    file,
                    self.lexical.iter().cloned().chain(suppliers).collect(),
                )
            })
            .collect()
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
    let observed_skip = step.observed_skip;
    let declared_by = match &step.source {
        StepSource::Package(resolution) => resolution.declared_by(db),
        _ => None,
    };
    let evidence = step_evidence(db, name, step, consulted)?;
    // A pattern or dataset can be certain evidence without binding the
    // name. For a binding, `definite` means the walk stops here. Even a
    // definite write doesn't end the path if the scan skipped its scope.
    let definite = match &evidence {
        evidence if evidence.binds_name() => coverage == Some(Coverage::Definite) && !observed_skip,
        SupplierEvidence::PatternExport { .. } | SupplierEvidence::LazyData { .. } => certain,
        _ => false,
    };
    Some(Supplier {
        declared_by,
        evidence,
        definite,
    })
}

/// The report's evidence kind for `step`, with its route for a package step.
/// A package step's route starts from the supplier's re-export chain, which
/// is consulted ([`consult()`]) whether or not the step has evidence.
fn step_evidence<'db>(
    db: &'db dyn Db,
    name: Name<'db>,
    step: Step<'db>,
    consulted: &mut Vec<Package>,
) -> Option<SupplierEvidence<'db>> {
    let coverage = step.coverage;
    let binds = step.coverage.is_some();
    let StepSource::Package(resolution) = step.source else {
        let candidates = step.candidates(db);
        // Only a scope covers the name without candidates: it binds the name
        // on every path through writes none of which resolves. It ends the
        // path, so it stays as evidence with no definitions.
        if candidates.is_empty() && coverage != Some(Coverage::Definite) {
            return None;
        }
        return Some(SupplierEvidence::Definitions {
            definitions: candidates,
            route: Vec::new(),
        });
    };
    let binding = resolution.binding();
    let package = match resolution.origin {
        Origin::NotImported => return None,
        Origin::MissingBase if binding == Binding::Unresolved => {
            return Some(SupplierEvidence::Unindexed { package: None })
        },
        Origin::MissingBase => {
            return Some(SupplierEvidence::UnknownPackage {
                name: String::from("base"),
            })
        },
        Origin::Missing(source) => {
            return Some(SupplierEvidence::UnknownPackage {
                name: source.text(db).to_string(),
            })
        },
        Origin::Namespace(package, _) => package,
    };
    let text = name.text(db).as_str();
    let chain = consult(db, package, text, consulted);
    match binding {
        Binding::Unresolved |
        Binding::Incomplete(Missing::ExportDirectives | Missing::LazyDataIndex) => return None,
        Binding::Incomplete(Missing::ExportNames) if package.is_base(db) => {
            return Some(SupplierEvidence::Unindexed {
                package: Some(package),
            });
        },
        Binding::Incomplete(Missing::ExportNames) => {
            return Some(SupplierEvidence::PatternExport { package })
        },
        Binding::LazyData => return Some(SupplierEvidence::LazyData { package, binds }),
        Binding::Conditional(_) | Binding::Definite => {},
    }
    let sites = resolution.sites(db);
    let candidates = sites.definitions();
    if sites.competing_import() {
        return Some(SupplierEvidence::MixedReexport {
            definitions: candidates.to_vec(),
        });
    }
    if !candidates.is_empty() {
        return Some(SupplierEvidence::Definitions {
            route: defining_route(db, chain, candidates),
            definitions: candidates.to_vec(),
        });
    }
    match binding {
        Binding::Definite => Some(match sites.without_site() {
            [NoSite::Missing(name)] => SupplierEvidence::UnknownPackage {
                name: name.text(db).to_string(),
            },
            _ => SupplierEvidence::Exported { route: chain },
        }),
        Binding::Conditional(Condition::Export) => {
            Some(SupplierEvidence::ConditionalExport { package })
        },
        _ => None,
    }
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
