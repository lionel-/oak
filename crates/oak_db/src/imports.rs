use std::ops::Range;
use std::sync::Arc;

use aether_path::FilePath;
use camino::Utf8Component;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use oak_semantic::effects::DeclarationTable;
use oak_semantic::effects::DirWalk;
use oak_semantic::resolver::AttachLookup;
use oak_semantic::semantic_index::PathCoverage;
use oak_semantic::Declaration;
use oak_semantic::ImportsResolver;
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
        let mut exports: Vec<_> = self
            .db
            .exports(file)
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

/// Per-build memo for `resolve_effects`, keyed on `(name, attached)`.
/// Sound because the answer only depends on the frozen db, and a
/// `SalsaImportsResolver` lives exactly as long as one `File::semantic_index`
/// build.
#[derive(Default)]
struct EffectsCache {
    entries: FxHashMap<Vec<String>, FxHashMap<String, Option<Arc<Declaration>>>>,
}

impl EffectsCache {
    fn get(&self, name: &str, attached: &[String]) -> Option<Option<Arc<Declaration>>> {
        self.entries.get(attached)?.get(name).cloned()
    }

    fn insert(&mut self, name: &str, attached: &[String], effects: Option<Arc<Declaration>>) {
        self.entries
            .entry(attached.to_vec())
            .or_default()
            .insert(name.to_string(), effects);
    }
}

