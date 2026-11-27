use std::borrow::Cow;
use std::iter;
use std::slice;

use biome_rowan::TextSize;
use camino::Utf8Path;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::AttachRegion;
use oak_semantic::semantic_index::ExportsAtSource;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SemanticCall;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SemanticIndex;
use rustc_hash::FxHashSet;

use crate::directory::files_in_directory;
use crate::load_context::load_context;
use crate::load_context::search_path_kind;
use crate::load_context::EnvironmentChain;
use crate::load_context::LoadContext;
use crate::load_context::LoadKind;
use crate::load_context::SearchPathTail;
use crate::recovery::record;
use crate::recovery::Recovery;
use crate::search::attach_closure;
use crate::search::AttachWalk;
use crate::Db;
use crate::Environment;
use crate::File;
use crate::Package;
use crate::SourceDb;

/// A layer in a file's import chain.
///
/// Carries salsa entity ids (`File`, `Package`) end-to-end. No URL or
/// package-name strings cross out of `oak_db` for resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportLayer {
    /// A file whose top level has fully run by the time this layer is read: a
    /// loader environment member, or a sourcing file seen from a lazy context.
    /// Names are resolved through `file.exports(db)`.
    File(File),
    /// A file that sources the one being resolved, seen as of its `source()`
    /// call. The rest of `file` hadn't run by then, so only `exports_so_far`
    /// counts.
    SourcingFile {
        file: File,
        exports_so_far: ExportsAtSource,
    },
    /// The package whose NAMESPACE declares `importFrom(pkg, name)` entries.
    /// [`Package::import_index`] says which entry, if any, binds a given name.
    From(Package),
    /// A NAMESPACE `import(pkg)` layer. Exposes the package's exports but
    /// not its lazy data, which R excludes from the imports environment.
    Import(Package),
    /// A search-path package, attached by `library()`, `require()`, or by
    /// default. Exposes exports and lazy data names. [`File::imports()`]
    /// omits packages absent from the environment that resolves them. Package
    /// code also uses a `base` layer for the base namespace, which its lookup
    /// reaches before anything attached.
    Package(Package),
}

/// Cross-file layers visible while a file loads.
///
/// `enclosing` contains definitions, NAMESPACE imports and, for a namespace
/// context, the base namespace, in lookup order.
/// `attaches` holds inherited and loader attaches. `tail` is
/// the search-path suffix R searches last.
///
/// Keep `tail` unexpanded until [`Self::lookup_order`]. Materializing a sourced
/// file's tail first would put its caller's attaches below `base`.
///
/// The file's own attaches are omitted to avoid reading its semantic index while
/// it is building. [`File::imports`] reads them from the index, while
/// [`SalsaImportsResolver`] uses the builder's flow-ordered set.
///
/// [`SalsaImportsResolver`]: crate::imports::SalsaImportsResolver
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct CrossFileLayers {
    pub enclosing: Vec<ImportLayer>,
    pub attaches: Vec<ImportLayer>,
    pub tail: SearchPathTail,
    /// True only when the cycle handler recovers [`File::cross_file_layers()`].
    /// [`File::diagnostics()`] reports `SourceCycle` when true. Files that
    /// inherit recovered layers are downstream from the cycle, so they keep this
    /// false.
    pub recovered_source_cycle: bool,
}

/// Loader environments retain the current file's execution position without
/// reading its semantic index. Its definitions are supplied by the resolver;
/// import projections omit it to prevent recursive own-index demands.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct FileLoadLayers {
    pub environments: EnvironmentChain,
    pub current_file: File,
    pub layers: CrossFileLayers,
}

impl FileLoadLayers {
    fn definition_layers(&self) -> impl Iterator<Item = ImportLayer> + '_ {
        self.environments
            .lookup_files()
            .filter(|file| *file != self.current_file)
            .map(ImportLayer::File)
            .chain(self.layers.enclosing.iter().cloned())
    }

    fn import_layers(&self) -> CrossFileLayers {
        CrossFileLayers {
            enclosing: self.definition_layers().collect(),
            attaches: self.layers.attaches.clone(),
            tail: self.layers.tail,
            recovered_source_cycle: false,
        }
    }

    pub(crate) fn lookup_order<'a>(
        &'a self,
        db: &'a dyn SourceDb,
        own: &'a [ImportLayer],
    ) -> impl Iterator<Item = ImportLayer> + 'a {
        self.environments
            .lookup_files()
            .filter(|file| *file != self.current_file)
            .map(ImportLayer::File)
            .chain(self.layers.lookup_order(db, own))
    }
}

