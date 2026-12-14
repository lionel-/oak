use std::cell::OnceCell;
use std::iter;
use std::slice;

use biome_rowan::TextSize;
use camino::Utf8Path;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::AttachRegion;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SemanticCall;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::semantic_index::Use;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::UseId;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::directory::files_in_directory;
use crate::imports::attached_export_may_bind;
use crate::imports::lazy_data_contains;
use crate::load_context::load_context;
use crate::load_context::load_kind;
use crate::load_context::search_path_kind;
use crate::load_context::EnvironmentChain;
use crate::load_context::LoadContext;
use crate::load_context::LoadKind;
use crate::load_context::SearchPathTail;
use crate::lookup_counts::count_work;
use crate::lookup_walk::Coverage;
use crate::package_resolve::Binding;
use crate::package_resolve::Missing;
use crate::recovery::record;
use crate::recovery::Recovery;
use crate::search::attach_closure;
use crate::search::AttachWalk;
use crate::Db;
use crate::Environment;
use crate::File;
use crate::Name;
use crate::Package;
use crate::SourceDb;

mod source_call_view;
mod sourcing_edges;
mod unknown_names;

pub use source_call_view::BindingAtSourceCall;
pub use source_call_view::SourceCallView;
use sourcing_edges::PinnedCalls;
use sourcing_edges::Unpinned;

/// A layer in a file's import chain.
///
/// Carries salsa entity ids (`File`, `Package`) end-to-end. No URL or
/// package-name strings cross out of `oak_db` for resolution.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ImportLayer {
    /// A file whose top level has fully run by the time this layer is read: a
    /// loader environment member, or a sourcing file seen from a lazy context.
    /// Names are resolved through `file.exports(db)`.
    File(File),
    /// A file that sources the one being resolved, seen as of its `source()`
    /// calls. Lookup uses the bindings at those calls because later assignments
    /// have not run yet. The file's end-of-file exports do not determine these
    /// bindings.
    SourcingFile(SourceCallView),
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

impl ImportLayer {
    /// The packages whose names this layer exposes: the package of an
    /// `import()` or search-path layer, and each source of an `importFrom()`
    /// layer, once per imported name. File layers expose none.
    pub fn packages(&self, db: &dyn SourceDb) -> Vec<LayerPackage> {
        match self {
            ImportLayer::File(_) | ImportLayer::SourcingFile(_) => Vec::new(),
            ImportLayer::Import(package) => vec![LayerPackage::Imported(*package)],
            ImportLayer::Package(package) => vec![LayerPackage::Attached(*package)],
            ImportLayer::From(importer) => importer
                .imported_from(db)
                .values()
                .map(|source| match importer.dependency(db, source) {
                    Some(package) => LayerPackage::Imported(package),
                    None => LayerPackage::Unresolved,
                })
                .collect(),
        }
    }
}

/// A package an [`ImportLayer`] exposes names from, from
/// [`ImportLayer::packages()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerPackage {
    /// Exports only: an `import()` package or an `importFrom()` source.
    Imported(Package),
    /// Exports and lazy data: a search-path package.
    Attached(Package),
    /// An `importFrom()` source that the importing package's environment
    /// doesn't resolve.
    Unresolved,
}

/// Unlike import listings, resolution needs a position for base even when
/// the environment cannot supply a package.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ResolutionLayer {
    Import(ImportLayer),
    Base(Option<Package>),
}

impl ResolutionLayer {
    fn base(db: &dyn SourceDb, environment: Environment) -> Self {
        Self::Base(environment.package_by_name(db, "base"))
    }

    fn into_import(self) -> Option<ImportLayer> {
        match self {
            Self::Import(layer) => Some(layer),
            Self::Base(package) => package.map(ImportLayer::Package),
        }
    }

    fn packages(&self, db: &dyn SourceDb) -> Vec<LayerPackage> {
        match self {
            Self::Import(layer) => layer.packages(db),
            Self::Base(Some(base)) => vec![LayerPackage::Attached(*base)],
            Self::Base(None) => Vec::new(),
        }
    }

    fn lookup(self, certain: bool) -> LookupLayer {
        match self.into_import() {
            Some(layer) => LookupLayer::import(layer, certain),
            None => LookupLayer::MissingBase { certain },
        }
    }
}

/// Sourcing files share one frame, searched before any loader parents.
/// Each package layer has its own independent environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupFrame {
    Shared,
    Parent(File),
    Independent,
}

/// A layer of a position-specific lookup, walked in order until a definite
/// binding stops it.
///
/// An `Import` that isn't `certain` might not be in front of the use, e.g. one
/// contributed by a `source()` call in a function body. It offers definitions
/// but can't stop lookup.
///
/// R places a package at its first attach, so when an earlier attach is
/// conditional or its walk was incomplete, a package can sit at more than one
/// position. Each such position is a `PossibleAttach`. `UnknownAttaches`
/// stands for packages that an unread attach or Depends list might have added.
#[derive(Clone)]
pub enum LookupLayer {
    Import {
        layer: ImportLayer,
        certain: bool,
        frame: LookupFrame,
    },
    /// The environment has no base package. Its stub declares known bindings.
    MissingBase {
        certain: bool,
    },
    PossibleAttach(Package),
    UnknownAttaches,
    /// A conditional attach here or in a sourcing file could supply this
    /// use, but has no position on the search path.
    UnplacedAttach,
}

impl LookupLayer {
    #[cfg(test)]
    pub(crate) fn into_visible(self) -> Option<(ImportLayer, bool)> {
        match self {
            Self::Import { layer, certain, .. } => Some((layer, certain)),
            Self::PossibleAttach(package) => Some((ImportLayer::Package(package), false)),
            Self::MissingBase { .. } | Self::UnknownAttaches | Self::UnplacedAttach => None,
        }
    }

    pub(crate) fn certain(layer: &ImportLayer) -> Self {
        Self::import(layer.clone(), true)
    }

    fn import(layer: ImportLayer, certain: bool) -> Self {
        let frame = match &layer {
            ImportLayer::File(_) | ImportLayer::SourcingFile(_) => LookupFrame::Shared,
            ImportLayer::Import(_) | ImportLayer::From(_) | ImportLayer::Package(_) => {
                LookupFrame::Independent
            },
        };
        Self::Import {
            layer,
            certain,
            frame,
        }
    }
}

/// Packages attached by a band of the search path, in lookup order, with
/// whether the walks behind them are complete ([`AttachWalk::is_complete()`]).
/// An incomplete band can lack packages R attaches.
/// Lookup uses the packages it has either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachBand {
    layers: Vec<ImportLayer>,
    complete: bool,
}

impl AttachBand {
    fn new(layers: Vec<ImportLayer>, complete: bool) -> Self {
        Self { layers, complete }
    }

    fn empty() -> Self {
        Self::new(Vec::new(), true)
    }

    fn from_walk(walk: AttachWalk) -> Self {
        let complete = walk.is_complete();
        Self::new(walk.into_layers(), complete)
    }

    pub(crate) fn layers(&self) -> &[ImportLayer] {
        &self.layers
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.complete
    }

    /// Append `lower`, a band R searches after this one.
    fn append(&mut self, mut lower: AttachBand) {
        self.layers.append(&mut lower.layers);
        self.complete &= lower.complete;
    }
}

/// The layers of a file's own load context.
///
/// Loader environments retain the current file's execution position without
/// reading its semantic index. Its definitions are supplied by the resolver;
/// import projections omit it to prevent recursive own-index demands.
///
/// The attaches come in two bands. `earlier` holds, in lookup order, the
/// attaches of the files that load before `current_file`, then the loader's.
/// `later` holds the attaches of the files that load after it, which only the
/// [`CollationView::Deferred`] view has. Under cycle recovery `earlier` holds
/// only the loader's attaches and `later` is empty.
///
/// The file's own lookups rewalk the later files' names with its own
/// top-level attaches in the seed (see [`Self::resolution_order()`]).
/// Every other reader sees the bands through [`Self::attaches()`].
///
/// Like [`InheritedLayers`], this omits the file's own attaches.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct FileLoadLayers {
    pub environments: EnvironmentChain,
    pub current_file: File,
    enclosing: Vec<ResolutionLayer>,
    earlier: AttachBand,
    later: LaterAttaches,
    tail: SearchPathTail,
    recovered_source_cycle: bool,
}