impl<'db> ImportsResolver for SalsaImportsResolver<'db> {
    fn resolve_source(&mut self, path: &str) -> Option<SourceResolution> {
        let anchor = self.file.anchor_dir(self.db.as_source_db())?;
        let target_path = resolve_relative_to(&anchor, path)?;
        // TODO: a `source()` target outside every workspace root never becomes
        // a `File`, so `file_by_path()` misses it and the names it injects stay
        // invisible. Minting can't happen here, so the work belongs on the
        // write side in `oak_scan`. We should carry the resolved path on the
        // directive even when no `File` exists (today the miss returns `None`
        // and drops it), then have `oak_scan` enumerate source directives after
        // a scan, mint an `OrphanRoot` `File` from disk for each
        // out-of-workspace target, and iterate for `source()` chains. A file
        // watcher is only needed for freshness (re-reading after an external
        // edit), plus GC to drop the orphan once the directive goes away.
        // TODO(diagnostics): Until we support out-of-workspace sourced files,
        // should we at least lint so user knows that we can't analyse the file?
        let file = self.db.as_source_db().file_by_path(&target_path)?;
        Some(self.source_resolution(file))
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

    fn resolve_effects(&mut self, name: &str, attached: &[String]) -> Option<Arc<Declaration>> {
        if let Some(effects) = self.cache.get(name, attached) {
            return effects;
        }
        let effects = self.resolve_effects_uncached(name, attached);
        self.cache.insert(name, attached, effects.clone());
        effects
    }

    fn resolve_qualified_effects(&mut self, package: &str, name: &str) -> Option<Arc<Declaration>> {
        self.qualified_effect(package, name, NamespaceVisibility::Exported)
    }

    fn resolve_internal_effects(&mut self, package: &str, name: &str) -> Option<Arc<Declaration>> {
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
            let Some(binding) = effect_binding(self.db, &layer, name, |_| false) else {
                continue;
            };
            // A stub binds the name but does not establish a lock. Base's
            // own namespace is assignable while its files are being loaded.
            let LayerBinding::Package { package, .. } = binding else {
                return None;
            };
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
        attached: &[String],
        changed: Range<usize>,
    ) -> AttachLookup {
        let db = self.db.as_source_db();
        let layers = self.db.cross_file_layers(self.file, CollationView::Eager);
        // This witness describes only the local eager path. Do not interpret
        // incomplete or competing cross-file/namespace layers as misses.
        if layers.recovered_source_cycle() ||
            !layers.attaches().is_complete() ||
            !layers.enclosing().is_empty() ||
            layers
                .environments
                .lookup_files()
                .any(|file| file != self.file)
        {
            return AttachLookup::Incomplete;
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
            return AttachLookup::Incomplete;
        }
        for (package, site) in walk.packages.into_iter().zip(origins.into_iter().rev()) {
            if site < changed.start {
                break;
            }
            if !attached_package_may_bind(db, package, name) {
                continue;
            }
            // Stub fallback, export patterns and lazy data are useful for
            // indexing or vetoing exactness but do not establish this supplier.
            let Ok(Some(ns)) = package.read_namespace(db) else {
                return AttachLookup::Incomplete;
            };
            if !matches!(
                package.export_status(db, name),
                ExportStatus::Explicit | ExportStatus::Listed
            ) || ns.has_conditional_imports ||
                ns.package_imports.iter().any(|import| {
                    package
                        .dependency(db, import)
                        .is_none_or(|source| attached_package_may_bind(db, source, name))
                }) ||
                lazy_data_contains(db, package, Name::new(db, name)) != Some(false)
            {
                return AttachLookup::Incomplete;
            }
            if !changed.contains(&site) {
                return AttachLookup::NotSupplier;
            }
            if let Some(source) = package.imported_from(db).get(name) {
                let Some(origin) = package.dependency(db, source) else {
                    return AttachLookup::Incomplete;
                };
                if !matches!(
                    origin.export_status(db, name),
                    ExportStatus::Explicit | ExportStatus::Listed
                ) || own_effect(db, origin, name).is_none()
                {
                    return AttachLookup::Incomplete;
                }
            }
            return AttachLookup::Supplier {
                site,
                declaration: package_declaration(db, package, name),
            };
        }
        AttachLookup::NotSupplier
    }

    fn attach_may_bind(&mut self, package: &str, name: &str) -> bool {
        let db = self.db.as_source_db();
        let layers = self.db.cross_file_layers(self.file, CollationView::Eager);
        // Namespace imports outrank the search path regardless of this attach.
        if layers
            .enclosing()
            .iter()
            .any(|layer| effect_binding(self.db, layer, name, |_| false).is_some())
        {
            return false;
        }
        attach_may_bind(
            db,
            self.file,
            &layers.attached_before_own(db),
            package,
            name,
        )
    }

    fn package_exists(&mut self, package: &str) -> bool {
        let source_db = self.db.as_source_db();
        self.file.package_by_name(source_db, package).is_some()
    }

    fn declarations(&self) -> &DeclarationTable {
        self.declarations
    }
}

impl<'db> SalsaImportsResolver<'db> {
    fn qualified_effect(
        &self,
        package: &str,
        name: &str,
        visibility: NamespaceVisibility,
    ) -> Option<Arc<Declaration>> {
        let db = self.db.as_source_db();
        let declaration = self.declarations.lookup(package, name)?;
        let Some(owner) = self.file.package_by_name(db, package) else {
            return Some(declaration);
        };
        owner
            .allows_declaration(db, Name::new(db, name), visibility)
            .then_some(declaration)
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
        attached: &[String],
    ) -> Option<Arc<Declaration>> {
        let layers = self.db.cross_file_layers(self.file, CollationView::Eager);
        let source_db = self.db.as_source_db();

        // `FileLoadLayers::resolution_order()` chooses the seed for this walk,
        // as it does for post-index own-context lookup. The builder has
        // already filtered `attached` for eager/lazy visibility.
        let own = OwnAttaches::from_builder(self.file, attached);

        // The resolver builds this file's index without inherited sourcing
        // layers, so this callback is never used.
        let sourcing_binds = |_: &SourceCallView| false;
        effect_in_layers(
            self.db,
            &layers.resolution_order(source_db, &own),
            name,
            sourcing_binds,
        )
        .declaration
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

/// Check the packages this attach would add, not the first provider on a
/// search path that also includes unrelated packages. A gap prevents proving
/// absence. Read metadata only: this also runs during semantic indexing.
pub(crate) fn attach_may_bind(
    db: &dyn SourceDb,
    file: File,
    seed: &[&str],
    package: &str,
    name: &str,
) -> bool {
    let walk = attach_closure(db, file.environment(db), seed, [package]);
    !walk.is_complete() ||
        walk.packages
            .into_iter()
            .any(|pkg| attached_package_may_bind(db, pkg, name))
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
fn attached_package_may_bind(db: &dyn SourceDb, pkg: Package, name: &str) -> bool {
    let binding = Name::new(db, name);
    lazy_data_contains(db, pkg, binding) != Some(false) ||
        attached_export_may_bind(db, pkg, binding)
}

/// Conservative export check for a possible attach. It needs no package
/// file bindings and makes no assumption about lazy data.
fn attached_export_may_bind(db: &dyn SourceDb, pkg: Package, binding: Name) -> bool {
    *package_layer_binds(db, pkg, binding) || incomplete_export_directives(db, pkg, binding)
}

/// Whether the available export lists leave this name unsettled.
pub(crate) fn incomplete_export_directives(db: &dyn SourceDb, pkg: Package, binding: Name) -> bool {
    pkg.export_in_list(db, binding).is_none()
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
/// reported to the user as `SourceCycle` by the `semantic_index()` recoveries
/// that fire on the files forming it.
fn base_binds_cycle_result<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    base: Package,
    name: Name<'db>,
) -> bool {
    record(db, Recovery::BaseBinds(base, name));
    false
}

/// Resolves a bare `name` call to its NSE effect through `layers`.
pub(crate) fn resolve_effect<'layers>(
    db: &dyn Db,
    layers: &'layers [ResolutionLayer],
    name: &str,
) -> ResolvedEffect<'layers> {
    let sourcing_binds = |view: &SourceCallView| view.binding(db, Name::new(db, name)).is_bound();
    effect_in_layers(ResolverDb::new(db), layers, name, sourcing_binds)
}

/// The effect a bare call resolves to, with the layer that decided it, so
/// that a description of the resolution names what decided it.
pub(crate) struct ResolvedEffect<'layers> {
    pub declaration: Option<Arc<Declaration>>,
    pub layer: Option<&'layers ResolutionLayer>,
}

/// `sourcing_binds` keeps per-call semantic-index reads outside [`ResolverDb`],
/// which restricts the recursive queries available while building an index.
fn effect_in_layers<'layers>(
    db: ResolverDb<'_>,
    layers: &'layers [ResolutionLayer],
    name: &str,
    sourcing_binds: impl Fn(&SourceCallView) -> bool,
) -> ResolvedEffect<'layers> {
    for layer in layers {
        let Some(binding) = effect_binding(db, layer, name, &sourcing_binds) else {
            continue;
        };
        let declaration = match binding {
            LayerBinding::File => None,
            LayerBinding::Package { declaration, .. } => declaration,
        };
        return ResolvedEffect {
            declaration,
            layer: Some(layer),
        };
    }
    ResolvedEffect {
        declaration: None,
        layer: None,
    }
}