impl CrossFileLayers {
    /// The layers as a single lookup-ordered list, splicing the file's own
    /// `library()` attaches into the band between the definition/namespace
    /// layers (which outrank them) and the rest of the search path.
    pub(crate) fn lookup_order<'a>(
        &'a self,
        db: &dyn SourceDb,
        own: &'a [ImportLayer],
    ) -> impl Iterator<Item = ImportLayer> + 'a {
        self.lookup_order_with_tail(db, own, self.tail)
    }

    /// [`Self::lookup_order()`], ending in `tail` instead of `self.tail`.
    fn lookup_order_with_tail<'a>(
        &'a self,
        db: &dyn SourceDb,
        own: &'a [ImportLayer],
        tail: SearchPathTail,
    ) -> impl Iterator<Item = ImportLayer> + 'a {
        // A namespace context already searched `base` among its enclosing
        // layers. A repeat can bind nothing new and would only duplicate
        // reports.
        let tail = tail
            .layers(db)
            .into_iter()
            .filter(|layer| !self.enclosing.contains(layer));
        let attaches = own
            .iter()
            .chain(self.attaches.iter())
            .cloned()
            .chain(tail)
            .map(|layer| (layer, true))
            .collect();
        self.enclosing.iter().cloned().chain(
            without_reattaches(attaches)
                .into_iter()
                .map(|(layer, _)| layer),
        )
    }
}

/// Drop package layers that a lower attach band already put on the search
/// path. `layers` are the attach bands in lookup order (own attaches,
/// inherited and loader attaches, tail), each paired with whether it is
/// certain. R's `library()` leaves a package already in `search()` where it
/// is, so of a package's occurrences only the lowest, earliest attached, is
/// real. Each band's [`attach_closure()`] skips packages attached within that
/// band; this handles packages attached across bands.
///
/// An occurrence is dropped only when a lower one is certain. A possible
/// attach, from a `source()` call that may not run, doesn't remove a higher
/// certain one, since without it the higher attach is the real one.
fn without_reattaches(layers: Vec<(ImportLayer, bool)>) -> Vec<(ImportLayer, bool)> {
    let mut attached = FxHashSet::default();
    let mut kept: Vec<_> = layers
        .into_iter()
        .rev()
        .filter(|(layer, certain)| {
            let ImportLayer::Package(package) = layer else {
                return true;
            };
            if attached.contains(package) {
                return false;
            }
            if *certain {
                attached.insert(*package);
            }
            true
        })
        .collect();
    kept.reverse();
    kept
}

impl SearchPathTail {
    fn layers(self, db: &dyn SourceDb) -> Vec<ImportLayer> {
        match self {
            SearchPathTail::Base(environment) => base_layer(db, environment).into_iter().collect(),
            SearchPathTail::Default(environment) => default_search_path_layers(db, environment),
        }
    }
}

/// Which of a file's own `library()` attaches a caller sees.
#[derive(Clone, Copy)]
enum AttachView<'a> {
    /// Every attach in the file.
    ///
    /// Over-approximates on two axes. An attach in a function body counts even
    /// though the body may never run, and a conditional one counts even though
    /// its branch may not have been taken.
    Anywhere,
    /// Unconditional attaches in eager scopes, visible after the file finishes.
    ///
    /// Lazy bodies and conditional arms may not run, so their attaches are
    /// excluded.
    Eof,
    /// Attaches visible at `offset` in the lazy scope `scope_id`.
    ///
    /// An attach in `scope_id` itself or an enclosing lazy body applies only after its
    /// `library()` call. On the other hand, the lazy view treats an
    /// unconditional top-level attach as visible regardless of position, which
    /// over-approximates this case:
    ///
    /// ```r
    /// f <- function() {
    ///     cli_alert("x")
    /// }
    ///
    /// f()
    /// library(cli)
    /// ```
    ///
    /// `f()` runs before `library(cli)`, so the attach is unavailable at
    /// `cli_alert()`. In the future, call analysis could detect that order.
    ///
    /// Conditional attaches remain limited to their arm, and child or sibling
    /// bodies do not reach `scope_id`.
    Lazy { offset: TextSize, scope_id: ScopeId },
    /// Attaches in eager scopes that are visible at any of `offsets`.
    ///
    /// Attaches in lazy bodies and after every offset are excluded. Multiple
    /// offsets represent distinct `source()` sites, which may have different
    /// attach views.
    ///
    /// ```r
    /// library(pkga)
    /// source("init.R")
    ///
    /// library(pkgb)
    /// source("init.R")
    /// ```
    ///
    /// or
    ///
    /// ```r
    /// library(pkga)
    /// if (cond1) {
    ///   source("init.R")
    /// }
    /// library(pkgb)
    /// ...
    /// if (cond2) {
    ///   source("init.R")
    /// }
    /// ```
    ///
    /// `init.R` runs twice, represented by an offset for each `source()`
    /// call. It sees `pkga` in both cases but only the second run sees `pkgb`.
    Eager(&'a [TextSize]),
}

impl AttachView<'_> {
    fn sees(&self, index: &SemanticIndex, call: &SemanticCall, region: &AttachRegion) -> bool {
        match *self {
            AttachView::Anywhere => true,
            AttachView::Eof => {
                index.scope_is_eager(call.scope()) && matches!(region, AttachRegion::Unconditional)
            },
            AttachView::Lazy {
                offset,
                scope_id: scope,
            } => match index.enclosing_lazy_scope(call.scope()) {
                // The lazy view treats unconditional top-level attaches as
                // preceding every body. Conditional attaches stay in their arm.
                None => match region {
                    AttachRegion::Unconditional => true,
                    AttachRegion::Conditional { .. } => region.contains(call, offset),
                },
                // A lazy body's attach reaches only that body and its descendants,
                // and only after the call returns.
                Some(unit) => {
                    index
                        .ancestor_scope_ids(scope)
                        .any(|ancestor| ancestor == unit) &&
                        region.contains(call, offset)
                },
            },
            AttachView::Eager(offsets) => {
                index.scope_is_eager(call.scope()) &&
                    offsets.iter().any(|&offset| region.contains(call, offset))
            },
        }
    }
}

