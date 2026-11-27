use std::cell::OnceCell;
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

/// Packages attached by a band of the search path, in lookup order, with
/// whether the walks behind them are complete ([`AttachWalk::is_complete()`]).
/// An incomplete band can lack packages R attaches.
/// Lookup uses the packages it has either way.
///
/// The later files' band in [`FileLoadLayers`] is the exception: its
/// completeness comes from [`walk_runs_alone()`], not from the walk that
/// produced its packages (see [`LaterAttaches`]).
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

/// Cross-file layers that a sourcing file passes on to the file it sources.
///
/// `enclosing` contains definitions, NAMESPACE imports and, for a namespace
/// context, the base namespace, in lookup order.
/// `attaches` holds inherited, loader, and load-environment attaches in lookup
/// order. `tail` is the search-path suffix R searches last.
///
/// Keep `tail` unexpanded until lookup. Materializing a sourced file's tail
/// first would put its caller's attaches below `base`.
///
/// The sourced file's own attaches are omitted because which of them apply
/// depends on the cursor's view, which a query keyed on `(file,
/// CollationView)` can't hold, and reading them would tie
/// [`File::inherited_layers()`] to the file's `no_eq` semantic index.
/// [`InheritedLayers`] receives them as [`OwnAttaches`] names and chooses the
/// seed for the walk.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct CrossFileLayers {
    pub enclosing: Vec<ImportLayer>,
    pub attaches: AttachBand,
    pub tail: SearchPathTail,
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
/// top-level attaches in the seed (see [`Self::loader_lookup_order()`]).
/// Every other reader sees the bands through [`Self::attaches()`], or
/// [`Self::attach_coverage()`] to check package facts.
///
/// Like [`CrossFileLayers`], this omits the file's own attaches.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct FileLoadLayers {
    pub environments: EnvironmentChain,
    pub current_file: File,
    enclosing: Vec<ImportLayer>,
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
    /// lookup rewalks with its own seed.
    runs: Vec<AttachRun>,
    /// `runs` walked after the earlier band, each run seeded with the
    /// packages of the runs before it. Its completeness comes from
    /// [`walk_runs_alone()`] instead of this chained walk, so that it also
    /// covers the own lookup's rewalk.
    band: AttachBand,
    /// The packages [`walk_runs_alone()`] attaches, which include every
    /// package `band` or the own lookup's rewalk of `runs` can attach.
    reachable: Vec<Package>,
}

impl LaterAttaches {
    fn none() -> Self {
        Self {
            runs: Vec::new(),
            band: AttachBand::empty(),
            reachable: Vec::new(),
        }
    }
}

/// Packages some lookup can attach, with whether the walks behind them are
/// complete, in no particular order. Used to check package facts, never as a
/// lookup order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachCoverage {
    packages: Vec<Package>,
    complete: bool,
}

