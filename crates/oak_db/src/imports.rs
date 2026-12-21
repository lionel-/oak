use std::ops::Range;
use std::sync::Arc;

use aether_path::FilePath;
use camino::Utf8Component;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use oak_semantic::effects::DeclarationTable;
use oak_semantic::effects::DirWalk;
use oak_semantic::resolver::AttachBinder;
use oak_semantic::resolver::AttachLookup;
use oak_semantic::resolver::BinderDeclaration;
use oak_semantic::resolver::ImportedEffects;
use oak_semantic::semantic_index::CalleeKind;
use oak_semantic::semantic_index::FrameCoverage;
use oak_semantic::semantic_index::PathCoverage;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::Declaration;
use oak_semantic::ImportsResolver;
use oak_semantic::SourceContext;
use oak_semantic::SourceMiss;
use oak_semantic::SourceResolution;
use rustc_hash::FxHashMap;
use url::Url;

use crate::directory::files_in_directory;
use crate::directory::files_in_directory_recursive;
use crate::file_imports::CollationView;
use crate::file_imports::ImportLayer;
use crate::file_imports::OwnAttaches;
use crate::file_imports::ResolutionLayer;
use crate::file_imports::SourceCallView;
use crate::load_context::file_frame_is_global;
use crate::package_resolve::DeclaredBinding;
use crate::recovery::record;
use crate::recovery::Recovery;
use crate::resolver_db::ResolverDb;
use crate::search::attach_closure;
use crate::search::attach_closure_with_sites;
use crate::stub_declaration_table;
use crate::Db;
use crate::ExportStatus;
use crate::File;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::SourceDb;

/// Salsa-backed [`ImportsResolver`] consumed by the per-file semantic
/// index builder. One instance per call to [`File::semantic_index`].
///
/// Each `source("path")` call reads the target file through narrow tracked
/// queries:
///
/// - `target.exports(db)` for the names `source()` injects and their binding coverage.
///
/// - `target.attached_packages(db)` for unconditional `library()` / `require()`
///   attaches in the target's eager scopes. Lazy or conditional attaches may
///   not run when the target is sourced, so they are excluded.
///
/// - `target.export_writes(db)` for writes other than exported bindings.
///
/// - `target.export_values(db)` for the constants the target retained.
///
/// The query results are compared by `PartialEq`. Edits that leave all of
/// them unchanged do not invalidate the caller, even if the target's index
/// is rebuilt.
///
/// Cycles in `source()` chains run through this resolver:
/// `semantic_index(A)` reads `exports(B)`, which reads `semantic_index(B)`,
/// which reads `exports(A)`, which reads `semantic_index(A)`. `semantic_index()`
/// and each query read here carry the `cycle_result` handlers that break it.
/// See [`File::semantic_index`]'s doc for the recovery behaviour (custom
/// rebuild on `semantic_index()`, empty or unknown fallbacks on the others).
pub(crate) struct SalsaImportsResolver<'db> {
    db: ResolverDb<'db>,
    /// The file currently being indexed.
    file: File,
    cache: EffectsCache,
    /// Fetched once per build, because the scan asks for declarations at
    /// every call.
    declarations: &'db DeclarationTable,
}

impl<'db> SalsaImportsResolver<'db> {
    pub(crate) fn new(db: &'db dyn Db, file: File) -> Self {
        Self {
            db: ResolverDb::new(db),
            file,
            cache: EffectsCache::default(),
            declarations: stub_declaration_table(db),
        }
    }

    /// What sourcing `file` brings in. The reads this makes are the ones
    /// described on [`SalsaImportsResolver`].
    fn source_resolution(&self, file: File) -> SourceResolution {
        let source_db = self.db.as_source_db();
        // Sort to prevent an unrelated export from renumbering `Import`
        // definitions. `record_binding()` anchors every name at the same
        // `source()` call, so the original order has no semantic meaning.
        let summary = self.db.exports(file);
        let mut exports: Vec<_> = summary
            .names_with_boundness()
            .map(|(name, bound)| (name.to_string(), bound.then_some(PathCoverage::Full)))
            .collect();
        exports.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let writes = self.db.export_writes(file).clone();
        let constants = self.db.export_values(file).clone();

        SourceResolution {
            url: file.path(source_db).to_url(),
            exports,
            packages: self.db.attached_package_names(file),
            writes,
            constants,
            callees: summary
                .names_with_boundness()
                .filter_map(|(name, _)| {
                    let (_, callee) = summary.callee(name)?;
                    (*callee.indexed() != CalleeKind::Unknown).then(|| (name.to_string(), callee))
                })
                .collect(),
        }
    }
}