/// The attaches of the files that load after the current file in its own
/// environment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LaterAttaches {
    /// The files' attach names in runtime order, which the own context's
    /// lookup rewalks with its own seed. The later files are the current
    /// file's directory siblings (`R/` collation, Shiny's `R/`, testthat's
    /// `tests/testthat/`), so they form one run in the current file's
    /// environment.
    run: AttachRun,
    /// `run` walked after the earlier band.
    ///
    /// Its completeness also covers the own lookup's rewalk. The rewalk's
    /// seed adds the file's own top-level attaches, which resolve in the same
    /// environment, so it visits a subset of the names this walk visits and
    /// meets a subset of its gaps.
    band: AttachBand,
}

impl LaterAttaches {
    fn none(environment: Environment) -> Self {
        Self {
            run: AttachRun {
                environment,
                names: Vec::new(),
            },
            band: AttachBand::empty(),
        }
    }
}

/// The certain attach names of consecutive collation files that share an
/// environment, in runtime order. Each file's `library()` resolves through
/// its own `.libPaths()`, which a nested `tests/` library can give a
/// different copy of a package than the loader's environment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachRun {
    environment: Environment,
    names: Vec<String>,
}

impl FileLoadLayers {
    /// For a namespace context, its NAMESPACE imports then the base
    /// namespace, in lookup order. Empty otherwise. Definitions from the
    /// other load-environment files are not included (see
    /// [`Self::lookup_order()`]).
    pub(crate) fn enclosing(&self) -> &[ResolutionLayer] {
        &self.enclosing
    }

    /// The search-path suffix R searches last.
    pub(crate) fn tail(&self) -> SearchPathTail {
        self.tail
    }

    /// True only when the cycle handler recovers [`File::cross_file_layers()`].
    /// [`File::diagnostics()`] reports `SourceCycle` when true. Files that
    /// inherit recovered layers are downstream from the cycle and don't see
    /// this flag.
    pub(crate) fn recovered_source_cycle(&self) -> bool {
        self.recovered_source_cycle
    }

    /// The stored attach bands as one band in lookup order: the later files'
    /// chained walk, then the earlier files' and the loader's. Complete only
    /// when both bands are. This flat projection keeps the file-wide order
    /// that sourcing contexts inherit: the later files' walk isn't seeded
    /// with this file's own attaches, which [`build_inherited_layers()`]
    /// walks separately and places above it.
    ///
    /// Its packages and completeness also cover the own context's lookups,
    /// whose rewalk of the later files' names attaches a subset of the
    /// stored walk's packages (see [`LaterAttaches::band`]).
    pub(crate) fn attaches(&self) -> AttachBand {
        let mut band = self.later.band.clone();
        band.append(self.earlier.clone());
        band
    }

    /// Keep a parent frame's identity when its files are lifted through a
    /// `source()` edge. The first file in lookup order identifies the frame
    /// even if a duplicate layer is omitted when several paths merge.
    fn definition_layers(&self) -> impl Iterator<Item = InheritedLayer> + '_ {
        self.environments
            .lookup_frames()
            .enumerate()
            .flat_map(|(depth, files)| {
                let mut files = files.peekable();
                let frame = match (depth, files.peek()) {
                    (0, _) | (_, None) => LookupFrame::Shared,
                    (_, Some(&owner)) => LookupFrame::Parent(owner),
                };
                files
                    .filter(|&file| file != self.current_file)
                    .map(move |file| InheritedLayer {
                        layer: ResolutionLayer::Import(ImportLayer::File(file)),
                        frame,
                        certain: true,
                    })
            })
            .chain(self.enclosing.iter().cloned().map(|layer| InheritedLayer {
                layer,
                frame: LookupFrame::Independent,
                certain: true,
            }))
    }

    /// The file's own context as an import listing, without stub-only layers.
    pub(crate) fn lookup_order(&self, db: &dyn SourceDb, own: &OwnAttaches) -> Vec<ImportLayer> {
        self.resolution_order(db, own)
            .into_iter()
            .filter_map(ResolutionLayer::into_import)
            .collect()
    }

    /// The file's environment files, namespace layers, attaches and search
    /// path tail, with base at its lookup position even when missing.
    ///
    /// Attach lookup priority is highest for function-body attaches, then
    /// later files, own top-level attaches, earlier files and the loader,
    /// then the tail. [`Self::own_attach_layers()`] seeds the walks in runtime
    /// order so repeated attaches keep their original positions.
    pub(crate) fn resolution_order(
        &self,
        db: &dyn SourceDb,
        own: &OwnAttaches,
    ) -> Vec<ResolutionLayer> {
        let attaches = self.own_attach_layers(db, own);
        self.environments
            .lookup_files()
            .filter(|file| *file != self.current_file)
            .map(|file| ResolutionLayer::Import(ImportLayer::File(file)))
            .chain(lookup_order_with_tail(
                &self.enclosing,
                attaches.into_iter().map(ResolutionLayer::Import),
                self.earlier.layers(),
                self.tail.expand(db),
                |layer| layer,
            ))
            .collect()
    }

    /// The file's own context and its sourcing contexts `sites`, flattened
    /// into one lookup order ending in this context's tail. Walks `own` as
    /// [`InheritedLayers::lookup_orders()`] does. `direct` picks each site's
    /// own definition layers.
    fn flattened_lookup_order(
        &self,
        db: &dyn SourceDb,
        sites: &[InheritedLayers],
        own: &OwnAttaches,
        direct: DirectLayers,
    ) -> Vec<ImportLayer> {
        let mut enclosing: Vec<ResolutionLayer> =
            self.definition_layers().map(|entry| entry.layer).collect();
        let mut attaches = self.attaches().layers;
        for site in sites {
            enclosing.extend(site.enclosing(direct));
            attaches.extend(site.attaches.layers().iter().cloned());
        }

        // The flattened view expands only the sourced file's own tail in
        // its environment. Per-context lookups preserve the distinct tails
        // contributed by sourcing files.
        let own = own.band_after_tail(db).layers();
        lookup_order_with_tail(
            &enclosing,
            own.iter().cloned().map(ResolutionLayer::Import),
            &attaches,
            self.tail.expand(db),
            |layer| layer,
        )
        .filter_map(ResolutionLayer::into_import)
        .collect()
    }

    /// The file's own attaches, the later files' attaches and the
    /// function-body attaches walked in runtime order, returned in lookup
    /// order (reverse runtime order). Each walk is seeded with the tail, the
    /// earlier band and the packages of the walks before it, so repeating an
    /// attach leaves the package at its first position on the search path.
    ///
    /// 1. Walk `own`'s top-level names.
    /// 2. Walk the later files' names.
    /// 3. Walk `own`'s function-body names, assuming bodies are called after
    ///    the whole collation has loaded.
    ///
    /// The later-files walk runs here because its seed includes the file's
    /// own top-level attaches. Reading those from
    /// [`File::cross_file_layers()`] would cycle during construction of the
    /// file's semantic index.
    fn own_attach_layers(&self, db: &dyn SourceDb, own: &OwnAttaches) -> Vec<ImportLayer> {
        let mut already_attached = self.attached_before_own(db);

        let top_level = own.walk_top_level(db, &already_attached);
        already_attached.extend(top_level.package_names(db));

        let later = walk_runs(db, &mut already_attached, slice::from_ref(&self.later.run));

        let in_bodies = own.walk_in_bodies(db, &already_attached);

        let mut layers = in_bodies.into_layers();
        layers.extend(later.layers);
        layers.extend(top_level.into_layers());
        layers
    }

    /// The names attached before the current file runs: the tail's and the
    /// earlier band's. [`File::cross_file_layers()`] seeds its later-files
    /// walk with these, and [`Self::own_attach_layers()`] its rewalk, plus
    /// the file's own top-level attaches.
    pub(crate) fn attached_before_own<'db>(&self, db: &'db dyn SourceDb) -> Vec<&'db str> {
        let mut names = self.tail.attached_names().to_vec();
        names.extend(package_names(db, self.earlier.layers()));
        names
    }
}