/// Layers that a sourcing file makes visible to the sourced file. `file` is the
/// file holding the `source()` call.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct InheritedLayers {
    pub file: File,
    pub layers: CrossFileLayers,
    /// Search-path tails of the files that source `file`, transitively,
    /// deduplicated and excluding `layers.tail`. `layers.tail` is `file`'s
    /// own. Grandparent layers are merged into `layers`, but each tail
    /// expands in its own environment, so every tail is a separate lookup
    /// context (see [`InheritedLayers::tails()`]).
    pub outer_tails: Vec<SearchPathTail>,
    /// Eager call alternatives replace the direct parent's contribution. The
    /// remaining layers are shared with the flattened completion view.
    calls: Vec<SourceCallLayers>,
    shared_enclosing: usize,
    shared_attaches: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceCallLayers {
    enclosing: Vec<ImportLayer>,
    attaches: Vec<ImportLayer>,
    possible: bool,
}

impl InheritedLayers {
    /// The tails of the contexts `file` runs in: standalone, then under each
    /// distinct tail of the files that source it. A helper sourced from two
    /// environments passes both tails on to the files it sources.
    fn tails(&self) -> impl Iterator<Item = SearchPathTail> + '_ {
        iter::once(self.layers.tail).chain(self.outer_tails.iter().copied())
    }
}

/// The point in a package's load at which a file views its collation siblings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "fuzz", derive(serde::Serialize, serde::Deserialize))]
pub enum CollationView {
    /// In load order (a top-level statement): only siblings sourced before this
    /// point have loaded, so a name defined later in the collation isn't visible.
    Eager,
    /// The code runs after the whole collation has loaded (a function body,
    /// or end-of-file), so every sibling is visible.
    Deferred,
}

/// An import view combines the collation files that have loaded with the file's
/// attaches that have run. Keeping them together ensures offset-based and
/// offset-independent lookups use the same visibility rules.
#[derive(Clone, Copy)]
struct ImportView<'a> {
    collation: CollationView,
    attaches: AttachView<'a>,
}

impl<'a> ImportView<'a> {
    /// Visibility after the file finishes: every collation sibling and its
    /// unconditional top-level attaches.
    const DEFERRED: Self = Self {
        collation: CollationView::Deferred,
        attaches: AttachView::Eof,
    };

    /// Eager scopes see preceding collation files and attaches that have run.
    /// Lazy scopes see the complete collation and attaches visible from their
    /// containing scope. The scope comes from [`File::cursor_scope()`].
    fn at(db: &dyn Db, file: File, offset: &'a TextSize) -> Self {
        let index = file.semantic_index(db);
        let cursor_scope = file.cursor_scope(db, *offset);

        match index.scope_is_eager(cursor_scope) {
            true => Self {
                collation: CollationView::Eager,
                attaches: AttachView::Eager(slice::from_ref(offset)),
            },
            false => Self {
                collation: CollationView::Deferred,
                attaches: AttachView::Lazy {
                    offset: *offset,
                    scope_id: cursor_scope,
                },
            },
        }
    }
}

#[salsa::tracked]
impl File {
    /// Every import layer this file could see, in R's lookup (LIFO) priority
    /// order. Symbols that don't have local bindings (are unbound in the file's
    /// semantic index) can be resolved against these imports.
    ///
    /// Models code that runs after the file finishes. Every collation sibling
    /// and unconditional top-level attach is visible, even when the
    /// `library()` call appears later in the file. Attaches inside lazy bodies
    /// or conditional arms do not contribute because their code may not run.
    ///
    /// `library()` calls further down the file come earlier in the returned
    /// `Vec`, and collation files later in the package come earlier too. The
    /// first hit in a forward search then matches R's runtime semantics (last
    /// attached / latest sourced wins).
    ///
    /// Offset-independent and stable across cursor moves. Recomputed only when
    /// the file's package membership, NAMESPACE, or this file's semantic calls
    /// actually change. See [`File::imports_at`] for the position-specific
    /// variant.
    #[salsa::tracked(returns(ref))]
    pub fn imports(self, db: &dyn Db) -> Vec<ImportLayer> {
        self.imports_in(db, ImportView::DEFERRED)
    }