/// Returns scripts from the workspace directory named by `path`, in load order.
/// `walk` determines whether nested directories are included. Returns no files
/// when `path` cannot resolve to a directory.
///
/// Tracked to give the directory listing a backdating point, the role
/// [`File::collation_siblings`] plays for the `R/` convention. The listing
/// filters every root's scripts, so without a memo here a file appearing
/// anywhere in the workspace would re-run the whole `semantic_index` of every
/// file holding a directory source, `_targets.R` being the one that hurts.
///
/// Reads only inputs, so it's safe to call while `file`'s own index is being
/// built.
#[salsa::tracked(returns(ref))]
pub(crate) fn source_dir_scripts(
    db: &dyn SourceDb,
    file: File,
    path: String,
    walk: DirWalk,
) -> Vec<File> {
    let Some(anchor) = file.anchor_dir(db) else {
        return Vec::new();
    };
    let Some(target_path) = resolve_relative_to(&anchor, &path) else {
        return Vec::new();
    };
    let Some(dir) = target_path.as_path() else {
        return Vec::new();
    };
    match walk {
        DirWalk::Shallow => files_in_directory(db, dir),
        DirWalk::Recursive => files_in_directory_recursive(db, dir),
    }
}

/// A dataset can stop a value read and let a call through at the same
/// point in the search path. The file and database are fixed per build.
#[derive(Default)]
struct EffectsCache {
    callees: FxHashMap<FrameCoverage, EffectsByPath>,
    values: FxHashMap<FrameCoverage, EffectsByPath>,
}

type EffectsByPath = FxHashMap<Vec<String>, FxHashMap<String, ImportedEffects>>;

impl EffectsCache {
    fn for_kind(&mut self, kind: UseKind, coverage: FrameCoverage) -> &mut EffectsByPath {
        match kind {
            UseKind::Function => &mut self.callees,
            UseKind::Value => &mut self.values,
        }
        .entry(coverage)
        .or_default()
    }
}

impl<'db> ImportsResolver for SalsaImportsResolver<'db> {
    fn resolve_source(
        &mut self,
        path: &str,
        context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        let anchor = self
            .file
            .anchor_dir(self.db.as_source_db())
            .ok_or(SourceMiss::NotFound)?;
        let target_path = resolve_relative_to(&anchor, path).ok_or(SourceMiss::NotFound)?;
        // TODO: a `source()` target outside every workspace root never becomes
        // a `File`, so `file_by_path()` misses it and the names it injects stay
        // invisible. Minting can't happen here, so the work belongs on the
        // write side in `oak_scan`. We should carry the resolved path on the
        // directive even when no `File` exists (today the miss returns `NotFound`
        // and drops it), then have `oak_scan` enumerate source directives after
        // a scan, mint an `OrphanRoot` `File` from disk for each
        // out-of-workspace target, and iterate for `source()` chains. A file
        // watcher is only needed for freshness (re-reading after an external
        // edit), plus GC to drop the orphan once the directive goes away.
        // TODO(diagnostics): Until we support out-of-workspace sourced files,
        // should we at least lint so user knows that we can't analyse the file?
        let file = self
            .db
            .as_source_db()
            .file_by_path(&target_path)
            .ok_or(SourceMiss::NotFound)?;
        // A `setHook()` callback may reload this script later. Following it
        // at definition time would make `source_resolution()` query `exports()`
        // on the file we're indexing and force a rebuild without imports.
        if context == SourceContext::Deferred && file == self.file {
            return Err(SourceMiss::DeferredSelf);
        }
        Ok(self.source_resolution(file))
    }

    fn resolve_source_dir(&mut self, path: &str, walk: DirWalk) -> Vec<SourceResolution> {
        source_dir_scripts(self.db.as_source_db(), self.file, path.to_string(), walk)
            .iter()
            .copied()
            // Exclude sourcing file
            .filter(|file| *file != self.file)
            .map(|file| self.source_resolution(file))
            .collect()
    }

    fn resolve_effects(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
    ) -> ImportedEffects {
        self.resolve_after_local(name, kind, attached, FrameCoverage::default())
    }