/// Assemble layers in lookup order, with `own` below `enclosing` but above
/// `attaches` and `tail`. The context types choose the seeds and pass only
/// the remaining attaches that belong below `own`.
fn lookup_order_with_tail<'a, T: 'a>(
    enclosing: &'a [ResolutionLayer],
    own: impl IntoIterator<Item = T> + 'a,
    attaches: &'a [ImportLayer],
    tail: Vec<ResolutionLayer>,
    layer: impl Fn(ResolutionLayer) -> T + Copy + 'a,
) -> impl Iterator<Item = T> + 'a {
    // Namespace lookup has already searched base among the enclosing layers.
    enclosing
        .iter()
        .cloned()
        .map(layer)
        .chain(own)
        .chain(
            attaches
                .iter()
                .cloned()
                .map(ResolutionLayer::Import)
                .map(layer),
        )
        .chain(
            tail.into_iter()
                .filter(|item| !enclosing.contains(item))
                .map(layer),
        )
}

/// A file's own `library()` and `require()` names, in call order within
/// each of the eager and lazy groups. [`FileLoadLayers`] and
/// [`InheritedLayers`] receive names rather than pre-walked layers so each
/// context chooses its own seed.
pub(crate) struct OwnAttaches<'a> {
    file: File,
    /// Attaches in eager scopes.
    top_level: Vec<&'a str>,
    /// Attaches in lazy scopes (function bodies) that the view sees.
    in_bodies: Vec<&'a str>,
    /// [`Self::band_after_tail()`], shared by every sourcing context of one
    /// lookup.
    after_tail: OnceCell<AttachBand>,
}

impl<'a> OwnAttaches<'a> {
    fn new(file: File, top_level: Vec<&'a str>, in_bodies: Vec<&'a str>) -> Self {
        Self {
            file,
            top_level,
            in_bodies,
            after_tail: OnceCell::new(),
        }
    }

    /// Names from the index builder's attach state, in runtime order (latest
    /// last). Its [`CollationView::Eager`] context has no later-file attaches
    /// between top-level and body attaches, so one unsplit walk ranks packages
    /// as two consecutive walks would.
    pub(crate) fn from_builder(file: File, names: &'a [String]) -> Self {
        Self::new(file, names.iter().map(String::as_str).collect(), Vec::new())
    }

    /// Every name walked with one [`attach_closure()`] in the file's
    /// environment, with only the file's own search-path tail as the seed,
    /// even when a sourcing alternative has a different tail. Attaches from
    /// sourcing files do not seed this walk. The walk processes top-level
    /// names before function-body names.
    pub(crate) fn band_after_tail(&self, db: &dyn SourceDb) -> &AttachBand {
        self.after_tail.get_or_init(|| self.walk_after_tail(db))
    }

    fn walk_after_tail(&self, db: &dyn SourceDb) -> AttachBand {
        let already_attached = search_path_kind(db, self.file).attached_names();
        let names = self.top_level.iter().chain(&self.in_bodies).copied();
        AttachBand::from_walk(self.walk_names(db, already_attached, names))
    }

    fn walk_top_level(&self, db: &dyn SourceDb, already_attached: &[&str]) -> AttachWalk {
        self.walk_names(db, already_attached, self.top_level.iter().copied())
    }

    fn walk_in_bodies(&self, db: &dyn SourceDb, already_attached: &[&str]) -> AttachWalk {
        self.walk_names(db, already_attached, self.in_bodies.iter().copied())
    }

    fn walk_names(
        &self,
        db: &dyn SourceDb,
        already_attached: &[&str],
        names: impl IntoIterator<Item = &'a str>,
    ) -> AttachWalk {
        attach_closure(db, self.file.environment(db), already_attached, names)
    }
}

impl SearchPathTail {
    fn expand(self, db: &dyn SourceDb) -> Vec<ResolutionLayer> {
        count_work!(TailExpansion);
        let environment = self.environment();
        let names = self.attached_names();
        let mut layers = Vec::with_capacity(names.len());
        for &name in names {
            if name == "base" {
                layers.push(ResolutionLayer::base(db, environment));
            } else if let Some(package) = environment.package_by_name(db, name) {
                layers.push(ResolutionLayer::Import(ImportLayer::Package(package)));
            }
        }
        layers
    }
}

/// Which of a file's own `library()` attaches a caller sees.
#[derive(Clone, Copy)]
enum AttachView {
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
    /// Attaches in eager scopes that are visible at `offset`: a cursor in an
    /// eager scope, or one load-time `source()` call.
    ///
    /// Attaches in lazy bodies and after the offset are excluded. A file
    /// sourced from several calls sees the union of each call's attaches
    /// ([`PinnedCalls::attaches()`]), since the calls may have different
    /// attach views:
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
    /// `init.R` runs twice, once at each `source()` call. It sees `pkga` in
    /// both cases but only the second run sees `pkgb`.
    Eager(TextSize),
}

impl AttachView {
    fn sees(&self, index: &SemanticIndex, call: &SemanticCall, region: &AttachRegion) -> bool {
        match *self {
            AttachView::Anywhere => true,
            AttachView::Eof => index.attach_is_certain(call.scope(), region),
            AttachView::Lazy {
                offset,
                scope_id: scope,
            } => match index.enclosing_lazy_scope(call.scope()) {
                // The lazy view treats unconditional top-level attaches as
                // preceding every body. Conditional attaches stay in their arm.
                None => match region {
                    AttachRegion::Unknown => false,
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
            AttachView::Eager(offset) => {
                index.scope_is_eager(call.scope()) && region.contains(call, offset)
            },
        }
    }
}

/// Layers that a sourcing file makes visible to the sourced file. `file` is the
/// file holding the `source()` call.
///
/// The sourced file's own attaches are omitted because which of them apply
/// depends on the cursor's view, which a query keyed on `(file,
/// CollationView)` can't hold, and reading them would tie
/// [`File::inherited_layers()`] to the file's `no_eq` semantic index. Lookup
/// receives them as [`OwnAttaches`] names and chooses the seed for the walk.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct InheritedLayers {
    pub file: File,
    /// Definition layers in lookup order: `file`'s own at its calls (or its
    /// whole file), then its load context and the layers lifted from its
    /// callers. Writes in the shared frame precede loader parents, even
    /// when lifted. See [`build_inherited_layers()`] for layer certainty.
    ///
    /// After `shared_enclosing`, a layer appears again only if the later
    /// occurrence is certain and no earlier one is ([`LiftedLayers::push()`]).
    enclosing: Vec<InheritedLayer>,
    /// Inherited, loader and load-environment attaches in lookup order.
    /// Complete only when every walk behind it is: the walks over `file`'s
    /// own attaches for each `source()` call, `file`'s own load context
    /// ([`FileLoadLayers::attaches()`]) and the bands `file` inherits in
    /// turn. It also covers the attaches of `calls`.
    pub attaches: AttachBand,
    /// `file`'s own search-path tail, which R searches last. Kept unexpanded
    /// until lookup: materializing a sourced file's tail first would put its
    /// caller's attaches below `base`.
    pub tail: SearchPathTail,
    /// Search-path tails of the files that source `file`, transitively,
    /// deduplicated and excluding `tail`. Grandparent layers are merged into
    /// `enclosing` and `attaches`, but each tail expands in its own
    /// environment, so every tail is a separate lookup context (see
    /// [`InheritedLayers::tails()`]).
    pub outer_tails: Vec<SearchPathTail>,
    /// Eager call alternatives replace the direct parent's contribution. The
    /// remaining layers are shared with the flattened completion view.
    calls: Vec<SourceCallLayers>,
    /// The direct parent's definition layers that some call alternative reads,
    /// when `enclosing` lacks some of them: with a function-body call,
    /// `enclosing` holds the whole file, marked possible, while the eager
    /// calls' alternatives read the definitions at those calls. `None` when
    /// `enclosing[..shared_enclosing]` covers every alternative.
    listed_direct: Option<Vec<ImportLayer>>,
    shared_enclosing: usize,
    shared_attaches: usize,
}

/// A definition layer of [`InheritedLayers`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct InheritedLayer {
    layer: ResolutionLayer,
    frame: LookupFrame,
    /// Whether the layer is certainly in front of the use on every run the
    /// entry stands for. A possible layer offers candidates without ending
    /// the lookup path.
    certain: bool,
}