impl AttachCoverage {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read by the unknown-names gate")
    )]
    pub(crate) fn packages(&self) -> &[Package] {
        &self.packages
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read by the unknown-names gate")
    )]
    pub(crate) fn is_complete(&self) -> bool {
        self.complete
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
    /// The later band's completeness also covers the own context's rewalk of
    /// the later files' names (see [`walk_runs_alone()`]).
    pub(crate) fn attaches(&self) -> AttachBand {
        let mut band = self.later.band.clone();
        band.append(self.earlier.clone());
        band
    }

    /// Every package a lookup in any context built from these layers can
    /// attach from the stored bands, for checking package facts, with the
    /// completeness of [`Self::attaches()`].
    ///
    /// This is a superset of the packages of [`Self::attaches()`]: the own
    /// context's lookups rewalk the later files' names seeded with the file's
    /// own top-level attaches, and with later runs in different
    /// environments, a repeat can then skip a different copy of a package
    /// than the stored walk skips, so the rewalk can reach a copy the stored
    /// band lacks. The coverage adds the packages of each later run walked
    /// alone (see [`walk_runs_alone()`]). Not a lookup order: adding these
    /// packages to lookup would attach copies R doesn't.
    ///
    /// The file's own attaches aren't included, as in every band here.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read by the unknown-names gate")
    )]
    pub(crate) fn attach_coverage(&self) -> AttachCoverage {
        let earlier = self
            .earlier
            .layers()
            .iter()
            .filter_map(|layer| match layer {
                ImportLayer::Package(package) => Some(*package),
                _ => None,
            });
        // No package appears twice: `walk_runs_alone()` skips every name in
        // the earlier band (see `Self::attached_before_own()`).
        AttachCoverage {
            packages: self
                .later
                .reachable
                .iter()
                .copied()
                .chain(earlier)
                .collect(),
            complete: self.later.band.is_complete() && self.earlier.is_complete(),
        }
    }

    fn definition_layers(&self) -> impl Iterator<Item = ImportLayer> + '_ {
        self.environment_files()
            .chain(self.enclosing.iter().cloned())
    }

    fn environment_files(&self) -> impl Iterator<Item = ImportLayer> + '_ {
        self.environments
            .lookup_files()
            .filter(|file| *file != self.current_file)
            .map(ImportLayer::File)
    }

    /// The file's own context in lookup order. Other files in its load
    /// environments outrank the layers from [`Self::loader_lookup_order()`].
    pub(crate) fn lookup_order(&self, db: &dyn SourceDb, own: &OwnAttaches) -> Vec<ImportLayer> {
        self.environment_files()
            .chain(self.loader_lookup_order(db, own))
            .collect()
    }

    /// The file's own context in lookup order, excluding definitions from
    /// other load-environment files but retaining their attaches.
    ///
    /// Attach lookup priority is highest for function-body attaches, then
    /// later files, own top-level attaches, earlier files and the loader,
    /// then the tail. [`Self::own_attach_layers()`] seeds the walks in runtime
    /// order so repeated attaches keep their original positions.
    pub(crate) fn loader_lookup_order(
        &self,
        db: &dyn SourceDb,
        own: &OwnAttaches,
    ) -> Vec<ImportLayer> {
        let attaches = self.own_attach_layers(db, own);
        lookup_order_with_tail(
            db,
            &self.enclosing,
            &attaches,
            self.earlier.layers(),
            self.tail,
        )
        .collect()
    }

    /// The file's own context in the shape of its sourcing contexts: the
    /// file's own attaches walked after its tail alone and ranked above the
    /// whole of [`Self::attaches()`], visible file-wide. A comparison with
    /// the sourcing contexts then differs only by what the sourcing files
    /// contribute.
    ///
    /// [`Self::lookup_order()`] is R's order for a function body, where later
    /// collation files outrank the file's own top-level attaches, but not
    /// for a top-level call, and a file-wide comparison can't tell them
    /// apart.
    fn sourcing_shaped_lookup_order(
        &self,
        db: &dyn SourceDb,
        own: &OwnAttaches,
    ) -> Vec<ImportLayer> {
        self.flattened_lookup_order(db, &[], own)
    }

    /// The file's own context and its sourcing contexts `sites`, flattened
    /// into one lookup order ending in this context's tail. Walks `own` as
    /// [`InheritedLayers::lookup_orders()`] does.
    fn flattened_lookup_order(
        &self,
        db: &dyn SourceDb,
        sites: &[InheritedLayers],
        own: &OwnAttaches,
    ) -> Vec<ImportLayer> {
        let mut enclosing: Vec<ImportLayer> = self.definition_layers().collect();
        let mut attaches = self.attaches().layers;
        for site in sites {
            enclosing.extend(site.layers.enclosing.iter().cloned());
            attaches.extend(site.layers.attaches.layers().iter().cloned());
        }

        // The flattened view expands only the sourced file's own tail in
        // its environment. Per-context lookups preserve the distinct tails
        // contributed by sourcing files.
        let own = own.band_after_tail(db).layers();
        lookup_order_with_tail(db, &enclosing, own, &attaches, self.tail).collect()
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
    /// file's semantic index. Like the stored later-files walk, this walk
    /// resolves each file's names in that file's environment.
    fn own_attach_layers(&self, db: &dyn SourceDb, own: &OwnAttaches) -> Vec<ImportLayer> {
        let mut already_attached = self.attached_before_own(db);

        let top_level = own.walk_top_level(db, &already_attached);
        already_attached.extend(top_level.package_names(db));

        let later = walk_runs(db, &mut already_attached, &self.later.runs);

        let in_bodies = own.walk_in_bodies(db, &already_attached);

        let mut layers = in_bodies.into_layers();
        layers.extend(later.layers);
        layers.extend(top_level.into_layers());
        layers
    }

    /// The names attached before the current file runs: the tail's and the
    /// earlier band's. [`File::cross_file_layers()`] seeds its later-files
    /// walks with these, and [`Self::own_attach_layers()`] its rewalk, plus
    /// the file's own top-level attaches. [`Self::attach_coverage()`] covers
    /// the rewalk only because the stored walks' seed is contained in the
    /// rewalk's (see [`walk_runs_alone()`]).
    fn attached_before_own<'db>(&self, db: &'db dyn SourceDb) -> Vec<&'db str> {
        let mut names = self.tail.attached_names().to_vec();
        names.extend(package_names(db, self.earlier.layers()));
        names
    }
}