    fn resolve_after_local(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
        coverage: FrameCoverage,
    ) -> ImportedEffects {
        if let Some(effects) = self
            .cache
            .for_kind(kind, coverage)
            .get(attached)
            .and_then(|names| names.get(name))
        {
            return effects.clone();
        }
        let effects = self.resolve_effects_uncached(name, kind, attached, coverage);
        self.cache
            .for_kind(kind, coverage)
            .entry(attached.to_vec())
            .or_default()
            .insert(name.to_string(), effects.clone());
        effects
    }

    fn resolve_qualified_effects(&self, package: &str, name: &str) -> ImportedEffects {
        self.qualified_effect(package, name, NamespaceVisibility::Exported)
    }

    fn resolve_internal_effects(&self, package: &str, name: &str) -> ImportedEffects {
        self.qualified_effect(package, name, NamespaceVisibility::Internal)
    }

    /// Treat file bindings as assignable so `.onLoad()` can use `<<-` before
    /// the namespace is sealed. This misses runtime errors from function bodies
    /// called after sealing. Script bindings live in the global environment
    /// and are not locked by package loading.
    ///
    /// FIXME A sibling file binding can hide a locked package target from
    /// top-level `<<-`. R skips the environment executing the assignment,
    /// including sibling bindings that share it, but `File` layers do not
    /// identify environments. Shiny's `R/` files share one environment, whereas
    /// `global.R` runs in an enclosing environment and must remain searchable.
    fn binding_package(&mut self, name: &str, attached: &[String]) -> Option<String> {
        let layers = self.db.cross_file_layers(self.file, CollationView::Eager);
        let source_db = self.db.as_source_db();
        let own = OwnAttaches::from_builder(self.file, attached);

        let mut base = None;
        for layer in layers.resolution_order(source_db, &own) {
            if let ResolutionLayer::Base(package) = layer {
                base = package;
            }
            // A domain or lookup operation can stop callee lookup without
            // establishing a lock. For `<<-`, require a listed export or
            // an eligible semantic declaration on a package layer.
            let package = match layer {
                ResolutionLayer::Base(Some(package)) |
                ResolutionLayer::Import(
                    ImportLayer::Package(package) | ImportLayer::Import(package),
                ) => {
                    let listed = package.export_in_list(source_db, Name::new(source_db, name));
                    if listed == Some(false) ||
                        (listed.is_none() &&
                            self.declarations
                                .lookup_declaration(package.name(source_db), name)
                                .is_none_or(|declaration| !declaration.is_semantic()))
                    {
                        continue;
                    }
                    package.name(source_db).as_str()
                },
                _ => match effect_binding(self.db, &layer, name, UseKind::Value, |_| false) {
                    Some(LayerBinding::Package { package, .. }) => package,
                    Some(LayerBinding::File) => return None,
                    Some(LayerBinding::Gap | LayerBinding::MaybeMasked(_)) | None => continue,
                },
            };
            // A stub binds the name but does not establish a lock. Base's
            // own namespace is assignable while its files are being loaded.
            if matches!(layer, ResolutionLayer::Base(None)) ||
                (package == "base" && self.indexes_base())
            {
                return None;
            }
            return Some(package.to_string());
        }
        self.base_binding_package(base?, name)
    }

    fn attach_lookup(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
        changed: Range<usize>,
    ) -> AttachLookup {
        let Some(walk) = self.own_attach_walk(attached) else {
            return AttachLookup::Incomplete;
        };
        let db = self.db.as_source_db();
        for (package, site) in walk {
            if site < changed.start {
                break;
            }
            if !attached_package_may_bind(db, package, name, kind) {
                continue;
            }
            if !establishes_export(db, package, name) {
                return AttachLookup::Incomplete;
            }
            if !changed.contains(&site) {
                return AttachLookup::NotSupplier;
            }
            let Some(declaration) = settled_declaration(db, package, name) else {
                return AttachLookup::Incomplete;
            };
            return AttachLookup::Supplier { site, declaration };
        }
        AttachLookup::NotSupplier
    }

    fn attach_binders(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
    ) -> Option<Vec<AttachBinder>> {
        let walk = self.own_attach_walk(attached)?;
        let db = self.db.as_source_db();
        let binders = walk
            .filter(|(package, _)| attached_package_may_bind(db, *package, name, kind))
            .map(|(package, _)| {
                let settled = establishes_export(db, package, name)
                    .then(|| settled_declaration(db, package, name))
                    .flatten();
                AttachBinder {
                    package: package.name(db).to_string(),
                    declaration: match settled {
                        None => BinderDeclaration::Unsettled,
                        Some(None) => BinderDeclaration::Ordinary,
                        Some(Some(declaration)) => BinderDeclaration::Declared(declaration),
                    },
                }
            });
        Some(binders.collect())
    }