impl InheritedLayer {
    fn lookup_layer(&self) -> LookupLayer {
        let certain = self.certain;
        match self.layer.clone().into_import() {
            Some(layer) => LookupLayer::Import {
                layer,
                certain,
                frame: self.frame,
            },
            None => LookupLayer::MissingBase { certain },
        }
    }
}

/// Which of a sourcing file's own definition layers a flattened lookup order
/// includes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectLayers {
    /// The merged definition layers of [`InheritedLayers`].
    Merged,
    /// Every layer some call alternative reads, so that a listing of visible
    /// names covers what lookup through those alternatives can find.
    Listed,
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
        iter::once(self.tail).chain(self.outer_tails.iter().copied())
    }

    /// Inherited-shadow diagnostics and the unknown-name check consider
    /// every layer, even one that only some calls see.
    fn enclosing_layers(&self) -> impl Iterator<Item = &ResolutionLayer> + '_ {
        self.enclosing.iter().map(|inherited| &inherited.layer)
    }

    /// The definition layers `direct` asks for, in lookup order.
    fn enclosing(&self, direct: DirectLayers) -> impl Iterator<Item = ResolutionLayer> + '_ {
        let (direct, rest) = match (direct, &self.listed_direct) {
            (DirectLayers::Listed, Some(listed)) => {
                (listed.as_slice(), &self.enclosing[self.shared_enclosing..])
            },
            _ => (&[][..], self.enclosing.as_slice()),
        };
        direct
            .iter()
            .cloned()
            .map(ResolutionLayer::Import)
            .chain(rest.iter().map(|inherited| inherited.layer.clone()))
    }

    /// One lookup order per tail from [`Self::tails()`], including the sourced
    /// file's `own` attaches.
    ///
    /// The walk over `own` is seeded with only the sourced file's own tail.
    /// Sourcing paths share these names, but an attach from one path may not
    /// have run in another, so sourcing-file attaches do not seed the walk.
    fn lookup_orders(&self, db: &dyn SourceDb, own: &OwnAttaches) -> Vec<Vec<ResolutionLayer>> {
        let own = own.band_after_tail(db).layers();
        let enclosing: Vec<ResolutionLayer> = self.enclosing_layers().cloned().collect();
        self.tails()
            .map(|tail| {
                lookup_order_with_tail(
                    &enclosing,
                    own.iter().cloned().map(ResolutionLayer::Import),
                    self.attaches.layers(),
                    tail.expand(db),
                    |layer| layer,
                )
                .collect()
            })
            .collect()
    }

    /// Lookup alternatives per tail and `source()` call, with each layer
    /// paired with whether it is certain. Eager calls have separate lookup
    /// orders. A function-body call can run before the parent's definitions
    /// and attaches, so those layers contribute candidates without masking
    /// lower-priority layers. Definition layers lifted from the files that
    /// source the parent keep their own certainty.
    fn alternatives(
        &self,
        db: &dyn SourceDb,
        own: &[LookupLayer],
        mut gaps: Option<&mut AttachGaps>,
    ) -> Vec<Vec<LookupLayer>> {
        // The direct call replaces the first layers when there are several
        // calls. A gap in a lifted caller is common to all of them. Check it
        // only once, regardless of how many search-path tails they share.
        let start = if self.calls.is_empty() {
            0
        } else {
            self.shared_enclosing
        };
        let shared_gap = gaps.as_deref_mut().is_some_and(|gaps| {
            self.enclosing[start..]
                .iter()
                .any(|layer| match &layer.layer {
                    ResolutionLayer::Import(import) if layer.frame == LookupFrame::Shared => {
                        gaps.caller(import)
                    },
                    _ => false,
                })
        });
        // A possible namespace layer cannot replace a certain tail. Keep
        // repeated real packages in per-call paths, which report each visit.
        // The prefix replaced by each call contains only file layers, so
        // any missing base in `enclosing` belongs to every call.
        let tail_layers = |tail: SearchPathTail| {
            tail.expand(db)
                .into_iter()
                .filter(|layer| {
                    if !self.calls.is_empty() && !matches!(layer, ResolutionLayer::Base(None)) {
                        return true;
                    }
                    !self
                        .enclosing
                        .iter()
                        .any(|seen| seen.certain && &seen.layer == layer)
                })
                .map(|layer| layer.lookup(true))
        };
        if self.calls.is_empty() {
            return self
                .tails()
                .map(|tail| {
                    self.enclosing
                        .iter()
                        .map(InheritedLayer::lookup_layer)
                        .chain(own.iter().cloned())
                        .chain(shared_gap.then_some(LookupLayer::UnplacedAttach))
                        .chain(self.attaches.layers().iter().map(LookupLayer::certain))
                        .chain(tail_layers(tail))
                        .collect()
                })
                .collect();
        }

        // Calls share the same tails. Expand and filter each tail once so
        // `collect` can reserve the full length of each call's chain.
        let tails: Vec<Vec<_>> = self
            .tails()
            .map(|tail| tail_layers(tail).collect())
            .collect();
        let mut alternatives = Vec::with_capacity(self.calls.len() * tails.len());
        for call in &self.calls {
            let gap = shared_gap ||
                gaps.as_deref_mut()
                    .is_some_and(|gaps| call.enclosing.iter().any(|layer| gaps.caller(layer)));
            for tail in &tails {
                let direct =
                    |layer: &ImportLayer| LookupLayer::import(layer.clone(), !call.possible);
                let layers = call
                    .enclosing
                    .iter()
                    .map(direct)
                    .chain(
                        self.enclosing[self.shared_enclosing..]
                            .iter()
                            .map(InheritedLayer::lookup_layer),
                    )
                    .chain(own.iter().cloned())
                    .chain(gap.then_some(LookupLayer::UnplacedAttach))
                    .chain(call.attaches.iter().map(direct))
                    .chain(
                        self.attaches.layers()[self.shared_attaches..]
                            .iter()
                            .map(LookupLayer::certain),
                    )
                    .chain(tail.iter().cloned())
                    .collect();
                alternatives.push(layers);
            }
        }
        alternatives
    }
}

/// Attach uncertainty for one value walk. The same sourcing file and call
/// can occur on several paths, especially in a lattice of `source()` calls.
struct AttachGaps<'db> {
    db: &'db dyn Db,
    name: Name<'db>,
    kind: UseKind,
    view: CollationView,
    own: bool,
    callers: FxHashMap<(File, Option<SourceRank>), bool>,
}

impl AttachGaps<'_> {
    fn caller(&mut self, layer: &ImportLayer) -> bool {
        match layer {
            ImportLayer::SourcingFile(call) => call
                .ranks()
                .iter()
                .any(|&rank| self.check(call.file(), Some(rank))),
            // A deferred read sees the caller at end of file. For an eager
            // read the unpinned whole-file layer already includes every
            // attach, including conditional ones, as possible.
            ImportLayer::File(file) if self.view == CollationView::Deferred => {
                self.check(*file, None)
            },
            _ => false,
        }
    }

    fn check(&mut self, file: File, rank: Option<SourceRank>) -> bool {
        *self.callers.entry((file, rank)).or_insert_with(|| {
            file.sourcing_edges(self.db).has_dropped_attaches() &&
                file.unplaced_source_attach(self.db, rank, self.name, self.kind)
        })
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
struct ImportView {
    collation: CollationView,
    attaches: AttachView,
}

impl ImportView {
    /// Visibility after the file finishes: every collation sibling and its
    /// unconditional top-level attaches.
    const DEFERRED: Self = Self {
        collation: CollationView::Deferred,
        attaches: AttachView::Eof,
    };

    /// Eager scopes see preceding collation files and attaches that have run.
    /// Lazy scopes see the complete collation and attaches visible from their
    /// containing scope. The scope comes from [`File::cursor_scope()`].
    fn at(db: &dyn Db, file: File, offset: TextSize) -> Self {
        let index = file.semantic_index(db);
        Self::in_scope(index, file.cursor_scope(db, offset), offset)
    }

    /// The view at `offset` in `scope`, for a caller that already knows the
    /// scope, such as a use site.
    fn in_scope(index: &SemanticIndex, scope: ScopeId, offset: TextSize) -> Self {
        match index.scope_is_eager(scope) {
            true => Self {
                collation: CollationView::Eager,
                attaches: AttachView::Eager(offset),
            },
            false => Self {
                collation: CollationView::Deferred,
                attaches: AttachView::Lazy {
                    offset,
                    scope_id: scope,
                },
            },
        }
    }
}

/// Within one scope only attach visibility can make two search paths
/// differ. Compare both ordered attaches and dropped conditional sites.
pub(crate) fn same_attach_view(
    index: &SemanticIndex,
    scope: ScopeId,
    left: &Use,
    right: &Use,
) -> bool {
    if index.semantic_calls().is_empty() {
        return true;
    }
    let left_view = ImportView::in_scope(index, scope, left.range().start());
    let right_view = ImportView::in_scope(index, scope, right.range().start());
    if left_view.collation == CollationView::Eager &&
        !index.same_eager_attach_candidates(left, right)
    {
        return false;
    }
    attach_calls(index).all(|(call, _, region)| {
        let visibility = |view: AttachView| {
            (
                view.sees(index, call, region),
                view.sees(index, call, &AttachRegion::Unconditional),
            )
        };
        visibility(left_view.attaches) == visibility(right_view.attaches)
    })
}

/// A file's own context and each of its sourcing contexts in lookup order,
/// as seen from one position. Comparing a call's resolution across them finds
/// calls whose effect depends on how the file runs.
pub(crate) struct ContextLookups {
    pub own: Vec<ResolutionLayer>,
    /// One entry per sourcing file and search-path tail it runs under.
    pub sourcing: Vec<(File, Vec<ResolutionLayer>)>,
}

/// [`ContextLookups`] for positions in one file, memoized by what decides
/// them: the collation view and the own attaches the position sees. Calls in
/// one scope share both, and each computation runs one attach walk per
/// context.
pub(crate) struct ContextLookupsAt<'db> {
    file: File,
    entries: FxHashMap<(CollationView, Vec<&'db str>, Vec<&'db str>), ContextLookups>,
}