    /// Import layers visible at an `offset` in a file:
    ///
    /// - **Cursor in lazy context**: every collation sibling and unconditional
    ///   top-level attach is visible. Attaches from the current or enclosing lazy
    ///   body must precede the cursor, and conditional attaches remain limited to
    ///   the arm that attaches them.
    ///
    /// - **Top-level cursor (script)**: `library()` calls before `offset`,
    ///   most recently attached first. A script in an `R/` directory also
    ///   sees its collation predecessors, most recently sourced first, the
    ///   same convention as a package file and as with `shiny.autoload.r`.
    ///
    /// - **Top-level cursor (package)**: only collation predecessors
    ///   of this file. Most recently sourced predecessor comes
    ///   first. The package imports and base namespace follow, then the
    ///   package's `Depends` and `base` on the search path, which lookup
    ///   omits as a repeat.
    ///
    /// [`File::cursor_scope()`] determines whether the cursor gets the eager
    /// or lazy view, including between tokens and in unfinished functions.
    ///
    /// Plain method rather than `#[salsa::tracked]`. Tracking would key the
    /// cache on `(self, offset)`, creating one entry per cursor position.
    /// Skipping the cache is fine because the body just reads already-cached
    /// subqueries (`cross_file_layers()`, `semantic_index()`, `parse()`) and
    /// applies an O(n) filter.
    pub fn imports_at(self, db: &dyn Db, offset: TextSize) -> Vec<ImportLayer> {
        self.imports_in(db, ImportView::at(db, self, &offset))
    }

    /// Return [`File::imports_at()`] and the insertion index for this file's
    /// top-level definitions. Loader environment files loaded after this file
    /// outrank its definitions in lookup order. Earlier files and the remaining
    /// layers rank below them.
    pub(crate) fn imports_and_own_position_at(
        self,
        db: &dyn Db,
        offset: TextSize,
    ) -> (Vec<ImportLayer>, usize) {
        let view = ImportView::at(db, self, &offset);
        // `imports_in()` starts with the environment files minus this one, in
        // lookup order, whether or not other files source this one.
        let own_position = self
            .cross_file_layers(db, view.collation)
            .environments
            .lookup_files()
            .take_while(|file| *file != self)
            .count();
        (self.imports_in(db, view), own_position)
    }

    fn imports_in(self, db: &dyn Db, view: ImportView<'_>) -> Vec<ImportLayer> {
        let layers = self.resolution_layers(db, view.collation);
        let own = self.attach_layers(db, view.attaches);
        layers.lookup_order(db, &own).collect()
    }

    /// The file's own layers and the layers it inherits from the files that
    /// source it, flattened into one lookup order.
    fn resolution_layers(self, db: &dyn Db, view: CollationView) -> CrossFileLayers {
        let inherited = self.inherited_layers(db, view);
        if inherited.is_empty() {
            return self.cross_file_layers(db, view).import_layers();
        }

        let mut enclosing = Vec::new();
        let mut attaches = Vec::new();
        for layers in self.layers_by_sourcing_file(db, view) {
            enclosing.extend(layers.enclosing.iter().cloned());
            attaches.extend(layers.attaches.iter().cloned());
        }

        // `LoadKind::Namespace` excludes source-site inheritance, leaving only
        // contexts with the default session search path. The flattened view
        // expands one tail in this file's environment. Only per-context lookups
        // can keep each sourcing file's tail separate.
        CrossFileLayers {
            enclosing,
            attaches,
            tail: self.cross_file_layers(db, view).layers.tail,
            recovered_source_cycle: false,
        }
    }