    fn attach_may_bind(&mut self, package: &str, name: &str, kind: UseKind) -> bool {
        let db = self.db.as_source_db();
        let layers = self.db.cross_file_layers(self.file, CollationView::Eager);
        // Namespace imports outrank the search path regardless of this attach.
        if layers.enclosing().iter().any(|layer| {
            matches!(
                effect_binding(self.db, layer, name, kind, |_| false),
                Some(LayerBinding::Package { .. } | LayerBinding::File)
            )
        }) {
            return false;
        }
        attach_may_bind(
            db,
            self.file,
            &layers.attached_before_own(db),
            package,
            name,
            kind,
        )
    }

    fn package_exists(&mut self, package: &str) -> bool {
        let source_db = self.db.as_source_db();
        self.file.package_by_name(source_db, package).is_some()
    }

    fn declarations(&self) -> &DeclarationTable {
        self.declarations
    }

    fn file_frame_is_global(&self) -> bool {
        file_frame_is_global(self.db.as_source_db(), self.file)
    }
}

impl<'db> SalsaImportsResolver<'db> {
    /// The packages that attaching `attached` in order adds after the file's
    /// inherited attaches, in lookup order, each with the index of the
    /// attach that introduced it. `None` if the walk is incomplete or other
    /// layers can compete: this describes only the local eager path.
    fn own_attach_walk(
        &self,
        attached: &[String],
    ) -> Option<impl Iterator<Item = (Package, usize)> + use<'db>> {
        let db = self.db.as_source_db();
        let layers = self.db.cross_file_layers(self.file, CollationView::Eager);
        if layers.recovered_source_cycle() ||
            !layers.attaches().is_complete() ||
            !layers.enclosing().is_empty() ||
            layers
                .environments
                .lookup_files()
                .any(|file| file != self.file)
        {
            return None;
        }
        let mut origins = Vec::new();
        let walk = attach_closure_with_sites(
            db,
            self.file.environment(db),
            &layers.attached_before_own(db),
            attached.iter().map(String::as_str),
            |site, packages| {
                origins.extend(std::iter::repeat_n(site, packages.len()));
            },
        );
        if !walk.is_complete() {
            return None;
        }
        Some(walk.packages.into_iter().zip(origins.into_iter().rev()))
    }

    fn qualified_effect(
        &self,
        package: &str,
        name: &str,
        visibility: NamespaceVisibility,
    ) -> ImportedEffects {
        let db = self.db.as_source_db();
        let Some(owner) = self.file.package_by_name(db, package) else {
            return ImportedEffects::Settled(self.declarations.lookup(package, name));
        };
        let binding = owner.declared_binding(db, Name::new(db, name), visibility);
        match package_declaration(db, owner, name, binding) {
            // Bare lookup keeps a direct donor's argument scopes. Do not
            // extend them to `relay::reactive(expr)`: metadata cannot rule
            // out the relay's own function. Possible writes still count.
            Some(ImportedEffects::Disputed(declaration)) if declaration.is_semantic() => {
                ImportedEffects::Settled(None)
            },
            None => ImportedEffects::Settled(None),
            Some(effects) => effects,
        }
    }

    /// Walks the same load-time layer chain as name lookup at a use, but maps
    /// each layer to an NSE effect instead of a definition.
    ///
    /// Always the eager (predecessors-only) view, even for a lazy callee. A
    /// top-level callee only sees names loaded before it, so eager is exact
    /// there. A lazy callee (a function body) runs after the whole package
    /// has loaded, so R would resolve it against every sibling, and lookup
    /// at a lazy use does use the lazy view for that case. We can't here.
    /// This runs while the file's own index is being built, and the lazy
    /// view would read a collation successor's `exports`, whose own build
    /// reads back into this file and cycles (salsa recovers with empty
    /// exports, so the extra shadow detection it would buy is degraded
    /// anyway).
    ///
    /// A later sibling that shadows a lazy NSE call is missed here, and nothing
    /// flags it.
    ///
    /// TODO(diagnostics): Detect it in the post-index diagnostics query, where
    /// reading a successor's `exports` doesn't cycle. Unlike the ambiguities the
    /// builder records, this one can't be seen from inside the file.
    fn resolve_effects_uncached(
        &self,
        name: &str,
        kind: UseKind,
        attached: &[String],
        own: FrameCoverage,
    ) -> ImportedEffects {
        let layers = self.db.cross_file_layers(self.file, CollationView::Eager);
        let source_db = self.db.as_source_db();
        let mut competing = false;
        for members in layers.environments.lookup_frames() {
            let mut frame = FrameCoverage::default();
            for file in members {
                if frame.covered() {
                    break;
                }
                if file == self.file {
                    // Eager lookup excludes successors. The scan has already
                    // accounted for competitors in its own step.
                    frame = own;
                    continue;
                }
                // Load order uses each member's callee kind as indexed.
                let Some((definite, binding)) = self.db.exports(file).callee(name) else {
                    continue;
                };
                let binding = *binding.indexed();
                competing |= binding.competes(kind);
                frame = frame.advance(definite, binding.skips(kind));
            }
            if frame.ends_path() {
                return ImportedEffects::Settled(None);
            }
        }
        let attaches = OwnAttaches::from_builder(self.file, attached);
        let effects = effect_in_layers(
            self.db,
            &layers.after_environments(source_db, &attaches),
            name,
            kind,
            |_| false,
        )
        .map_or(ImportedEffects::Settled(None), |(effects, _)| effects);
        match effects {
            ImportedEffects::Settled(Some(handler)) if competing => {
                ImportedEffects::Disputed(handler)
            },
            _ => effects,
        }
    }

    /// Check base's source bindings for locks even when they have no
    /// declaration. `layer_binding()` recognizes only stubbed names in base,
    /// which has no `NAMESPACE`, unless base's export names are known. This
    /// fallback runs only when no layer binds `name`. In package code base
    /// precedes attached packages, so with base's export names unknown, a
    /// base binding without a stub does not stop the lookup, and an attached
    /// package's export of the same name is found instead.
    ///
    /// Skip this check for base's own files. `base_binds()` reads their exports,
    /// which depend on the semantic index being built and would cycle.
    fn base_binding_package(&self, base: Package, name: &str) -> Option<String> {
        if self.indexes_base() {
            return None;
        }
        self.db.base_binds(base, name).then(|| String::from("base"))
    }

    fn indexes_base(&self) -> bool {
        let source_db = self.db.as_source_db();
        self.file
            .package(source_db)
            .is_some_and(|package| package.name(source_db) == "base")
    }
}