impl<'db> ContextLookupsAt<'db> {
    pub(crate) fn new(file: File) -> Self {
        Self {
            file,
            entries: FxHashMap::default(),
        }
    }

    /// A call at `offset` sees what [`File::imports_at()`] sees, but with the
    /// own and sourcing contexts kept apart.
    pub(crate) fn at(&mut self, db: &'db dyn Db, offset: TextSize) -> &ContextLookups {
        let file = self.file;
        let view = ImportView::at(db, file, offset);
        let own = file.own_attaches(db, view.attaches);
        let key = (view.collation, own.top_level.clone(), own.in_bodies.clone());
        self.entries
            .entry(key)
            .or_insert_with(|| file.context_lookups(db, view.collation, &own))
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
    /// In the file's own context, the last new attachment wins: a `library()`
    /// call further down the file comes earlier in the returned `Vec` when it
    /// attaches a package not attached before it, and repeating an attached
    /// package is a no-op that keeps its first position, as R's `library()`
    /// does. Collation files later in the package come earlier too, and their
    /// attaches rank above the file's own top-level attaches, which is R's run
    /// order for code in function bodies. The first hit in a forward search
    /// then matches R's runtime semantics.
    ///
    /// That run order holds when no file sources this one. Otherwise the own
    /// and sourcing contexts are flattened into one list: the file's own
    /// attaches are walked after its search-path tail alone and placed above
    /// the stored attach bands ([`FileLoadLayers::attaches()`]) and the
    /// sourcing contexts' attaches, and the later collation files aren't
    /// rewalked.
    ///
    /// Offset-independent and stable across cursor moves. See
    /// [`File::imports_at`] for the position-specific variant.
    #[salsa::tracked(returns(ref))]
    pub fn imports(self, db: &dyn Db) -> Vec<ImportLayer> {
        self.imports_in(db, ImportView::DEFERRED, DirectLayers::Merged)
    }

    /// Import layers visible at an `offset` in a file:
    ///
    /// - **Cursor in lazy context**: every collation sibling and unconditional
    ///   top-level attach is visible. Attaches from the current or enclosing lazy
    ///   body must precede the cursor, and conditional attaches remain limited to
    ///   the arm that attaches them.
    ///
    /// - **Top-level cursor (script)**: `library()` calls before `offset`,
    ///   most recently attached first. A script that a loader runs, such as a
    ///   Shiny app's `R/` file or a notebook cell, also sees the files that
    ///   loader ran before it, most recently run first. A plain script in a
    ///   directory named `R/` has no loader and sees no siblings.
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
    /// The body reads already-cached subqueries (`cross_file_layers()`,
    /// `semantic_index()`, `parse()`), filters the file's attaches for the
    /// cursor, and walks them. In a lazy context of a file no other file
    /// sources, the own context also re-walks the later collation files'
    /// attach names, seeded with the attaches the cursor sees, so the cost is
    /// a few [`attach_closure()`] walks per call rather than a filter over
    /// cached layers. A sourced file gets the flattened view described in
    /// [`File::imports()`], with one walk of its own attaches.
    pub fn imports_at(self, db: &dyn Db, offset: TextSize) -> Vec<ImportLayer> {
        self.imports_in(db, ImportView::at(db, self, offset), DirectLayers::Merged)
    }

    /// Return the layers [`File::visible_names_at()`] lists and the insertion
    /// index for this file's top-level definitions. Loader environment files
    /// loaded after this file outrank its definitions in lookup order. Earlier
    /// files and the remaining layers rank below them.
    ///
    /// The layers are [`File::imports_at()`]'s, except that a sourcing file
    /// with both a function-body call and eager calls to this file
    /// contributes its definitions at the eager calls ahead of its whole file.
    /// Lookup walks each call separately and can find either.
    pub(crate) fn imports_and_own_position_at(
        self,
        db: &dyn Db,
        offset: TextSize,
    ) -> (Vec<ImportLayer>, usize) {
        let view = ImportView::at(db, self, offset);
        // `imports_in()` starts with the environment files minus this one, in
        // lookup order, whether or not other files source this one.
        let own_position = self
            .cross_file_layers(db, view.collation)
            .environments
            .lookup_files()
            .take_while(|file| *file != self)
            .count();
        (
            self.imports_in(db, view, DirectLayers::Listed),
            own_position,
        )
    }

    /// The own context when no file sources this one, otherwise the own and
    /// sourcing contexts flattened into one lookup order.
    fn imports_in(self, db: &dyn Db, view: ImportView, direct: DirectLayers) -> Vec<ImportLayer> {
        let own = self.own_attaches(db, view.attaches);
        let context = self.cross_file_layers(db, view.collation);
        let sites = self.inherited_layers(db, view.collation);
        if sites.is_empty() {
            return context.lookup_order(db, &own);
        }
        context.flattened_lookup_order(db, sites, &own, direct)
    }

    #[cfg(test)]
    pub(crate) fn loader_fallback_at(self, db: &dyn Db, offset: TextSize) -> Vec<ImportLayer> {
        self.lookup_alternatives_at(db, offset, true, false)
            .into_iter()
            .flat_map(|(_, layers)| layers)
            .filter_map(LookupLayer::into_visible)
            .map(|(layer, _)| layer)
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn sourcing_alternatives_at(
        self,
        db: &dyn Db,
        offset: TextSize,
    ) -> Vec<(File, Vec<(ImportLayer, bool)>)> {
        self.lookup_alternatives_at(db, offset, false, true)
            .into_iter()
            .map(|(site, layers)| {
                (
                    site.unwrap(),
                    layers
                        .into_iter()
                        .filter_map(LookupLayer::into_visible)
                        .collect(),
                )
            })
            .collect()
    }

    /// [`File::lookup_alternatives_in_scope()`] for a cursor at `offset`,
    /// whose scope comes from [`File::cursor_scope()`].
    #[cfg(test)]
    pub(crate) fn lookup_alternatives_at(
        self,
        db: &dyn Db,
        offset: TextSize,
        loader: bool,
        sourcing: bool,
    ) -> Vec<(Option<File>, Vec<LookupLayer>)> {
        let view = ImportView::at(db, self, offset);
        self.lookup_alternatives_in(db, offset, view, loader, sourcing, None)
    }

    /// The file's own fallback context when `loader` is set, followed by
    /// sourcing alternatives when `sourcing` is set. A sourcing file can supply
    /// multiple chains for distinct calls and search-path tails. `scope`
    /// selects eager or lazy visibility, and the use's offset limits
    /// position-dependent attaches.
    pub(crate) fn lookup_alternatives_in_scope(
        self,
        db: &dyn Db,
        scope: ScopeId,
        use_id: UseId,
        loader: bool,
        sourcing: bool,
        unplaced: Option<(Name<'_>, &OnceCell<bool>)>,
    ) -> Vec<(Option<File>, Vec<LookupLayer>)> {
        let index = self.semantic_index(db);
        let site = &index.uses(scope)[use_id];
        let offset = site.range().start();
        let view = ImportView::in_scope(index, scope, offset);
        let gaps = unplaced.map(|(name, own)| {
            let kind = site.kind();
            let own = view.collation == CollationView::Deferred &&
                *own.get_or_init(|| self.unplaced_attach(db, index, view.attaches, name, kind));
            AttachGaps {
                db,
                name,
                kind,
                view: view.collation,
                own,
                callers: FxHashMap::default(),
            }
        });
        self.lookup_alternatives_in(db, offset, view, loader, sourcing, gaps)
    }

    /// Project the caller's index to the gap for this name, so moving a
    /// call without changing what it sees doesn't invalidate its readers.
    /// Only a finished type lookup calls this. Index construction cannot
    /// return to it through `semantic_index()` or `cross_file_layers()`.
    #[salsa::tracked(returns(copy))]
    fn unplaced_source_attach(
        self,
        db: &dyn Db,
        rank: Option<SourceRank>,
        name: Name<'_>,
        kind: UseKind,
    ) -> bool {
        let index = self.semantic_index(db);
        let view = match rank {
            Some(rank) => {
                let Some(site) = self
                    .source_sites(db)
                    .iter()
                    .find(|site| index.source_rank(site.offset()) == Some(rank))
                else {
                    return false;
                };
                AttachView::Eager(site.offset())
            },
            None => AttachView::Eof,
        };
        self.unplaced_attach(db, index, view, name, kind)
    }

    /// Deferred uses and sourcing edges have no ordered alternatives for
    /// a dropped attach. Check whether it could reach the use if its branch
    /// ran. Repeating an attached package (even through Depends) can't mask it.
    fn unplaced_attach(
        self,
        db: &dyn Db,
        index: &SemanticIndex,
        view: AttachView,
        name: Name<'_>,
        kind: UseKind,
    ) -> bool {
        let visible = OnceCell::new();
        attach_calls(index).any(|(call, package, region)| {
            if view.sees(index, call, region) ||
                !view.sees(index, call, &AttachRegion::Unconditional)
            {
                return false;
            }
            let seed = visible.get_or_init(|| {
                let collation = match view {
                    AttachView::Eager(_) => CollationView::Eager,
                    _ => CollationView::Deferred,
                };
                let context = self.cross_file_layers(db, collation);
                let mut seed = context.attached_before_own(db);
                let layers = context.own_attach_layers(db, &self.own_attaches(db, view));
                seed.extend(package_names(db, &layers));
                seed
            });
            let walk = attach_closure(db, self.environment(db), seed, [package.as_str()]);
            !walk.is_complete() ||
                walk.packages.into_iter().any(|package| {
                    let binding = match lazy_data_contains(db, package, name) {
                        Some(true) => Binding::LazyData,
                        _ if attached_export_may_bind(db, package, name) => {
                            Binding::Incomplete(Missing::ExportDirectives)
                        },
                        None => Binding::Incomplete(Missing::LazyDataIndex),
                        Some(false) => Binding::Unresolved,
                    };
                    Coverage::of(false, binding, kind).is_some()
                })
        })
    }

    /// Keep a local eager attach in the same band as the ordinary local
    /// attaches. In particular it cannot mask an enclosing namespace import.
    fn lookup_alternatives_in(
        self,
        db: &dyn Db,
        offset: TextSize,
        view: ImportView,
        loader: bool,
        sourcing: bool,
        mut gaps: Option<AttachGaps>,
    ) -> Vec<(Option<File>, Vec<LookupLayer>)> {
        count_work!(AlternativeBuild);
        let gap = gaps.as_ref().is_some_and(|gaps| gaps.own);
        let own = OnceCell::new();
        let own = || own.get_or_init(|| self.own_attaches(db, view.attaches));
        let events = self.eager_lookup_events(db, offset, &view);
        let mut alternatives = Vec::new();
        if loader {
            let context = self.cross_file_layers(db, view.collation);
            let local = if let Some(events) = &events {
                self.walk_eager_events(db, context.attached_before_own(db), events)
            } else {
                context
                    .own_attach_layers(db, own())
                    .into_iter()
                    .map(|layer| LookupLayer::import(layer, true))
                    .collect()
            };
            let layers = lookup_order_with_tail(
                &context.enclosing,
                gap.then_some(LookupLayer::UnplacedAttach)
                    .into_iter()
                    .chain(local),
                context.earlier.layers(),
                context.tail.expand(db),
                |layer| layer.lookup(true),
            )
            .collect();
            alternatives.push((None, layers));
        }
        if sourcing {
            let sites = self.inherited_layers(db, view.collation);
            if !sites.is_empty() {
                let mut local = match events {
                    Some(events) => self.walk_eager_events(
                        db,
                        search_path_kind(db, self).attached_names().to_vec(),
                        &events,
                    ),
                    None => own()
                        .band_after_tail(db)
                        .layers()
                        .iter()
                        .map(LookupLayer::certain)
                        .collect(),
                };
                if gap {
                    local.insert(0, LookupLayer::UnplacedAttach);
                }
                // A local gap already contributes Unknown to every chain.
                let mut callers = gaps.as_mut().filter(|gaps| !gaps.own);
                for site in sites {
                    alternatives.extend(
                        site.alternatives(db, &local, callers.as_deref_mut())
                            .into_iter()
                            .map(|layers| (Some(site.file), layers)),
                    );
                }
            }
        }
        count_work!(AlternativeChain, alternatives.len());
        alternatives
    }

    /// Merge the supplemental sites into semantic-call order (forwarded
    /// packages can share a source call's range). No path enumeration.
    fn eager_lookup_events<'db>(
        self,
        db: &'db dyn Db,
        offset: TextSize,
        view: &ImportView,
    ) -> Option<Vec<(&'db str, bool)>> {
        if view.collation != CollationView::Eager {
            return None;
        }
        let index = self.semantic_index(db);
        let candidates: FxHashSet<_> = index.eager_attach_candidates_at(offset).collect();
        if candidates.is_empty() {
            return None;
        }
        let mut events = Vec::new();
        for (call, package, region) in attach_calls(index) {
            let candidate = candidates.contains(&(package.as_str(), call.range()));
            if candidate || view.attaches.sees(index, call, region) {
                events.push((package.as_str(), !candidate));
            }
        }
        events.reverse();
        Some(events)
    }

    /// Walk each event after the *certain* first attaches. An optional first
    /// attach doesn't suppress a later occurrence: the package may occupy
    /// either position. Neither position can then stop lookup by itself.
    fn walk_eager_events<'db>(
        self,
        db: &'db dyn SourceDb,
        mut attached: Vec<&'db str>,
        events: &[(&str, bool)],
    ) -> Vec<LookupLayer> {
        let mut possible = FxHashSet::default();
        let mut unknown_earlier = false;
        let mut layers = Vec::new();
        for &(name, certain) in events {
            let walk = attach_closure(db, self.environment(db), &attached, [name]);
            let gap = !walk.is_complete();
            if gap {
                layers.push(LookupLayer::UnknownAttaches);
            }
            if certain {
                attached.extend(walk.package_names(db));
            }
            for package in walk.packages.into_iter().rev() {
                let layer = if certain && !gap && !unknown_earlier && !possible.contains(&package) {
                    LookupLayer::import(ImportLayer::Package(package), true)
                } else {
                    possible.insert(package);
                    LookupLayer::PossibleAttach(package)
                };
                layers.push(layer);
            }
            unknown_earlier |= gap;
        }
        layers.reverse();
        layers
    }

    /// The layers `self` inherits from each file that sources it, one entry per
    /// file in `self.sourced_by(db)`, each recursively including what that file
    /// itself inherits. That recursion is what makes inheritance transitive
    /// across a `main.R -> setup.R -> helpers.R` chain.
    ///
    /// Empty for a file that can't be sourced ([`File::can_be_sourced()`]).
    ///
    /// Defensive fallback. A `sourced_by()` edge is created only after the
    /// resolver reads `exports(target)`, so a `source()` cycle re-enters
    /// `exports()` or `semantic_index()` before `inherited_layers()`. The
    /// `NoopImportsResolver` rebuild removes the source sites that could
    /// otherwise re-enter this query.
    #[salsa::tracked(returns(ref), cycle_result =
    inherited_layers_cycle_result)]
    pub(crate) fn inherited_layers(self, db: &dyn Db, view: CollationView) -> Vec<InheritedLayers> {
        if !self.can_be_sourced(db) {
            return Vec::new();
        }

        self.sourced_by(db)
            .iter()
            .map(|&sourcing_file| build_inherited_layers(db, self, sourcing_file, view))
            .collect()
    }

    /// The files that give this file a sourcing context, one per entry
    /// [`File::inherited_layers()`] would have in either view, read without
    /// building any entry's calls, views or tails.
    pub(crate) fn sourcing_context_files(self, db: &dyn Db) -> &[File] {
        if !self.can_be_sourced(db) {
            return &[];
        }
        self.sourced_by(db)
    }

    /// The files that source this file at their top level
    /// ([`File::sourced_by_at_top_level()`]), when a `source()` call can give
    /// this file a sourcing context. A file that can't be sourced, such as a
    /// package file, reads neither reverse map.
    pub(crate) fn top_level_sourcing_context_files(self, db: &dyn Db) -> &[File] {
        if !self.can_be_sourced(db) {
            return &[];
        }
        self.sourced_by_at_top_level(db)
    }

    /// Whether a `source()` call can give this file a sourcing context, in
    /// either view. A loader that fixes the load order excludes one. A
    /// virtual file, such as a notebook cell, is never a `source()` target,
    /// since targets are file paths, so its sourcing files aren't read: a
    /// cold [`File::sourced_by()`] reads the `source()` targets of every
    /// workspace file.
    fn can_be_sourced(self, db: &dyn Db) -> bool {
        self.path(db).is_file() && !load_kind(db, self).fixes_load_order()
    }

    /// The file's own context and each sourcing context, both as seen by a
    /// call in the view `collation` that sees the `own` attaches.
    fn context_lookups(
        self,
        db: &dyn Db,
        collation: CollationView,
        own: &OwnAttaches,
    ) -> ContextLookups {
        let own_lookup = self
            .cross_file_layers(db, collation)
            .resolution_order(db, own);
        let sourcing = self
            .inherited_layers(db, collation)
            .iter()
            .flat_map(|site| {
                site.lookup_orders(db, own)
                    .into_iter()
                    .map(|layers| (site.file, layers))
            })
            .collect();
        ContextLookups {
            own: own_lookup,
            sourcing,
        }
    }

    /// The `library()` and `require()` calls visible to `view`, in call
    /// order, split by whether the call sits in a lazy scope. Reads the
    /// file's own semantic index.
    fn own_attaches<'db>(self, db: &'db dyn Db, view: AttachView) -> OwnAttaches<'db> {
        let index = self.semantic_index(db);
        let mut top_level = Vec::new();
        let mut in_bodies = Vec::new();
        for (call, package, region) in attach_calls(index) {
            if !view.sees(index, call, region) {
                continue;
            }
            match index.scope_is_eager(call.scope()) {
                true => top_level.push(package.as_str()),
                false => in_bodies.push(package.as_str()),
            }
        }
        // `attach_calls()` yields the latest call first.
        top_level.reverse();
        in_bodies.reverse();
        OwnAttaches::new(self, top_level, in_bodies)
    }

    /// The cross-file layers this file sees at load time, excluding its own
    /// attaches (see [`FileLoadLayers`]). Never reads the file's own semantic
    /// index directly. Only the [`CollationView::Eager`] view is safe to call
    /// while that index is being built, and index-time callers use only that
    /// view. The `Deferred` view reads the later files' indexes, whose own
    /// `Eager` view reads this file's attaches again.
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
        let (earlier_files, later_files) = files_around(&context.environments, self);
        let earlier_runs = attach_runs(db, &earlier_files);
        let later_run = attach_run(db, self.environment(db), &later_files);

        // Both walks skip tail and loader packages. `file_layers.earlier`
        // holds only the loader's attaches until the earlier files' band is
        // added to it.
        let mut already_attached = file_layers.attached_before_own(db);
        let mut earlier = walk_runs(db, &mut already_attached, &earlier_runs);
        earlier.append(file_layers.earlier);
        file_layers.earlier = earlier;

        // The later-files walk also skips packages attached by earlier files.
        let mut already_attached = file_layers.attached_before_own(db);
        let band = walk_runs(db, &mut already_attached, slice::from_ref(&later_run));
        file_layers.later = LaterAttaches {
            run: later_run,
            band,
        };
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
    file_layers.recovered_source_cycle = true;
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