    /// Namespace imports, own attaches, loader attaches, and the search-path
    /// tail, without environment file contributions or sourcing alternatives.
    ///
    /// Tracked so the `no_eq` semantic index read by `attach_layers()` cannot
    /// invalidate `resolve()` when the resulting fallback layers are unchanged.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn loader_fallback(self, db: &dyn Db) -> Vec<ImportLayer> {
        self.loader_fallback_in(db, ImportView::DEFERRED)
    }

    /// Position-specific loader fallback, without a per-offset tracked cache.
    pub(crate) fn loader_fallback_at(self, db: &dyn Db, offset: TextSize) -> Vec<ImportLayer> {
        self.loader_fallback_in(db, ImportView::at(db, self, &offset))
    }

    fn loader_fallback_in(self, db: &dyn Db, view: ImportView<'_>) -> Vec<ImportLayer> {
        let layers = &self.cross_file_layers(db, view.collation).layers;
        let own = self.attach_layers(db, view.attaches);
        layers.lookup_order(db, &own).collect()
    }

    /// One lookup-ordered alternative per file that sources this file (see
    /// [`File::inherited_layers`]) and per search-path tail it runs under
    /// ([`InheritedLayers::tails()`]), excluding the loader's own environment.
    ///
    /// The alternatives are resolved independently, not as a priority order.
    /// Symbols resolve in each and are returned as a union of results.
    ///
    /// Tracked query, firewall between `resolve()` and the `no_eq`
    /// `semantic_index` read by `attach_layers()`.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn imports_by_sourcing_file(self, db: &dyn Db) -> Vec<Vec<ImportLayer>> {
        self.imports_by_sourcing_file_in(db, ImportView::DEFERRED)
    }

    fn imports_by_sourcing_file_in(
        self,
        db: &dyn Db,
        view: ImportView<'_>,
    ) -> Vec<Vec<ImportLayer>> {
        self.map_sourcing_contexts(db, view, |site, tail, own| {
            site.layers.lookup_order_with_tail(db, own, tail).collect()
        })
    }

    /// Eager calls have independent lookup orders. A function-body call can
    /// run before the parent's definitions and attaches, so those layers
    /// contribute candidates without masking a later layer.
    pub(crate) fn sourcing_alternatives_at(
        self,
        db: &dyn Db,
        offset: TextSize,
    ) -> Vec<(File, Vec<(ImportLayer, bool)>)> {
        let view = ImportView::at(db, self, &offset);
        let inherited = self.inherited_layers(db, view.collation);
        if inherited.is_empty() {
            return Vec::new();
        }
        let own = self.attach_layers(db, view.attaches);
        let mut alternatives = Vec::new();
        for site in inherited {
            if site.calls.is_empty() {
                for tail in site.tails() {
                    let layers = site
                        .layers
                        .lookup_order_with_tail(db, &own, tail)
                        .map(|layer| (layer, true))
                        .collect();
                    alternatives.push((site.file, layers));
                }
            }
            for call in &site.calls {
                for tail in site.tails() {
                    let certain = |layer: &ImportLayer| (layer.clone(), true);
                    let direct = |layer: &ImportLayer| (layer.clone(), !call.possible);
                    let attaches = own
                        .iter()
                        .map(certain)
                        .chain(call.attaches.iter().map(direct))
                        .chain(
                            site.layers.attaches[site.shared_attaches..]
                                .iter()
                                .map(certain),
                        )
                        .chain(tail.layers(db).into_iter().map(|layer| (layer, true)))
                        .collect();
                    let layers = call
                        .enclosing
                        .iter()
                        .map(direct)
                        .chain(
                            site.layers.enclosing[site.shared_enclosing..]
                                .iter()
                                .map(certain),
                        )
                        .chain(without_reattaches(attaches))
                        .collect();
                    alternatives.push((site.file, layers));
                }
            }
        }
        alternatives
    }

    /// Map each sourcing context of `view`, one per sourcing file and tail,
    /// passing this file's own attaches, which every context splices into its
    /// lookup order. The attaches are read only when some file sources this
    /// one.
    fn map_sourcing_contexts<T>(
        self,
        db: &dyn Db,
        view: ImportView<'_>,
        map: impl Fn(&InheritedLayers, SearchPathTail, &[ImportLayer]) -> T,
    ) -> Vec<T> {
        let inherited = self.inherited_layers(db, view.collation);
        if inherited.is_empty() {
            return Vec::new();
        }
        let own = self.attach_layers(db, view.attaches);
        inherited
            .iter()
            .flat_map(|site| site.tails().map(move |tail| (site, tail)))
            .map(|(site, tail)| map(site, tail, &own))
            .collect()
    }

    /// Returns one import chain for each inherited sourcing context, paired with
    /// its direct sourcing file. A sourcing file run under several search-path
    /// tails yields one chain per tail. It excludes this file's own context
    /// because callers compare each inherited chain with
    /// [`File::standalone_imports()`].
    ///
    /// Not tracked. [`File::diagnostics()`] already reads the `no_eq` semantic
    /// index, so this query cannot add a tracked cache boundary.
    pub(crate) fn inherited_imports_by_sourcing_file(
        self,
        db: &dyn Db,
    ) -> Vec<(File, Vec<ImportLayer>)> {
        let own = self.attach_layers(db, AttachView::Anywhere);
        self.inherited_layers(db, CollationView::Deferred)
            .iter()
            .flat_map(|site| site.tails().map(move |tail| (site, tail)))
            .map(|(site, tail)| {
                let layers = site.layers.lookup_order_with_tail(db, &own, tail);
                (site.file, layers.collect())
            })
            .collect()
    }

    /// The file's own layers, plus one alternative per file that sources it.
    fn layers_by_sourcing_file<'db>(
        self,
        db: &'db dyn Db,
        view: CollationView,
    ) -> Vec<Cow<'db, CrossFileLayers>> {
        let mut alternatives = vec![Cow::Owned(self.cross_file_layers(db, view).import_layers())];
        alternatives.extend(
            self.inherited_layers(db, view)
                .iter()
                .map(|site| Cow::Borrowed(&site.layers)),
        );
        alternatives
    }

    /// The layers `self` inherits from each file that sources it, one entry per
    /// file in `self.sourced_by(db)`, each recursively including what that file
    /// itself inherits. That recursion is what makes inheritance transitive
    /// across a `main.R -> setup.R -> helpers.R` chain.
    ///
    /// Empty for a file with an explicit load order.
    ///
    /// Defensive fallback. A `sourced_by()` edge is created only after the
    /// resolver reads `exports(target)`, so a `source()` cycle re-enters
    /// `exports()` or `semantic_index()` before `inherited_layers()`. The
    /// `NoopImportsResolver` rebuild removes the source sites that could
    /// otherwise re-enter this query.
    #[salsa::tracked(returns(ref), cycle_result =
    inherited_layers_cycle_result)]
    pub(crate) fn inherited_layers(self, db: &dyn Db, view: CollationView) -> Vec<InheritedLayers> {
        if load_context(db, self, view).kind.fixes_load_order() {
            return Vec::new();
        }

        self.sourced_by(db)
            .iter()
            .map(|&sourcing_file| build_inherited_layers(db, self, sourcing_file, view))
            .collect()
    }

    /// Bare [`File::imports`], without inheritance.
    pub(crate) fn standalone_imports(self, db: &dyn Db) -> Vec<ImportLayer> {
        let own = self.attach_layers(db, AttachView::Anywhere);
        self.cross_file_layers(db, CollationView::Deferred)
            .lookup_order(db, &own)
            .collect()
    }

    /// The packages [`File::attach_walk()`] attaches for `view`, as layers in
    /// lookup order.
    fn attach_layers(self, db: &dyn Db, view: AttachView<'_>) -> Vec<ImportLayer> {
        self.attach_walk(db, view).into_layers()
    }

    /// Walk the `library()` and `require()` calls visible to `view` in call
    /// order with one [`attach_closure()`] in the file's environment, so a
    /// package attached by an earlier call is not attached again. Reads the
    /// file's own semantic index.
    ///
    /// Packages the file's search-path tail attaches count as attached
    /// already. Every lookup context of the file shares that tail's kind:
    /// source-site inheritance only reaches session contexts.
    fn attach_walk(self, db: &dyn Db, view: AttachView<'_>) -> AttachWalk {
        let index = self.semantic_index(db);
        let mut names: Vec<&str> = attach_calls(index)
            .filter(|(call, _, region)| view.sees(index, call, region))
            .map(|(_, package, _)| package.as_str())
            .collect();
        // `attach_calls()` yields the latest call first.
        names.reverse();
        let attached = search_path_kind(db, self).attached_names();
        attach_closure(db, self.environment(db), attached, names)
    }

    /// The cross-file layers this file sees at load time, excluding its own
    /// attaches (see [`CrossFileLayers`]). Never reads the file's own semantic
    /// index, so it's safe to call while that index is being built.
    ///
    /// Tracked and keyed on `(self, view)`. Resolving one file's effects reads
    /// this once per annotated call, and each rebuild walks every collation
    /// predecessor's `attached_packages`, so recomputing it per call would be
    /// O(predecessors) each time.
    ///
    /// Resolving a collation predecessor's `source()` call can re-enter a cold
    /// `(self, Eager)` query. Which query becomes Salsa's repeated key depends
    /// on the entry point, so recovery is required here as well as in
    /// `semantic_index()`.
    #[salsa::tracked(returns(ref), cycle_result = cross_file_layers_cycle_result)]
    pub(crate) fn cross_file_layers(self, db: &dyn Db, view: CollationView) -> FileLoadLayers {
        let context = load_context(db, self, view);
        let mut file_layers = lower_load_context(db, self, &context);
        // Deferred successors should outrank this file's own attaches. Keeping
        // them below only loses names shadowed by a package a successor reattaches.
        let visible_files: Vec<File> = context
            .environments
            .lookup_files()
            .filter(|member| *member != self)
            .collect();
        let layers = &mut file_layers.layers;
        let mut attaches = predecessor_attach_walk(db, layers.tail, &visible_files).into_layers();
        attaches.append(&mut layers.attaches);
        layers.attaches = attaches;
        file_layers
    }

    /// The collation members of `self`'s own `R/` directory, in load order.
    ///
    /// Path-based only. The scan-time resolver
    /// ([`SalsaImportsResolver`](crate::imports::SalsaImportsResolver)) calls
    /// `cross_file_layers` while `self`'s own semantic index is still being
    /// built. The query can't recurse into the index.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn collation_siblings(self, db: &dyn SourceDb) -> Vec<File> {
        let Some(dir) = self.path(db).as_path().and_then(Utf8Path::parent) else {
            return Vec::new();
        };
        files_in_directory(db, dir)
    }
}