/// Whether the metadata establishes that an attached `package` supplies
/// `name`. Stub fallback, export patterns and lazy data are useful for
/// indexing or vetoing exactness but do not establish a supplier.
fn establishes_export(db: &dyn SourceDb, package: Package, name: &str) -> bool {
    let Ok(Some(ns)) = package.read_namespace(db) else {
        return false;
    };
    matches!(
        package.export_status(db, name),
        ExportStatus::Explicit | ExportStatus::Listed
    ) && !ns.has_conditional_imports &&
        !ns.package_imports.iter().any(|import| {
            package
                .dependency(db, import)
                .is_none_or(|source| source.possible_export(db, Name::new(db, name)))
        }) &&
        lazy_data_contains(db, package, Name::new(db, name)) == Some(false)
}

/// The declaration of a supplier's export of `name`, `Some(None)` for an
/// undeclared export. `None` if a relay leaves the declaration in doubt.
fn settled_declaration(
    db: &dyn SourceDb,
    package: Package,
    name: &str,
) -> Option<Option<Arc<Declaration>>> {
    let binding = package.declared_binding(db, Name::new(db, name), NamespaceVisibility::Exported);
    match package_declaration(db, package, name, binding) {
        Some(ImportedEffects::Settled(declaration)) => Some(declaration),
        _ => None,
    }
}

/// Check the packages this attach would add, not the first provider on a
/// search path that also includes unrelated packages. A gap prevents proving
/// absence. Read metadata only: this also runs during semantic indexing.
pub(crate) fn attach_may_bind(
    db: &dyn SourceDb,
    file: File,
    seed: &[&str],
    package: &str,
    name: &str,
    kind: UseKind,
) -> bool {
    let walk = attach_closure(db, file.environment(db), seed, [package]);
    !walk.is_complete() ||
        walk.packages
            .into_iter()
            .any(|pkg| attached_package_may_bind(db, pkg, name, kind))
}

/// `None` until the lazy-data index has been read. Track membership per
/// name so an unrelated dataset doesn't invalidate readers of this one.
#[salsa::tracked(returns(copy))]
pub(crate) fn lazy_data_contains<'db>(
    db: &'db dyn SourceDb,
    package: Package,
    name: Name<'db>,
) -> Option<bool> {
    let names = package.complete_lazy_data(db)?;
    let text = name.text(db).as_str();
    Some(
        names
            .binary_search_by(|entry| entry.as_str().cmp(text))
            .is_ok(),
    )
}