/// What `source_site` contributes to `file`, which it sources: its own bands
/// plus what it inherits in turn.
///
/// Collation predecessors rank below inherited attaches because they run
/// outside the sourcing chain.
fn build_inherited_layers(
    db: &dyn Db,
    file: File,
    source_site: File,
    view: CollationView,
) -> InheritedLayers {
    let edge = source_site.sourcing_edge_to(db, file, view);
    let lazy = edge.has_lazy_call();
    let all_pinned = edge.all_pinned();
    let pinned_enclosing = |calls: &PinnedCalls| {
        let mut enclosing: Vec<ImportLayer> = calls
            .loaded_before()
            .into_iter()
            .map(ImportLayer::File)
            .collect();
        enclosing.push(ImportLayer::SourcingFile(calls.call_view()));
        enclosing
    };
    let lower = |enclosing: Vec<ImportLayer>, own: OwnAttaches, possible: bool| {
        let band = own.walk_after_tail(db);
        let complete = band.is_complete();
        let layers = SourceCallLayers {
            enclosing,
            attaches: band.layers,
            possible,
        };
        (layers, complete)
    };
    let pinned = |calls: &PinnedCalls| lower(pinned_enclosing(calls), calls.attaches(), false);
    let unpinned = |contribution: Unpinned| {
        let enclosing = vec![ImportLayer::File(source_site)];
        lower(
            enclosing,
            contribution.attaches(),
            contribution.is_possible(),
        )
    };
    let (merged, mut complete) = match &all_pinned {
        Some(calls) if !lazy => pinned(calls),
        _ => unpinned(edge.unpinned()),
    };
    // A lone pinned call has the same layers and certainty as the flat view.
    // Lookup reads each call alternative's layers, so its walk counts too.
    let each_pinned: Vec<PinnedCalls> = edge.each_pinned().collect();
    let mut calls = Vec::new();
    if each_pinned.len() > 1 || lazy {
        for call in &each_pinned {
            let (call, call_complete) = pinned(call);
            complete &= call_complete;
            calls.push(call);
        }
    }
    if view == CollationView::Eager && (lazy || all_pinned.is_none()) {
        calls.push(merged.clone());
    }
    // With a function-body call, `merged` holds only the whole file, while
    // lookup also walks each eager call's layers.
    let listed_direct = all_pinned.as_ref().filter(|_| lazy).map(|all_pinned| {
        let mut listed = pinned_enclosing(all_pinned);
        for layer in &merged.enclosing {
            if !listed.contains(layer) {
                listed.push(layer.clone());
            }
        }
        listed
    });
    // The merged layers are possible only for a whole file the eager view
    // can't pin down. `calls` then holds them too, so lookup at this level
    // reads them there, but a file this one sources lifts them from here.
    let mut enclosing: Vec<InheritedLayer> = merged
        .enclosing
        .into_iter()
        .map(|layer| InheritedLayer {
            layer: ResolutionLayer::Import(layer),
            frame: LookupFrame::Shared,
            certain: !merged.possible,
        })
        .collect();
    let mut attaches = AttachBand::new(merged.attaches, complete);
    let shared_enclosing = enclosing.len();
    let shared_attaches = attaches.layers.len();
    let own_cross = source_site.cross_file_layers(db, view);
    let grandparents = source_site.inherited_layers(db, view);
    let mut lifted_layers = LiftedLayers::default();
    for layer in own_cross.definition_layers() {
        lifted_layers.push(&mut enclosing, layer);
    }

    // With several sourcing contexts above `source_site`, each context's
    // definitions bind only on its own runs, so none of them can end the
    // path: two grandparents that both define a name would otherwise hide
    // the second. With one context, its layers keep the certainty it stored,
    // so a layer that was possible stays possible however often it is lifted.
    // Attaches stay certain: marking them possible would let help and
    // `supplying_package()` pass over a package one context attaches and
    // name a deeper one, which is wrong on that context's runs.
    let merged_contexts = grandparents.len() > 1;
    for inherited in grandparents.iter().flat_map(|site| &site.enclosing) {
        let lifted = InheritedLayer {
            layer: inherited.layer.clone(),
            frame: inherited.frame,
            certain: inherited.certain && !merged_contexts,
        };
        lifted_layers.push(&mut enclosing, lifted);
    }

    // A loader parent can settle lookup only after every reaching write
    // in the shared frame. Keep the order within each group, and leave the
    // direct prefix replaced by call alternatives untouched.
    if let Some(first_parent) = enclosing
        .iter()
        .position(|layer| matches!(layer.frame, LookupFrame::Parent(_)))
    {
        enclosing[first_parent..].sort_by_key(|layer| layer.frame != LookupFrame::Shared);
    }

    for site in grandparents {
        attaches.append(site.attaches.clone());
    }
    attaches.append(own_cross.attaches());

    let tail = own_cross.tail;
    let mut outer_tails: Vec<SearchPathTail> = Vec::new();
    for outer in grandparents.iter().flat_map(InheritedLayers::tails) {
        if outer != tail && !outer_tails.contains(&outer) {
            outer_tails.push(outer);
        }
    }

    InheritedLayers {
        file: source_site,
        enclosing,
        attaches,
        tail,
        outer_tails,
        calls,
        listed_direct,
        shared_enclosing,
        shared_attaches,
    }
}