/// A binding without a declaration still hides every later declaration.
fn effect_binding<'db>(
    db: ResolverDb<'db>,
    layer: &ResolutionLayer,
    name: &str,
    sourcing_binds: impl Fn(&SourceCallView) -> bool,
) -> Option<LayerBinding<'db>> {
    match layer {
        ResolutionLayer::Base(None) => {
            let declarations = stub_declaration_table(db.as_source_db());
            declarations.lookup_declaration("base", name)?;
            Some(LayerBinding::Package {
                package: "base",
                declaration: declarations.lookup("base", name),
            })
        },
        ResolutionLayer::Base(Some(base)) => layer_binding(db, &ImportLayer::Package(*base), name),
        ResolutionLayer::Import(ImportLayer::SourcingFile(view)) => {
            sourcing_binds(view).then_some(LayerBinding::File)
        },
        ResolutionLayer::Import(layer) => layer_binding(db, layer, name),
    }
}

enum LayerBinding<'db> {
    File,
    /// For `importFrom`, `package` identifies the source package rather than
    /// the importer.
    Package {
        package: &'db str,
        declaration: Option<Arc<Declaration>>,
    },
}

fn layer_binding<'db>(
    db: ResolverDb<'db>,
    layer: &ImportLayer,
    name: &str,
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
            if !package_layer_binds(source_db, *package, Name::new(source_db, name)) {
                return None;
            }
            Some(LayerBinding::Package {
                package: package.name(source_db),
                declaration: package_declaration(source_db, *package, name),
            })
        },
        // `importFrom` shadows deeper search-path bindings even when the source
        // package is unavailable or has no declaration for `name`.
        ImportLayer::From(importer) => {
            let source = importer.imported_from(source_db).get(name)?;
            let declaration = importer
                .dependency(source_db, source)
                .and_then(|package| package_declaration(source_db, package, name));
            Some(LayerBinding::Package {
                package: source,
                declaration,
            })
        },
    }
}

/// Whether an `Import` or `Package` layer for `package` binds `name` during
/// resolver lookup.
///
/// Tracked so the semantic index depends on this answer rather than on
/// [`Package::export_names()`] as a whole. Export names arrive from the sidecar
/// and replace the whole list, so a direct read would rebuild the index of
/// every file that looks up an NSE callee or a `<<-` target through
/// `package`, even when the change concerns other names. The `bool` compares
/// equal across such changes, so Salsa backdates it and keeps the index.
///
/// Reads only package inputs and `SourceDb` queries over them, never the
/// semantic queries, so it cannot take part in a cycle.
#[salsa::tracked]
fn package_layer_binds<'db>(db: &'db dyn SourceDb, package: Package, name: Name<'db>) -> bool {
    // A pattern alone cannot establish a binding here. Consulting the
    // package's file bindings would re-enter semantic indexing.
    package.export_in_list(db, name) == Some(true) ||
        own_effect(db, package, name.text(db)).is_some()
}

/// Follow one explicit re-export without reading either package's files.
fn package_declaration(
    db: &dyn SourceDb,
    package: Package,
    name: &str,
) -> Option<Arc<Declaration>> {
    if let Some(declaration) = own_effect(db, package, name) {
        return Some(declaration);
    }
    if !package.namespace(db).exports.contains_str(name) ||
        package.export_in_list(db, Name::new(db, name)) == Some(false)
    {
        return None;
    }
    let source = package.imported_from(db).get(name)?;
    match package.dependency(db, source) {
        Some(donor) => own_effect(db, donor, name),
        None => stub_declaration_table(db).lookup(source, name),
    }
}

fn own_effect(db: &dyn SourceDb, package: Package, name: &str) -> Option<Arc<Declaration>> {
    let declaration = stub_declaration_table(db).lookup(package.name(db), name)?;
    package
        .allows_declaration(db, Name::new(db, name), NamespaceVisibility::Exported)
        .then_some(declaration)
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