/// Whether this package layer, independently of its dependencies, may bind `name`.
fn attached_package_may_bind(db: &dyn SourceDb, pkg: Package, name: &str, kind: UseKind) -> bool {
    let binding = Name::new(db, name);
    match lazy_data_contains(db, pkg, binding) {
        Some(true) => kind == UseKind::Value,
        None if kind == UseKind::Value => true,
        _ => pkg.possible_export(db, binding),
    }
}

/// Base has no `NAMESPACE`, so top-level file bindings stand in for exports.
/// Primitives such as `sum()` have no R-level definition, so they count only
/// once the generated stub file that binds them joins base's files.
///
/// Salsa caches the scan per package and name, invalidating it when the file
/// list or an export set read by the query changes.
///
/// A base file that `source()`s a non-base file can re-enter this query with
/// the same key: `base_binds()` reads `exports()` of the base file, whose index
/// reads the sourced file's index, whose `<<-` on `name` calls `base_binds()`
/// again. `cycle_result` treats the repeated key as unbound.
#[salsa::tracked(cycle_result = base_binds_cycle_result)]
pub(crate) fn base_binds<'db>(db: &'db dyn Db, base: Package, name: Name<'db>) -> bool {
    let name = name.text(db).as_str();
    base.files(db)
        .iter()
        .any(|file| file.exports(db).get(name).is_some())
}

/// Report no base binding when `base_binds()` is Salsa's repeated key, so the
/// `<<-` is not linted as targeting a locked binding.
///
/// This handler returns a `bool` and cannot emit a diagnostic. The cycle is
/// reported as an analysis limit on files that `semantic_index()` rebuilds
/// without imports.
fn base_binds_cycle_result<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    base: Package,
    name: Name<'db>,
) -> bool {
    record(db, Recovery::BaseBinds(base, name));
    false
}

#[cfg(test)]
pub(crate) fn resolve_effect<'layers>(
    db: &dyn Db,
    layers: &'layers [ResolutionLayer],
    name: &str,
) -> Option<ResolvedEffect<'layers>> {
    resolve_usage_effect(db, layers, name, UseKind::Function)
}

/// The settled treatment of a lookup, including ordinary treatment.
pub(crate) fn resolve_usage_effect<'layers>(
    db: &dyn Db,
    layers: &'layers [ResolutionLayer],
    name: &str,
    kind: UseKind,
) -> Option<ResolvedEffect<'layers>> {
    let sourcing_binds = |view: &SourceCallView| view.binding(db, Name::new(db, name)).is_bound();
    let (effects, layer) =
        effect_in_layers(ResolverDb::new(db), layers, name, kind, sourcing_binds)?;
    // A competing treatment is not evidence that the treatments differ.
    let ImportedEffects::Settled(declaration) = effects else {
        return None;
    };
    Some(ResolvedEffect { declaration, layer })
}

/// The effect a bare call resolves to, with the layer that decided it, so
/// that a description of the resolution names what decided it.
pub(crate) struct ResolvedEffect<'layers> {
    pub declaration: Option<Arc<Declaration>>,
    pub layer: Option<&'layers ResolutionLayer>,
}

/// `None` means the metadata cannot establish a treatment. The scan uses
/// ordinary arguments in that case, but the lint cannot prove a conflict.
/// A settled lookup without a declaration is a known ordinary treatment.
///
/// `sourcing_binds` keeps per-call semantic-index reads outside [`ResolverDb`],
/// which restricts the recursive queries available while building an index.
fn effect_in_layers<'layers>(
    db: ResolverDb<'_>,
    layers: &'layers [ResolutionLayer],
    name: &str,
    kind: UseKind,
    sourcing_binds: impl Fn(&SourceCallView) -> bool,
) -> Option<(ImportedEffects, Option<&'layers ResolutionLayer>)> {
    let mut gap = false;
    let mut masked = None;
    for layer in layers {
        let Some(binding) = effect_binding(db, layer, name, kind, &sourcing_binds) else {
            continue;
        };
        let effects = match binding {
            LayerBinding::Gap => {
                gap = true;
                continue;
            },
            LayerBinding::MaybeMasked(candidate) => {
                masked.get_or_insert((candidate, layer));
                continue;
            },
            LayerBinding::File => Some(ImportedEffects::Settled(None)),
            LayerBinding::Package { effects, .. } => effects,
        };
        if let Some((candidate, _)) = &masked {
            // A dataset can expose a deeper writer. A lookup alone must
            // not displace the first declaration: it may quote arguments.
            if let Some(possible) = possible_write(effects, candidate.as_deref()) {
                return Some((possible, Some(layer)));
            }
            break;
        }
        let effects = effects?;
        return Some((if gap { disputed(effects)? } else { effects }, Some(layer)));
    }
    match masked {
        Some((candidate, layer)) => Some((ImportedEffects::Disputed(candidate?), Some(layer))),
        None => Some((ImportedEffects::Settled(None), None)),
    }
}