/// The layers lifted into a sourced file's enclosing layers so far, each with
/// whether some occurrence of it is certain.
///
/// The direct parent's own contribution, which the call alternatives replace,
/// is never pushed here, so a lifted layer is compared with the lifted part
/// only. Equality is `ResolutionLayer`'s: a sourcing file at two different calls
/// is two layers.
#[derive(Default)]
struct LiftedLayers {
    certain: FxHashMap<ResolutionLayer, bool>,
}

impl LiftedLayers {
    /// Appends `lifted` to `enclosing` unless an equal layer was already
    /// lifted. A copy offers the same candidates as the earlier occurrence
    /// and can't end the path where that occurrence didn't, so in a lattice
    /// of sourcing files a shared ancestor's layers are walked once rather
    /// than once per path to it. The exception is a certain copy after
    /// possible ones only: it ends the path where they don't.
    fn push(&mut self, enclosing: &mut Vec<InheritedLayer>, lifted: InheritedLayer) {
        match self.certain.get_mut(&lifted.layer) {
            None => {
                self.certain.insert(lifted.layer.clone(), lifted.certain);
            },
            Some(certain) if lifted.certain && !*certain => *certain = true,
            Some(_) => return,
        }
        enclosing.push(lifted);
    }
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
        let base = ResolutionLayer::base(db, environment);
        if base != ResolutionLayer::Base(Some(*package)) {
            enclosing.push(base);
        }
    }

    FileLoadLayers {
        environments: environments.clone(),
        current_file: file,
        enclosing,
        earlier: AttachBand::from_walk(loader_attach_walk(db, file, context)),
        later: LaterAttaches::none(file.environment(db)),
        tail: search_path.tail(environment),
        recovered_source_cycle: false,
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
    let mut own_depends_unknown = None;
    if let LoadKind::Namespace(package) = context.kind {
        match package.depends(db) {
            Some(depends) => names.extend(depends.iter().map(String::as_str)),
            None => own_depends_unknown = Some(package),
        }
    }
    let environment = context.kind.environment(db, file);
    let mut walk = attach_closure(db, environment, attached, names);
    walk.depends_unknown.extend(own_depends_unknown);
    walk
}