/// Omits predecessor attaches when `cross_file_layers()` is Salsa's repeated key.
/// This is its only re-entrant dependency. Collation visibility, NAMESPACE imports,
/// and the search-path tail remain available.
fn cross_file_layers_cycle_result(
    db: &dyn Db,
    _id: salsa::Id,
    file: File,
    view: CollationView,
) -> FileLoadLayers {
    record(db, Recovery::CrossFileLayers(file, view));
    cross_file_layers_fallback(db, file, view)
}

fn cross_file_layers_fallback(
    db: &dyn SourceDb,
    file: File,
    view: CollationView,
) -> FileLoadLayers {
    let mut file_layers = lower_load_context(db, file, &load_context(db, file, view));
    file_layers.layers.recovered_source_cycle = true;
    file_layers
}

/// Return no inherited layers when this query is Salsa's repeated key in a
/// `source()` cycle.
fn inherited_layers_cycle_result(
    db: &dyn Db,
    _id: salsa::Id,
    file: File,
    view: CollationView,
) -> Vec<InheritedLayers> {
    record(db, Recovery::InheritedLayers(file, view));
    Vec::new()
}

/// What `sourcing_file` contributes to `target`, its own bands plus what it
/// inherits in turn.
///
/// Collation predecessors rank below inherited attaches because they run
/// outside the sourcing chain.
fn build_inherited_layers(
    db: &dyn Db,
    file: File,
    source_site: File,
    view: CollationView,
) -> InheritedLayers {
    let mut offsets = Vec::new();
    let mut lazy = false;
    if view == CollationView::Eager {
        let index = source_site.semantic_index(db);
        for site in source_site.source_sites(db) {
            if site.target() != Some(file) {
                continue;
            }
            if !index.scope_is_eager(site.scope()) {
                lazy = true;
            } else if offsets.last() != Some(&site.offset()) {
                offsets.push(site.offset());
            }
        }
    }
    let direct = |positions: Option<&[TextSize]>| {
        let mut enclosing = Vec::new();
        let attach_view = match positions {
            Some(positions) => {
                enclosing.extend(
                    loaded_before(db, source_site, file, positions)
                        .into_iter()
                        .map(ImportLayer::File),
                );
                let snapshot = source_site.semantic_index(db).exports_at_sources(positions);
                enclosing.push(match snapshot {
                    Some(exports_so_far) => ImportLayer::SourcingFile {
                        file: source_site,
                        exports_so_far,
                    },
                    None => ImportLayer::File(source_site),
                });
                AttachView::Eager(positions)
            },
            None => {
                enclosing.push(ImportLayer::File(source_site));
                match view {
                    CollationView::Eager => AttachView::Anywhere,
                    CollationView::Deferred => AttachView::Eof,
                }
            },
        };
        SourceCallLayers {
            enclosing,
            attaches: source_site.attach_layers(db, attach_view),
            possible: positions.is_none() && view == CollationView::Eager,
        }
    };
    let merged = direct((!lazy && !offsets.is_empty()).then_some(offsets.as_slice()));
    // A lone pinned call has the same layers and certainty as the flat view.
    let mut calls = Vec::new();
    if offsets.len() > 1 || lazy {
        calls.extend(
            offsets
                .iter()
                .map(|offset| direct(Some(std::slice::from_ref(offset)))),
        );
    }
    if view == CollationView::Eager && (lazy || offsets.is_empty()) {
        calls.push(merged.clone());
    }
    let mut enclosing = merged.enclosing;
    let mut attaches = merged.attaches;
    let shared_enclosing = enclosing.len();
    let shared_attaches = attaches.len();
    let own_cross = source_site.cross_file_layers(db, view);
    let grandparents = source_site.inherited_layers(db, view);
    enclosing.extend(own_cross.definition_layers());
    enclosing.extend(
        grandparents
            .iter()
            .flat_map(|site| site.layers.enclosing.iter().cloned()),
    );

    attaches.extend(
        grandparents
            .iter()
            .flat_map(|site| site.layers.attaches.iter().cloned()),
    );
    attaches.extend(own_cross.layers.attaches.iter().cloned());

    let tail = own_cross.layers.tail;
    let mut outer_tails: Vec<SearchPathTail> = Vec::new();
    for outer in grandparents.iter().flat_map(InheritedLayers::tails) {
        if outer != tail && !outer_tails.contains(&outer) {
            outer_tails.push(outer);
        }
    }

    InheritedLayers {
        file: source_site,
        layers: CrossFileLayers {
            enclosing,
            attaches,
            tail,
            recovered_source_cycle: false,
        },
        outer_tails,
        calls,
        shared_enclosing,
        shared_attaches,
    }
}