fn possible_write(
    effects: Option<ImportedEffects>,
    masked: Option<&Declaration>,
) -> Option<ImportedEffects> {
    match effects? {
        ImportedEffects::Settled(Some(declaration)) | ImportedEffects::Disputed(declaration) => {
            if declaration.may_write_through_reexport_or_mask() {
                Some(ImportedEffects::PossibleWriter(declaration))
            } else if masked.is_none() && declaration.has_argument_lookups() {
                Some(ImportedEffects::Disputed(declaration))
            } else {
                None
            }
        },
        possible @ ImportedEffects::PossibleWriter(_) => Some(possible),
        ImportedEffects::Settled(None) => None,
    }
}

/// A definite binding stops lookup even without a declaration.
fn effect_binding<'db>(
    db: ResolverDb<'db>,
    layer: &ResolutionLayer,
    name: &str,
    kind: UseKind,
    sourcing_binds: impl Fn(&SourceCallView) -> bool,
) -> Option<LayerBinding<'db>> {
    match layer {
        ResolutionLayer::Base(None) => {
            let declarations = stub_declaration_table(db.as_source_db());
            declarations.lookup_declaration("base", name)?;
            Some(LayerBinding::Package {
                package: "base",
                effects: Some(ImportedEffects::Settled(declarations.lookup("base", name))),
            })
        },
        ResolutionLayer::Base(Some(base)) => {
            layer_binding(db, &ImportLayer::Import(*base), name, kind)
        },
        ResolutionLayer::Import(ImportLayer::SourcingFile(view)) => {
            sourcing_binds(view).then_some(LayerBinding::File)
        },
        ResolutionLayer::Import(layer) => layer_binding(db, layer, name, kind),
    }
}

enum LayerBinding<'db> {
    File,
    /// An unread data index alone may mask a deeper value read.
    Gap,
    /// A dataset in the unread index would make a direct call skip this
    /// non-writer. Keep its treatment unless a deeper writer can run. When
    /// the masked export has no declaration, a deeper declaration with
    /// lookup operations is kept instead.
    MaybeMasked(Option<Arc<Declaration>>),
    /// For `importFrom`, `package` identifies the source package rather than
    /// the importer.
    Package {
        package: &'db str,
        effects: Option<ImportedEffects>,
    },
}