/// Split the other files in `environments` into earlier and later files,
/// each in runtime order. Parent environments run before the file's own
/// environment. Only files after `file` in its own environment count as later.
fn files_around(environments: &EnvironmentChain, file: File) -> (Vec<File>, Vec<File>) {
    let mut earlier = Vec::new();
    let mut later = Vec::new();
    for environment in environments.0.iter().rev() {
        match environment.files.iter().position(|member| *member == file) {
            Some(position) => {
                earlier.extend_from_slice(&environment.files[..position]);
                later.extend_from_slice(&environment.files[position + 1..]);
            },
            None => earlier.extend_from_slice(&environment.files),
        }
    }
    (earlier, later)
}

/// The unconditional eager attach names of `files` (see
/// [`File::attached_packages()`]), in runtime order and grouped into
/// [`AttachRun`]s. Reads the indexes of `files`, never the caller's own.
fn attach_runs(db: &dyn Db, files: &[File]) -> Vec<AttachRun> {
    let mut runs: Vec<AttachRun> = Vec::new();
    // Reading the earliest file first also keeps stack depth low: each
    // predecessor's index demands its own predecessors' indices, which are
    // then already built.
    for file in files {
        let attached = file.attached_packages(db);
        if attached.is_empty() {
            continue;
        }
        let names = attached.iter().map(|name| name.text(db).to_string());
        let environment = file.environment(db);
        match runs.last_mut() {
            Some(run) if run.environment == environment => run.names.extend(names),
            _ => runs.push(AttachRun {
                environment,
                names: names.collect(),
            }),
        }
    }
    runs
}

/// The unconditional eager attach names of `files` (see
/// [`File::attached_packages()`]), in runtime order, as one run resolved in
/// `environment`. Reads the indexes of `files`, never the caller's own.
fn attach_run(db: &dyn Db, environment: Environment, files: &[File]) -> AttachRun {
    let names = files
        .iter()
        .flat_map(|file| file.attached_packages(db).iter())
        .map(|name| name.text(db).to_string())
        .collect();
    AttachRun { environment, names }
}

/// Walk `runs` in runtime order, resolving each run's names in its
/// environment and skipping `already_attached` names, to which each run's
/// packages are added for the next. The runs share a session, so a package
/// attached by an earlier run is skipped by name even where a later run's
/// environment holds a different copy: R attaches one `p`.
///
/// Returns the runs' packages as one band in lookup order (latest run
/// first), complete when every run's walk is.
fn walk_runs<'db>(
    db: &'db dyn SourceDb,
    already_attached: &mut Vec<&'db str>,
    runs: &[AttachRun],
) -> AttachBand {
    let mut band = AttachBand::empty();
    for run in runs {
        let names = run.names.iter().map(String::as_str);
        let walk = attach_closure(db, run.environment, already_attached, names);
        already_attached.extend(walk.package_names(db));

        let mut run_band = AttachBand::from_walk(walk);
        run_band.append(band);
        band = run_band;
    }
    band
}

fn package_names<'db, 'a>(
    db: &'db dyn SourceDb,
    layers: &'a [ImportLayer],
) -> impl Iterator<Item = &'db str> + use<'db, 'a> {
    layers.iter().filter_map(move |layer| match layer {
        ImportLayer::Package(package) => Some(package.name(db).as_str()),
        _ => None,
    })
}

/// Push the `From` layer if `package`'s namespace has any `importFrom` entries.
fn extend_with_namespace_imports(
    package: Package,
    namespace: &Namespace,
    layers: &mut Vec<ResolutionLayer>,
) {
    if namespace.imports.is_empty() {
        return;
    }
    layers.push(ResolutionLayer::Import(ImportLayer::From(package)));
}

/// A missing `import(pkg)` source adds no layer, unlike `importFrom()`,
/// which names a binding even when its source package is unknown.
fn extend_with_namespace_package_imports(
    db: &dyn SourceDb,
    package: Package,
    namespace: &Namespace,
    layers: &mut Vec<ResolutionLayer>,
) {
    for pkg_name in &namespace.package_imports {
        if let Some(pkg) = package.dependency(db, pkg_name) {
            layers.push(ResolutionLayer::Import(ImportLayer::Import(pkg)));
        }
    }
}