/// Files loaded before `file` by the calls at `offsets`, in reverse load
/// order.
///
/// One Source effect can expand to several targets (`sourceDir()`), which share
/// the call's offset. Only the targets ahead of `file` in its own group have run
/// by the time `file` does.
fn loaded_before(db: &dyn Db, source_file: File, file: File, offsets: &[TextSize]) -> Vec<File> {
    let sites = source_file.source_sites(db);
    let mut loaded = Vec::new();

    // Descending, so the latest call's targets rank first.
    for &offset in offsets.iter().rev() {
        let targets: Vec<File> = sites
            .iter()
            .filter(|site| site.offset() == offset)
            .filter_map(|site| site.target())
            .collect();
        let Some(own) = targets.iter().position(|target| *target == file) else {
            continue;
        };

        for &target in targets[..own].iter().rev() {
            if !loaded.contains(&target) {
                loaded.push(target);
            }
        }
    }
    loaded
}

/// The file's `library()` and `require()` calls in lookup priority order
/// (latest call first), with their packages and visibility regions.
fn attach_calls(
    index: &SemanticIndex,
) -> impl Iterator<Item = (&SemanticCall, &String, &AttachRegion)> {
    index
        .semantic_calls()
        .iter()
        .rev()
        .filter_map(|call| match call.kind() {
            SemanticCallKind::Attach { package, region } => Some((call, package, region)),
            // A `library()` inside the sourced file is forwarded separately
            // by the semantic index builder as its own `Attach`, scoped to
            // this `source()`.
            SemanticCallKind::Source { .. } => None,
        })
}