/// Assemble layers in lookup order, with `own` below `enclosing` but above
/// `attaches` and `tail`. The context types choose the seeds and pass only
/// the remaining attaches that belong below `own`.
fn lookup_order_with_tail<'a>(
    db: &dyn SourceDb,
    enclosing: &'a [ImportLayer],
    own: &'a [ImportLayer],
    attaches: &'a [ImportLayer],
    tail: SearchPathTail,
) -> impl Iterator<Item = ImportLayer> + 'a {
    // A namespace context already searched `base` among its enclosing
    // layers. A repeat can bind nothing new and would only duplicate
    // reports.
    let tail = tail
        .layers(db)
        .into_iter()
        .filter(|layer| !enclosing.contains(layer));
    enclosing
        .iter()
        .cloned()
        .chain(own.iter().cloned())
        .chain(attaches.iter().cloned())
        .chain(tail)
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
            AttachView::Eof => index.attach_is_certain(call.scope(), region),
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
    /// `layers.attaches` is complete only when every walk behind it is: the
    /// walks over `file`'s own attaches for each `source()` call, `file`'s
    /// own load context ([`FileLoadLayers::attaches()`]) and the bands `file`
    /// inherits in turn. It also covers the attaches of `calls`.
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

    /// One lookup order per tail from [`Self::tails()`], including the sourced
    /// file's `own` attaches.
    ///
    /// The walk over `own` is seeded with only the sourced file's own tail.
    /// Sourcing paths share these names, but an attach from one path may not
    /// have run in another, so sourcing-file attaches do not seed the walk.
    fn lookup_orders(&self, db: &dyn SourceDb, own: &OwnAttaches) -> Vec<Vec<ImportLayer>> {
        let own = own.band_after_tail(db).layers();
        self.tails()
            .map(|tail| {
                lookup_order_with_tail(
                    db,
                    &self.layers.enclosing,
                    own,
                    self.layers.attaches.layers(),
                    tail,
                )
                .collect()
            })
            .collect()
    }

    /// Lookup alternatives per tail and `source()` call, with each layer
    /// paired with whether it is certain. Eager calls have separate lookup
    /// orders. A function-body call can run before the parent's definitions
    /// and attaches, so those layers contribute candidates without masking
    /// lower-priority layers.
    fn alternatives(&self, db: &dyn SourceDb, own: &OwnAttaches) -> Vec<Vec<(ImportLayer, bool)>> {
        if self.calls.is_empty() {
            return self
                .lookup_orders(db, own)
                .into_iter()
                .map(|layers| layers.into_iter().map(|layer| (layer, true)).collect())
                .collect();
        }
        let own = own.band_after_tail(db).layers();
        let mut alternatives = Vec::new();
        for call in &self.calls {
            for tail in self.tails() {
                let certain = |layer: &ImportLayer| (layer.clone(), true);
                let direct = |layer: &ImportLayer| (layer.clone(), !call.possible);
                let layers = call
                    .enclosing
                    .iter()
                    .map(direct)
                    .chain(
                        self.layers.enclosing[self.shared_enclosing..]
                            .iter()
                            .map(certain),
                    )
                    .chain(own.iter().map(certain))
                    .chain(call.attaches.iter().map(direct))
                    .chain(
                        self.layers.attaches.layers()[self.shared_attaches..]
                            .iter()
                            .map(certain),
                    )
                    .chain(tail.layers(db).into_iter().map(|layer| (layer, true)))
                    .collect();
                alternatives.push(layers);
            }
        }
        alternatives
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

    /// The own context when no file sources this one, otherwise the own and
    /// sourcing contexts flattened into one lookup order.
    fn imports_in(self, db: &dyn Db, view: ImportView<'_>) -> Vec<ImportLayer> {
        let own = self.own_attaches(db, view.attaches);
        let context = self.cross_file_layers(db, view.collation);
        let sites = self.inherited_layers(db, view.collation);
        if sites.is_empty() {
            return context.lookup_order(db, &own);
        }
        context.flattened_lookup_order(db, sites, &own)
    }

    /// Namespace imports, own attaches, loader attaches, and the search-path
    /// tail, without environment file contributions or sourcing alternatives.
    ///
    /// Tracked so the `no_eq` semantic index read by `own_attaches()` cannot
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
        let own = self.own_attaches(db, view.attaches);
        self.cross_file_layers(db, view.collation)
            .loader_lookup_order(db, &own)
    }

    /// One lookup-ordered alternative per file that sources this file (see
    /// [`File::inherited_layers`]) and per search-path tail it runs under
    /// ([`InheritedLayers::tails()`]), excluding the loader's own environment.
    ///
    /// The alternatives are resolved independently, not as a priority order.
    /// Symbols resolve in each and are returned as a union of results.
    ///
    /// Tracked query, firewall between `resolve()` and the `no_eq`
    /// `semantic_index()` read by `own_attaches()`. Equal alternative lists
    /// prevent semantic-index edits from invalidating `resolve()`.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn imports_by_sourcing_file(self, db: &dyn Db) -> Vec<Vec<ImportLayer>> {
        let view = ImportView::DEFERRED;
        let sites = self.inherited_layers(db, view.collation);
        if sites.is_empty() {
            return Vec::new();
        }
        let own = self.own_attaches(db, view.attaches);
        sites
            .iter()
            .flat_map(|site| site.lookup_orders(db, &own))
            .collect()
    }

    /// Sourcing alternatives at `offset`, see [`InheritedLayers::alternatives()`].
    pub(crate) fn sourcing_alternatives_at(
        self,
        db: &dyn Db,
        offset: TextSize,
    ) -> Vec<(File, Vec<(ImportLayer, bool)>)> {
        let view = ImportView::at(db, self, &offset);
        let sites = self.inherited_layers(db, view.collation);
        if sites.is_empty() {
            return Vec::new();
        }
        let own = self.own_attaches(db, view.attaches);
        sites
            .iter()
            .flat_map(|site| {
                site.alternatives(db, &own)
                    .into_iter()
                    .map(|layers| (site.file, layers))
            })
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
        let own = self.own_attaches(db, AttachView::Anywhere);
        self.inherited_layers(db, CollationView::Deferred)
            .iter()
            .flat_map(|site| {
                site.lookup_orders(db, &own)
                    .into_iter()
                    .map(|layers| (site.file, layers))
            })
            .collect()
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

    /// The file's own deferred context in the shape of its sourcing contexts
    /// (see [`File::inherited_imports_by_sourcing_file()`] and
    /// [`FileLoadLayers::sourcing_shaped_lookup_order()`]), with every own
    /// attach visible.
    pub(crate) fn standalone_imports(self, db: &dyn Db) -> Vec<ImportLayer> {
        let own = self.own_attaches(db, AttachView::Anywhere);
        self.cross_file_layers(db, CollationView::Deferred)
            .sourcing_shaped_lookup_order(db, &own)
    }

    /// The `library()` and `require()` calls visible to `view`, in call
    /// order, split by whether the call sits in a lazy scope. Reads the
    /// file's own semantic index.
    fn own_attaches<'db>(self, db: &'db dyn Db, view: AttachView<'_>) -> OwnAttaches<'db> {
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
    /// attaches (see [`CrossFileLayers`]). Never reads the file's own semantic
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
        let later_runs = attach_runs(db, &later_files);

        // All three walks skip tail and loader packages. `file_layers.earlier`
        // holds only the loader's attaches until the earlier files' band is
        // added to it.
        let mut already_attached = file_layers.attached_before_own(db);
        let mut earlier = walk_runs(db, &mut already_attached, &earlier_runs);
        earlier.append(file_layers.earlier);
        file_layers.earlier = earlier;

        // Both later-files walks also skip packages attached by earlier files.
        let mut already_attached = file_layers.attached_before_own(db);
        let alone = walk_runs_alone(db, &already_attached, &later_runs);
        let later = walk_runs(db, &mut already_attached, &later_runs);

        file_layers.later = LaterAttaches {
            runs: later_runs,
            band: AttachBand::new(later.layers, alone.complete),
            reachable: alone.packages,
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
        let band = source_site
            .own_attaches(db, attach_view)
            .walk_after_tail(db);
        let complete = band.is_complete();
        let layers = SourceCallLayers {
            enclosing,
            attaches: band.layers,
            possible: positions.is_none() && view == CollationView::Eager,
        };
        (layers, complete)
    };
    let (merged, mut complete) =
        direct((!lazy && !offsets.is_empty()).then_some(offsets.as_slice()));
    // A lone pinned call has the same layers and certainty as the flat view.
    // Lookup reads each call alternative's layers, so its walk counts too.
    let mut calls = Vec::new();
    if offsets.len() > 1 || lazy {
        for offset in &offsets {
            let (call, call_complete) = direct(Some(std::slice::from_ref(offset)));
            complete &= call_complete;
            calls.push(call);
        }
    }
    if view == CollationView::Eager && (lazy || offsets.is_empty()) {
        calls.push(merged.clone());
    }
    let mut enclosing = merged.enclosing;
    let mut attaches = AttachBand::new(merged.attaches, complete);
    let shared_enclosing = enclosing.len();
    let shared_attaches = attaches.layers.len();
    let own_cross = source_site.cross_file_layers(db, view);
    let grandparents = source_site.inherited_layers(db, view);
    enclosing.extend(own_cross.definition_layers());
    enclosing.extend(
        grandparents
            .iter()
            .flat_map(|site| site.layers.enclosing.iter().cloned()),
    );

    for site in grandparents {
        attaches.append(site.layers.attaches.clone());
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
        layers: CrossFileLayers {
            enclosing,
            attaches,
            tail,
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

    FileLoadLayers {
        environments: environments.clone(),
        current_file: file,
        enclosing,
        earlier: AttachBand::from_walk(loader_attach_walk(db, file, context)),
        later: LaterAttaches::none(),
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
    if let LoadKind::Namespace(package) = context.kind {
        let depends = package.depends(db).as_deref().unwrap_or_default();
        names.extend(depends.iter().map(String::as_str));
    }
    let environment = context.kind.environment(db, file);
    attach_closure(db, environment, attached, names)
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

/// Walk each run of `runs` on its own, skipping only `already_attached`, and
/// collect the packages the walks attach and whether every walk is complete
/// ([`AttachWalk::is_complete()`]).
///
/// [`walk_runs()`] seeds each run with the packages of the runs before it,
/// and the own context's rewalk ([`FileLoadLayers::loader_lookup_order()`])
/// also seeds them with the file's own top-level attaches. Neither chained
/// walk bounds the other: when runs resolve in different environments, a
/// repeat can skip a different copy of a package in each walk, so a `Depends`
/// one walk follows is never followed by the other, and a later run's
/// `library()` of that dependency can fail in only one of them or attach a
/// different copy. A walk of one run with a smaller seed visits every name a
/// more seeded walk of that run visits, in the same environment, so it meets
/// all of their gaps and attaches all of their packages.
///
/// Later runs span environments only when testthat's `in_testthat_dir()`
/// accepts a nested `.../tests/testthat/` fixture directory, whose helpers
/// join the package's helper collation but resolve in the fixture's own
/// environment. Otherwise the later files form at most one run, whose walk
/// alone is the stored walk.
fn walk_runs_alone(
    db: &dyn SourceDb,
    already_attached: &[&str],
    runs: &[AttachRun],
) -> AttachCoverage {
    let mut coverage = AttachCoverage {
        packages: Vec::new(),
        complete: true,
    };
    for run in runs {
        let names = run.names.iter().map(String::as_str);
        let walk = attach_closure(db, run.environment, already_attached, names);
        coverage.complete &= walk.is_complete();
        for package in walk.packages {
            if !coverage.packages.contains(&package) {
                coverage.packages.push(package);
            }
        }
    }
    coverage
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