fn layer_binding<'db>(
    db: ResolverDb<'db>,
    layer: &ImportLayer,
    name: &str,
    kind: UseKind,
) -> Option<LayerBinding<'db>> {
    let source_db = db.as_source_db();
    match layer {
        // The builder handles own-file definitions before calling the resolver,
        // so they do not participate in this layer lookup.
        ImportLayer::File(file) => db
            .exports(*file)
            .get(name)
            .is_some()
            .then_some(LayerBinding::File),
        // These layers cannot occur while the resolver builds the file's index.
        // `build_inherited_layers()` creates them after the index exists.
        // `effect_in_layers()` handles them through its callback instead.
        ImportLayer::SourcingFile(_) => None,
        ImportLayer::Import(package) | ImportLayer::Package(package) => {
            let key = Name::new(source_db, name);
            let binding = package.declared_binding(source_db, key, NamespaceVisibility::Exported);
            // Without an export, neither a dataset nor its absence can
            // change a direct call. Avoid a dependency on the data index.
            if kind == UseKind::Function && binding == DeclaredBinding::Absent {
                return None;
            }
            let data = match layer {
                ImportLayer::Package(_) => lazy_data_contains(source_db, *package, key),
                _ => Some(false),
            };
            if data == Some(true) {
                return (kind == UseKind::Value).then(|| LayerBinding::Package {
                    package: package.name(source_db),
                    effects: Some(ImportedEffects::Settled(None)),
                });
            }
            if binding == DeclaredBinding::Absent {
                return (data.is_none() && kind == UseKind::Value).then_some(LayerBinding::Gap);
            }
            let effects = package_declaration(source_db, *package, name, binding);
            if data.is_none() && kind == UseKind::Function {
                match effects {
                    None | Some(ImportedEffects::Settled(None)) => {
                        return Some(LayerBinding::MaybeMasked(None))
                    },
                    Some(
                        ImportedEffects::Settled(Some(handler)) |
                        ImportedEffects::Disputed(handler),
                    ) if !handler.may_write_through_reexport_or_mask() => {
                        return Some(LayerBinding::MaybeMasked(Some(handler)))
                    },
                    _ => {},
                }
            }
            Some(LayerBinding::Package {
                package: package.name(source_db),
                effects: if data.is_none() {
                    effects.and_then(disputed)
                } else {
                    effects
                },
            })
        },
        // `importFrom` shadows deeper search-path bindings even when the source
        // package is unavailable or has no declaration for `name`.
        ImportLayer::From(importer) => {
            let source = importer.imported_from(source_db).get(name)?;
            let effects = match importer.dependency(source_db, source) {
                Some(package) => {
                    let binding = package.declared_binding(
                        source_db,
                        Name::new(source_db, name),
                        NamespaceVisibility::Exported,
                    );
                    package_declaration(source_db, package, name, binding)
                },
                None => Some(ImportedEffects::Settled(
                    stub_declaration_table(source_db).lookup(source, name),
                )),
            };
            Some(LayerBinding::Package {
                package: source,
                effects,
            })
        },
    }
}

fn package_declaration(
    db: &dyn SourceDb,
    package: Package,
    name: &str,
    binding: DeclaredBinding,
) -> Option<ImportedEffects> {
    let declarations = stub_declaration_table(db);
    match binding {
        DeclaredBinding::Shipped => Some(ImportedEffects::Settled(
            declarations.lookup(package.name(db), name),
        )),
        DeclaredBinding::Relay(Some(donor)) => {
            let declaration = declarations.lookup(donor.package.text(db), name)?;
            if declaration.may_write_through_reexport_or_mask() {
                Some(ImportedEffects::PossibleWriter(declaration))
            } else if donor.direct || declaration.has_argument_lookups() {
                // Keep lookup operations even through a chain of re-exports.
                // They can reveal a writer without changing argument scopes.
                Some(ImportedEffects::Disputed(declaration))
            } else {
                None
            }
        },
        DeclaredBinding::Relay(None) => None,
        DeclaredBinding::Export | DeclaredBinding::Absent => Some(ImportedEffects::Settled(None)),
    }
}

/// Data may hide the selected handler. A source can be recorded with
/// partial coverage, but an assignment or `eval()` in the caller would
/// publish a definite binding.
fn disputed(effects: ImportedEffects) -> Option<ImportedEffects> {
    match effects {
        ImportedEffects::Settled(Some(writer)) if writer.has_assign() || writer.has_eval() => {
            Some(ImportedEffects::PossibleWriter(writer))
        },
        ImportedEffects::Settled(declaration) => declaration.map(ImportedEffects::Disputed),
        effects => Some(effects),
    }
}

/// Resolve `path` (the literal `source("path")` argument) against the anchor
/// directory. Applies pure `..` / `.` normalisation (no I/O). Returns `None` if
/// the joined path can't be turned back into a file URL.
fn resolve_relative_to(anchor_dir: &Utf8Path, path: &str) -> Option<FilePath> {
    // `Url::from_file_path` failures are expected for ill-formed paths.
    // Drop silently rather than logging noise during discovery.
    let raw = anchor_dir.join(path);
    let target_path = normalise_path(&raw);
    let url = Url::from_file_path(target_path.as_std_path()).ok()?;
    Some(FilePath::from_url(&url))
}

/// Resolve `..` and `.` components in `path` lexically, without
/// touching the filesystem. Mirrors `Path::canonicalize` minus the
/// symlink walk. Leading `..` against the root just drops (the root
/// has no parent).
fn normalise_path(path: &Utf8Path) -> Utf8PathBuf {
    let mut out = Utf8PathBuf::new();
    for component in path.components() {
        match component {
            Utf8Component::CurDir => {},
            Utf8Component::ParentDir => {
                // A `..` with nothing to pop is at the root (or before the
                // prefix / root component). Just drop.
                out.pop();
            },
            other => out.push(other.as_str()),
        }
    }
    out
}