/// Lowers a context while preserving resolver precedence. Visible definitions,
/// NAMESPACE imports and the base namespace rank above the file's attaches,
/// and loader-provided search-path layers rank below them. Predecessor
/// attaches are added only by the normal query, because reading them can
/// re-enter semantic analysis.
///
/// Keep the context's [`LoadKind::environment()`] in the tail so lookup
/// can expand the tail against the same libraries later.
pub(crate) fn lower_load_context(
    db: &dyn SourceDb,
    file: File,
    context: &LoadContext,
) -> FileLoadLayers {
    let LoadContext {
        kind,
        environments,
        implicit_attaches: _,
        search_path,
        loader: _,
    } = context;

    let environment = kind.environment(db, file);

    let mut enclosing = Vec::new();
    if let LoadKind::Namespace(package) = kind {
        let namespace = package.namespace(db);
        extend_with_namespace_imports(*package, namespace, &mut enclosing);
        extend_with_namespace_package_imports(db, *package, namespace, &mut enclosing);

        // R searches the base namespace right after a namespace's imports,
        // before anything attached. `base`'s own files already are that
        // namespace.
        if let Some(base) = base_layer(db, environment) {
            if base != ImportLayer::Package(*package) {
                enclosing.push(base);
            }
        }
    }

    let attaches = loader_attach_walk(db, file, context).into_layers();

    FileLoadLayers {
        environments: environments.clone(),
        current_file: file,
        layers: CrossFileLayers {
            enclosing,
            attaches,
            tail: search_path.tail(environment),
            recovered_source_cycle: false,
        },
    }
}

/// The packages `context`'s loader attaches for `file`, including those they
/// attach in turn, resolved in the loader's [`LoadKind::environment()`].
/// Packages the context's search-path tail attaches count as attached
/// already, so a `Depends: stats` stays in the tail.
///
/// A testthat run (`tests/testthat.R`) attaches `testthat` and then loads the
/// package, which attaches its `Depends`. Implicit attaches therefore come
/// first in runtime order, and the package's `Depends` rank above them.
fn loader_attach_walk(db: &dyn SourceDb, file: File, context: &LoadContext) -> AttachWalk {
    let attached = context.search_path.attached_names();
    let mut names: Vec<&str> = context.implicit_attaches.clone();
    if let LoadKind::Namespace(package) = context.kind {
        let depends = package.depends(db).as_deref().unwrap_or_default();
        names.extend(depends.iter().map(String::as_str));
    }
    let environment = context.kind.environment(db, file);
    attach_closure(db, environment, attached, names)
}

/// Walk the predecessors' attachments in the environment of the loader's
/// search-path `tail`, not the predecessor's, treating the tail's packages as
/// attached already. `files` must be in lookup order (latest file first).
/// The files run in one session, so one [`attach_closure()`] covers them all
/// in runtime order and a package attached by an earlier file is not attached
/// again. Reads [`File::attached_packages()`] on predecessors, never the
/// caller's own index.
fn predecessor_attach_walk(db: &dyn Db, tail: SearchPathTail, files: &[File]) -> AttachWalk {
    // Runtime order: earliest file first, each file's attaches in call order.
    // Reading the earliest file first also keeps stack depth low: each
    // predecessor's index demands its own predecessors' indices, which are
    // then already built.
    let names = files
        .iter()
        .rev()
        .flat_map(|file| file.attached_packages(db).iter())
        .map(|name| name.text(db).as_str());
    attach_closure(db, tail.environment(), tail.attached_names(), names)
}

/// Push the `From` layer if `package`'s namespace has any `importFrom` entries.
fn extend_with_namespace_imports(
    package: Package,
    namespace: &Namespace,
    layers: &mut Vec<ImportLayer>,
) {
    if namespace.imports.is_empty() {
        return;
    }
    layers.push(ImportLayer::From(package));
}

/// A missing `import(pkg)` source adds no layer, unlike `importFrom()`,
/// which names a binding even when its source package is unknown.
fn extend_with_namespace_package_imports(
    db: &dyn SourceDb,
    package: Package,
    namespace: &Namespace,
    layers: &mut Vec<ImportLayer>,
) {
    for pkg_name in &namespace.package_imports {
        if let Some(pkg) = package.dependency(db, pkg_name) {
            layers.push(ImportLayer::Import(pkg));
        }
    }
}

/// `base`, the last package on R's search path, and also the base namespace
/// that package code searches right after its imports. `None` when
/// `environment` has no `base` (the R system library is normally on
/// `.libPaths()`, so it does once the environment resolves).
fn base_layer(db: &dyn SourceDb, environment: Environment) -> Option<ImportLayer> {
    environment
        .package_by_name(db, "base")
        .map(ImportLayer::Package)
}

/// The default startup search path as `Package` layers, `stats` first through
/// `base` last in lookup order. Omit packages not found in `environment`.
fn default_search_path_layers(db: &dyn SourceDb, environment: Environment) -> Vec<ImportLayer> {
    crate::search::DEFAULT_SEARCH_PATH_PACKAGES
        .iter()
        .filter_map(|name| {
            environment
                .package_by_name(db, name)
                .map(ImportLayer::Package)
        })
        .collect()
}
