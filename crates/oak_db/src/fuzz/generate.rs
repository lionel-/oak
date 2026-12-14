//! Builds fixed `source()`-graph motifs for mutation to grow from.
//!
//! Each seed drafts every acyclic motif, whose checkpoints the fresh-database
//! oracle compares, plus four cyclic motifs and one loader cycle, whose
//! histories usually break their cycle so later checkpoints compare again,
//! and one value cycle, whose bindings read each other across a Shiny app
//! without a `source()` cycle. Cyclic
//! motifs are source cycles, closed by `source()` edges alone or with a
//! collation loader, not Salsa query cycles. Mutation may redirect or delete
//! any edge, including one that makes a motif cyclic.
//!
//! Package re-export layers live in `packages`; draft assembly and edit-history
//! generation stay together here to preserve their random draw order.

mod packages;

use std::array;
use std::collections::BTreeMap;

use oak_semantic::fuzz::Expr;
use oak_semantic::fuzz::LoopForm;
use oak_semantic::fuzz::Program;
use oak_semantic::fuzz::Stmt;
use rand::rngs::StdRng;
use rand::RngExt;
use rand::SeedableRng;

use self::packages::cycle_break;
use self::packages::empty_package;
use self::packages::package_entry;
use self::packages::package_layer;
use self::packages::reexport_layer;
use self::packages::PackageLayer;
use self::packages::WORKSPACE_PACKAGE;
use crate::file_imports::CollationView;
use crate::fuzz::budgets::MAX_DEPTH;
use crate::fuzz::budgets::MAX_FILES;
use crate::fuzz::budgets::MAX_OPS;
use crate::fuzz::build::call;
use crate::fuzz::build::function_def;
use crate::fuzz::build::library;
use crate::fuzz::build::qualified_source;
use crate::fuzz::build::shadow;
use crate::fuzz::build::source;
use crate::fuzz::choose::binding_name;
use crate::fuzz::choose::change_value;
use crate::fuzz::choose::cold_entries;
use crate::fuzz::choose::facts_outcome;
use crate::fuzz::choose::has_constant;
use crate::fuzz::choose::observing_query;
use crate::fuzz::choose::random_depends_edit;
use crate::fuzz::choose::random_query;
use crate::fuzz::choose::random_value;
use crate::fuzz::choose::value_statement;
use crate::fuzz::choose::Shape;
use crate::fuzz::choose::EXPORT_PATTERNS;
use crate::fuzz::scenario::Edit;
use crate::fuzz::scenario::Op;
use crate::fuzz::scenario::Query;
use crate::fuzz::scenario::Scenario;
use crate::fuzz::scenario::Site;
use crate::fuzz::source_graph::load_order;
use crate::fuzz::source_graph::source_file_target;
use crate::fuzz::source_graph::SourceGraph;
use crate::fuzz::spec::FileId;
use crate::fuzz::spec::FileSpec;
use crate::fuzz::spec::Owner;
use crate::fuzz::spec::PackageId;
use crate::fuzz::spec::PackageKind;
use crate::fuzz::spec::PackageSpec;
use crate::fuzz::spec::WorkspaceSpec;

const ATTACHABLE: [&str; 3] = ["pkga", "pkgb", "pkgc"];

const OBSERVE_EDIT_ODDS: f64 = 0.7;

/// Probability that a [`Draft::history()`] round attempts a `Depends:` edit
/// instead of toggling a `source()` edge.
const DEPENDS_EDIT_ODDS: f64 = 0.3;

/// Probability that a [`Draft::history()`] round edits a `source()` edge with
/// [`Draft::cycle_edit()`] rather than [`Draft::toggle_edge()`].
const CYCLE_EDIT_ODDS: f64 = 0.3;

/// Probability that a [`Draft::history()`] round on a cyclic draft breaks the
/// cycle with [`Draft::cycle_edit()`] before drawing any other edit. Comparisons
/// resume once a cycle breaks, so the oracle compares the readers of a former
/// cycle only in histories that break it.
const BREAK_CYCLE_ODDS: f64 = 0.8;

/// Probability that a re-export cycle draft's history removes an edge of the
/// cycle before its last read, see [`packages::cycle_break()`]. Only such a
/// removal breaks the cycle in the model (see `cycles::model_cyclic()`); a
/// local definition only stops a resolution before it follows the edges.
const BREAK_REEXPORT_CYCLE_ODDS: f64 = 0.5;

/// Probability that a drafted file follows its binding with a
/// [`value_statement()`] for the same name.
const VALUE_STATEMENT_ODDS: f64 = 0.5;

/// Probability that a [`Draft::history()`] round's unobserved edit rewrites a
/// constant with [`Draft::change_value()`] rather than adding a binding with
/// [`Draft::touch()`].
const CHANGE_VALUE_ODDS: f64 = 0.5;

/// Upper bound on the [`random_depends_edit()`] draws that seed a draft's
/// initial `Depends:` fields.
const INITIAL_DEPENDS_EDITS: usize = 3;

/// A `history()` round's worst case: `query`, `touch`, `query`, `edit`, `query`.
const MAX_ROUND_OPS: usize = 5;

/// The marker toggle and its observing query, appended unconditionally after
/// `history()`'s rounds for a Shiny draft.
const SHINY_MARKER_OPS: usize = 2;

/// Keep the smallest source-graph motifs flat, then add nested paths for
/// directory-walk coverage.
const NESTED_FROM: usize = 3;

const NESTED_DIR: &str = "sub";

/// Install every package named by [`EffectRecipe`] so mutated calls such as
/// `shiny::reactive()` and `library(S7)` can resolve.
pub(super) const EFFECT_PACKAGES: [&str; 4] = ["S7", "magrittr", "shiny", "targets"];

pub(super) const UNINSTALLED: &str = "pkgz";

pub(crate) fn seed_corpus(seed: u64) -> Vec<Scenario> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut scenarios = Vec::new();

    let drafted = motifs(seed)
        .into_iter()
        .chain([Motif::LoaderCycle, Motif::ValueCycle]);
    for (index, motif) in drafted.enumerate() {
        // Only a package collation has the loader that closes a loader cycle,
        // and only a Shiny app's loader reads the sourced file of a value
        // cycle at its end. The value cycle takes no re-export layer, which
        // the other drafts cover.
        let (layer, layout, shape) = match motif {
            Motif::LoaderCycle => {
                let layer = package_layer(seed, index);
                (layer, FileLayout::Plain, shiny_shape(seed, index))
            },
            Motif::ValueCycle => (PackageLayer::Bare, FileLayout::Shiny, ShinyShape::AppEntry),
            _ => {
                let layer = package_layer(seed, index);
                (
                    layer,
                    file_layout(seed, index, layer),
                    shiny_shape(seed, index),
                )
            },
        };
        let mut draft = Draft::new(
            motif,
            layer,
            layout,
            shape,
            testthat_shape(seed, index),
            &mut rng,
            value_rng(seed, index),
        );
        let mut initial = draft.spec();
        let facts_target = draft
            .packages
            .iter()
            .find(|package| {
                package.kind == PackageKind::Library && !package.export_patterns.is_empty()
            })
            .map(|package| package.name.as_str())
            .unwrap_or("base");
        let facts = rng
            .random_bool(0.4)
            .then(|| facts_outcome(&mut rng, &initial, facts_target));
        if rng.random_bool(0.3) {
            initial.facts.may_be_computed = true;
        }
        // Files rarely look up the re-exported name, so the cold entry would
        // be a re-export cycle's only reader. Every scenario of the group
        // ends by reading the cycle too, in the history's last revision, and
        // keeps that reader through mutations that replace its cold entry.
        let cycle_reader = match layer {
            PackageLayer::Cycle => draft.package_entry.clone(),
            PackageLayer::Bare | PackageLayer::Chain | PackageLayer::Local => None,
        };
        // Some histories then remove an edge of the cycle, between two reads
        // of it, so the edited database must drop the `Package::resolve()`
        // fallback that the first read memoizes.
        let cycle_break = match cycle_reader {
            Some(_) if rng.random_bool(BREAK_REEXPORT_CYCLE_ODDS) => {
                Some(cycle_break(&mut rng, draft.owner))
            },
            _ => None,
        };
        let reserved = usize::from(facts.is_some()) * 3 +
            usize::from(cycle_reader.is_some()) +
            usize::from(cycle_break.is_some()) * 2;
        let mut ops = draft.history(&mut rng, reserved);
        if let Some(facts) = facts {
            let visible = Query::VisibleNamesAt(FileId(0), Site::Eof);
            ops.extend([
                Op::Query(visible.clone()),
                Op::Facts(facts),
                Op::Query(visible),
            ]);
        }
        if let (Some(reader), Some(removal)) = (&cycle_reader, cycle_break) {
            ops.extend([Op::Query(reader.clone()), Op::RemoveReexport(removal)]);
        }
        ops.extend(cycle_reader.map(Op::Query));

        // File 0 participates in every non-isolated motif; additional files
        // can be disconnected. Demand its index before any history edits.
        let mut entries = cold_entries(&mut rng, &Shape::of(&initial), FileId(0));

        // Pair the chain with a matching entry so package recovery coverage
        // does not depend on random query selection.
        entries.extend(draft.package_entry.clone());

        // Enter at the sourced member, the key a loader cycle repeats, so
        // `cross_file_layers()` recovery does not depend on random query
        // selection either.
        if motif == Motif::LoaderCycle {
            entries.push(Query::CrossFileLayers(FileId(1), CollationView::Eager));
        }

        for cold_entry in entries {
            let mut scenario = Scenario {
                seed,
                variant: scenarios.len(),
                initial: initial.clone(),
                cold_entry,
                ops: ops.clone(),
            };
            scenario.supply_lazy_uses();
            scenarios.push(scenario);
        }
    }

    scenarios
}

/// Seeds the stream that draws a draft's constants and value statements, see
/// [`Draft::values`]. Shifting the draft position into the high half keeps the
/// seed distinct from every campaign seed below `2^32` and from other drafts'.
fn value_rng(seed: u64, draft: usize) -> StdRng {
    StdRng::seed_from_u64(seed ^ ((draft as u64 + 1) << 32))
}

/// Shape of the `source()` graph. `Overlapping` has two cycles through file 0,
/// so dropping one edge can leave the other intact.
///
/// Acyclic motifs give only the shape: `Draft::new()` points each of their
/// edges from the file [`load_order()`] places later to the one it places
/// earlier, so a loader cannot add a cycle. Cyclic motifs keep the listed
/// directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Motif {
    /// No edges.
    Isolated,
    /// `0 -> 1 -> ... -> n-1`, acyclic.
    Chain,
    /// `0 -> 1`, `0 -> 2`, `1 -> 3`, `2 -> 3`: file 3 is reached along two
    /// paths, acyclic.
    Diamond,
    /// `0 -> k` for every other file `k`, acyclic.
    Fan,
    /// `0 -> 1` twice, so file 1 is sourced at two positions of one file.
    /// The sourcing file binds its value between the two calls, and the two
    /// files' bindings read each other, see [`close_value_cycle()`].
    DoubleSource,
    /// `0 -> 0`.
    SelfLoop,
    /// `0 -> 1 -> 0`.
    Mutual,
    /// `0 -> 1 -> 2 -> 0`.
    Ring,
    /// Two cycles sharing file 0.
    Overlapping,
    /// `0 <-> 1` with `2 -> 1` hanging off it.
    Tail,
    /// `0 -> 1` in a package collation, where `R/a.R` sources the later
    /// member `R/b.R`. The source graph is acyclic, but the collation loader
    /// gives `R/b.R` its predecessor's attaches, so `cross_file_layers()` of
    /// `R/b.R` reads `R/a.R`, whose index reads `R/b.R`'s exports. No other
    /// motif is sure to close a cycle through `cross_file_layers()`: the
    /// cyclic motifs can be loose scripts, Shiny apps or self-loops.
    /// [`seed_corpus()`] drafts it after [`motifs()`] in every seed.
    LoaderCycle,
    /// `0 -> 2` in a Shiny app, where `app.R` binds its value to the `R/`
    /// file's binding before sourcing it, and the `R/` file binds its value
    /// to `app.R`'s. The Shiny loader runs the `R/` file before `app.R`, so
    /// the source graph is acyclic, but the two bindings read each other: a
    /// fixpoint cycle of the type layer, see [`close_value_cycle()`].
    /// [`seed_corpus()`] drafts it after [`Motif::LoaderCycle`] in every seed.
    ValueCycle,
}

const ACYCLIC_MOTIFS: [Motif; 5] = [
    Motif::Isolated,
    Motif::Chain,
    Motif::Diamond,
    Motif::Fan,
    Motif::DoubleSource,
];

const CYCLIC_MOTIFS: [Motif; 5] = [
    Motif::SelfLoop,
    Motif::Mutual,
    Motif::Ring,
    Motif::Overlapping,
    Motif::Tail,
];

const CYCLIC_PER_SEED: usize = 4;

/// Positions of the cyclic motifs among a seed's motifs, interleaved with the
/// acyclic ones.
const CYCLIC_POSITIONS: [usize; CYCLIC_PER_SEED] = [2, 4, 6, 8];

/// Cyclic motif positions that `package_layer()` pairs with
/// `PackageLayer::Cycle`.
pub(super) const CYCLE_LAYER_POSITIONS: [usize; 2] = [CYCLIC_POSITIONS[0], CYCLIC_POSITIONS[2]];

pub(super) const MOTIFS_PER_SEED: usize = ACYCLIC_MOTIFS.len() + CYCLIC_PER_SEED;

/// Every acyclic motif plus [`CYCLIC_PER_SEED`] consecutive cyclic motifs at
/// [`CYCLIC_POSITIONS`], rotated by seed so every cyclic motif takes every
/// position. With the loader cycle, about half of a seed's scenarios start
/// cyclic, and [`Draft::history()`] usually breaks their cycle, so the oracle
/// sees both recovery and comparisons resuming after a break.
fn motifs(seed: u64) -> [Motif; MOTIFS_PER_SEED] {
    let first = (seed % CYCLIC_MOTIFS.len() as u64) as usize;
    let mut cyclic = (first..).map(|index| CYCLIC_MOTIFS[index % CYCLIC_MOTIFS.len()]);
    let mut acyclic = ACYCLIC_MOTIFS.into_iter();
    array::from_fn(|position| {
        let next = if CYCLIC_POSITIONS.contains(&position) {
            cyclic.next()
        } else {
            acyclic.next()
        };
        match next {
            Some(motif) => motif,
            None => panic!("harness bug: no motif left for position {position}"),
        }
    })
}

/// Rotates convention-driven layouts by motif position so every seed corpus
/// covers each one without tying it to a particular source graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileLayout {
    /// Loose scripts, or package collation with nested scripts under `inst/`.
    Plain,
    /// Package collation followed by `tests/testthat/` helpers and tests.
    Testthat,
    /// A loose-script Shiny app with `app.R`, `global.R`, and `R/` autoload members.
    /// Its entry classification depends on `app.R`'s content.
    Shiny,
}

/// One motif in three uses each convention-driven layout. A higher share would
/// overrepresent drafts that require a package or `Owner::Script`.
const FILE_LAYOUT_PERIOD: usize = 3;

/// Four files allow the collation member, a test, and the `helper*.R` and
/// `setup*.R` pair required to exercise support ordering.
const TESTTHAT_FILES: usize = 4;

/// Every Shiny shape requires an entry file, `global.R`, and an `R/` member.
/// `UiServerPair` requires two entry files.
const SHINY_FILES: usize = 4;

/// `Local` needs a package collation member for its export. Shiny's loose
/// `app.R`, `global.R`, and `R/` scripts cannot provide one, so use `Plain`.
fn file_layout(seed: u64, motif: usize, layer: PackageLayer) -> FileLayout {
    let offset = (seed % FILE_LAYOUT_PERIOD as u64) as usize;
    let layout = match (motif + offset) % FILE_LAYOUT_PERIOD {
        0 => FileLayout::Testthat,
        1 => FileLayout::Shiny,
        _ => FileLayout::Plain,
    };
    match (layout, layer) {
        (FileLayout::Shiny, PackageLayer::Local) => FileLayout::Plain,
        (layout, _) => layout,
    }
}

/// Rotated independently of [`file_layout()`] to cover testthat support-file
/// ordering and exclusions beyond the regular helper and test alternation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestthatShape {
    HelperOnly,
    /// Basename sorting followed by LIFO lookup makes `setup*.R` shadow
    /// `helper*.R` when both define the same name.
    SetupInterleaved,
    /// `teardown*.R` runs after tests, so it is excluded from test support.
    TeardownExcluded,
    /// Only direct `tests/testthat/` children are testthat files.
    NestedNonTestthatFile,
}

const TESTTHAT_SHAPE_PERIOD: usize = 4;

fn testthat_shape(seed: u64, motif: usize) -> TestthatShape {
    let offset = (seed % TESTTHAT_SHAPE_PERIOD as u64) as usize;
    match (motif + offset) % TESTTHAT_SHAPE_PERIOD {
        0 => TestthatShape::HelperOnly,
        1 => TestthatShape::SetupInterleaved,
        2 => TestthatShape::TeardownExcluded,
        _ => TestthatShape::NestedNonTestthatFile,
    }
}

/// Rotated independently of [`file_layout()`] so each seed corpus covers
/// Shiny detection paths beyond a conventional `app.R` layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShinyShape {
    /// The only shape whose entry marker `history()` toggles.
    AppEntry,
    /// `_disable_autoload.R` unclassifies every `R/` sibling by its presence,
    /// so an edit cannot toggle this behavior within one history.
    DisabledAutoload,

    UiServerPair,
    /// Package-owned `inst/app/` files bypass collation, so Shiny is considered
    /// after package classification returns `None`.
    PackageInstApp,
    /// `in_r_directory()` keeps nested `R/app.R` in the outer app despite its
    /// own marker.
    NestedAppFile,
}

const SHINY_SHAPE_PERIOD: usize = 5;

/// Multiply `motif` by three so `PackageInstApp` does not always coincide with
/// `PackageLayer::Local`, whose downgrade would otherwise make it unreachable.
fn shiny_shape(seed: u64, motif: usize) -> ShinyShape {
    let offset = (seed % SHINY_SHAPE_PERIOD as u64) as usize;
    match (3 * motif + offset) % SHINY_SHAPE_PERIOD {
        0 => ShinyShape::AppEntry,
        1 => ShinyShape::DisabledAutoload,
        2 => ShinyShape::UiServerPair,
        3 => ShinyShape::PackageInstApp,
        _ => ShinyShape::NestedAppFile,
    }
}

impl Motif {
    fn min_files(self) -> usize {
        match self {
            Motif::Isolated | Motif::SelfLoop => 1,
            Motif::Chain | Motif::DoubleSource | Motif::Mutual | Motif::LoaderCycle => 2,
            Motif::Fan | Motif::Ring | Motif::Overlapping | Motif::Tail | Motif::ValueCycle => 3,
            Motif::Diamond => 4,
        }
    }

    /// Whether the motif closes a cycle, through `source()` edges alone or
    /// through a loader. A cyclic motif keeps its listed edge directions.
    fn is_cyclic(self) -> bool {
        match self {
            Motif::Isolated |
            Motif::Chain |
            Motif::Diamond |
            Motif::Fan |
            Motif::DoubleSource |
            Motif::ValueCycle => false,
            Motif::SelfLoop |
            Motif::Mutual |
            Motif::Ring |
            Motif::Overlapping |
            Motif::Tail |
            Motif::LoaderCycle => true,
        }
    }

    fn edges(self, files: usize) -> Vec<(usize, usize)> {
        match self {
            Motif::Isolated => vec![],
            Motif::Chain => (0..files - 1).map(|index| (index, index + 1)).collect(),
            Motif::Diamond => vec![(0, 1), (0, 2), (1, 3), (2, 3)],
            Motif::Fan => (1..files).map(|index| (0, index)).collect(),
            Motif::DoubleSource => vec![(0, 1), (0, 1)],
            Motif::SelfLoop => vec![(0, 0)],
            Motif::Mutual => vec![(0, 1), (1, 0)],
            Motif::Ring => vec![(0, 1), (1, 2), (2, 0)],
            Motif::Overlapping => vec![(0, 1), (1, 0), (0, 2), (2, 0)],
            Motif::Tail => vec![(0, 1), (1, 0), (2, 1)],
            Motif::LoaderCycle => vec![(0, 1)],
            Motif::ValueCycle => vec![(0, 2)],
        }
    }
}

struct Draft {
    installed: Vec<String>,
    packages: Vec<PackageSpec>,
    owner: Owner,
    layout: FileLayout,
    /// Meaningful only when `layout` is `FileLayout::Shiny`.
    shape: ShinyShape,
    files: Vec<FileDraft>,
    /// Enters the re-export chain this draft built, `None` without one.
    package_entry: Option<Query>,
    /// See [`WorkspaceSpec::depends`].
    depends: BTreeMap<String, Vec<String>>,
    /// Packages explicitly attached by the drafted files. History edits
    /// preserve these attach calls, so the list remains valid throughout.
    attached: Vec<String>,
    /// Drawn from an acyclic motif, so [`Draft::toggle_edge()`] must not close
    /// a cycle. Only [`Draft::cycle_edit()`] closes one on purpose.
    acyclic: bool,
    /// Draws every constant, value statement and value change, apart from the
    /// stream that schedules files, edges, edits and queries. The palette's
    /// draws vary in number with the values drawn, so sharing one stream would
    /// let a palette change reschedule every later query.
    values: StdRng,
}

struct FileDraft {
    path: String,
    program: Program,
}

struct Edge {
    target: FileId,
    qualified: bool,
}

struct FileParts {
    path: String,
    attaches: Vec<String>,
    sources: Vec<Edge>,
    shadow: Option<&'static str>,
    /// Supplies an identifier in deferred collation for offset-keyed queries.
    deferred: Option<String>,
    /// Supplies the local definition at the end of a re-export chain.
    local_export: Option<String>,
    /// Stores the entry marker so shadow reselection can rebuild the `FileDraft`
    /// through `to_draft()` without dropping it.
    shiny_entry_marker: Option<&'static str>,
    /// The value of the file's own `val_<index>` binding, drawn once so
    /// `to_draft()` rebuilds the same program.
    value: Expr,
    /// A replacement write, `if` or loop that gives the binding another value.
    revalue: Option<Stmt>,
    /// How many of the file's `source()` calls precede its binding, all of
    /// them when `None`.
    sources_before_binding: Option<usize>,
}

impl Draft {
    fn new(
        motif: Motif,
        layer: PackageLayer,
        layout: FileLayout,
        shape: ShinyShape,
        testthat: TestthatShape,
        rng: &mut StdRng,
        mut values: StdRng,
    ) -> Self {
        let drawn = rng.random_range(motif.min_files()..=MAX_FILES);
        let count = match layout {
            FileLayout::Testthat => drawn.max(TESTTHAT_FILES),
            FileLayout::Shiny => drawn.max(SHINY_FILES),
            FileLayout::Plain => drawn,
        };
        let edges = motif.edges(count);

        // Only `PackageInstApp` needs package ownership. `file_layout()`
        // excludes the incompatible `Local` layer from all Shiny shapes.
        let owner = if layout == FileLayout::Shiny {
            match shape {
                ShinyShape::PackageInstApp => Owner::Package(PackageId(0)),
                ShinyShape::AppEntry |
                ShinyShape::DisabledAutoload |
                ShinyShape::UiServerPair |
                ShinyShape::NestedAppFile => Owner::Script,
            }
        } else if layer == PackageLayer::Local ||
            layout == FileLayout::Testthat ||
            motif == Motif::LoaderCycle ||
            rng.random_bool(0.5)
        {
            Owner::Package(PackageId(0))
        } else {
            Owner::Script
        };

        let mut installed = vec!["base".to_string()];
        installed.extend(EFFECT_PACKAGES.iter().map(|name| name.to_string()));
        // Lowering adds testthat's implicit attach only when it is installed.
        if layout == FileLayout::Testthat {
            installed.push("testthat".to_string());
        }
        for name in ATTACHABLE {
            if rng.random_bool(0.6) {
                installed.push(name.to_string());
            }
        }

        let mut parts: Vec<FileParts> = (0..count)
            .map(|index| FileParts::new(layout_path(layout, owner, shape, testthat, index)))
            .collect();

        // A loader that runs `target` after `sourcing` makes `target` depend
        // on `sourcing`, so an acyclic motif's edge must point the other way.
        let placed: Vec<(Owner, &str)> = parts
            .iter()
            .map(|part| (owner, part.path.as_str()))
            .collect();
        let order = load_order(&placed);
        for (sourcing, target) in edges {
            let (sourcing, target) = if motif.is_cyclic() || order[sourcing] > order[target] {
                (sourcing, target)
            } else {
                (target, sourcing)
            };
            parts[sourcing].sources.push(Edge {
                target: FileId(target),
                qualified: rng.random_bool(0.3),
            });
        }

        let (workspace_package, mut reexport_libs) = reexport_layer(rng, layer, &mut parts);
        if let Some(library) = reexport_libs.first_mut() {
            if rng.random_bool(0.5) {
                library
                    .export_patterns
                    .push(pick(rng, EXPORT_PATTERNS).to_string());
                parts[0].attaches.push(library.name.clone());
            }
        }
        let mut packages = Vec::new();
        match owner {
            Owner::Package(_) => {
                packages.push(workspace_package.unwrap_or_else(|| empty_package(WORKSPACE_PACKAGE)))
            },
            Owner::Script => {},
        }
        packages.extend(reexport_libs);

        let attachable_names: Vec<String> = installed
            .iter()
            .cloned()
            .chain(packages.iter().map(|package| package.name.clone()))
            .collect();
        for (index, part) in parts.iter_mut().enumerate() {
            if rng.random_bool(0.5) {
                part.attaches.push(attachable(rng, &attachable_names));
            }
            if rng.random_bool(0.4) {
                part.deferred = Some(binding_name(rng.random_range(0..count)));
            }
            part.value = random_value(&mut values);
            if values.random_bool(VALUE_STATEMENT_ODDS) {
                part.revalue = Some(value_statement(
                    &mut values,
                    &binding_name(index),
                    MAX_DEPTH,
                ));
            }
        }

        match motif {
            Motif::DoubleSource => close_value_cycle(&mut parts, 1),
            Motif::ValueCycle => {
                close_value_cycle(&mut parts, 0);
                // The loader cycle uses files 0 and 2. In the third file,
                // enter a loop-carried cycle through the first call head
                // before the assignment reads the same head again. The call
                // after the write must not share the first two heads' type.
                let name = binding_name(1);
                parts[1].value = Expr::function(vec![]);
                parts[1].revalue = Some(Stmt::Loop {
                    form: LoopForm::For,
                    body: vec![
                        call(&name),
                        Stmt::bind(&name, Expr::Call { name: name.clone() }),
                        call(&name),
                    ],
                });
            },
            Motif::Isolated |
            Motif::Chain |
            Motif::Diamond |
            Motif::Fan |
            Motif::SelfLoop |
            Motif::Mutual |
            Motif::Ring |
            Motif::Overlapping |
            Motif::Tail |
            Motif::LoaderCycle => {},
        }

        // `Expr::Call` is absent from `callees()`, so shadow selection cannot
        // suppress an entry marker.
        if layout == FileLayout::Shiny {
            match shape {
                ShinyShape::UiServerPair => {
                    parts[0].shiny_entry_marker = Some("shinyUI");
                    parts[1].shiny_entry_marker = Some("shinyServer");
                },
                // Both markers make `R/app.R` a genuine second-root candidate.
                // Entry detection must defer to the enclosing-app check.
                ShinyShape::NestedAppFile => {
                    parts[0].shiny_entry_marker = Some("shinyApp");
                    parts[2].shiny_entry_marker = Some("shinyApp");
                },
                ShinyShape::AppEntry |
                ShinyShape::DisabledAutoload |
                ShinyShape::PackageInstApp => {
                    parts[0].shiny_entry_marker = Some("shinyApp");
                },
            }
        }

        let paths: Vec<String> = parts.iter().map(|part| part.path.clone()).collect();
        let mut files: Vec<FileDraft> = parts
            .iter()
            .enumerate()
            .map(|(index, part)| part.to_draft(index, &paths))
            .collect();

        let index = rng.random_range(0..count);
        if rng.random_bool(0.3) {
            if let Some(callee) = pick_option(rng, &files[index].program.callees()) {
                parts[index].shadow = Some(callee.name);
                files[index] = parts[index].to_draft(index, &paths);
            }
        }

        let mut draft = Self {
            package_entry: package_entry(layer, owner),
            installed,
            packages,
            owner,
            layout,
            shape,
            files,
            depends: BTreeMap::new(),
            attached: parts
                .iter()
                .flat_map(|part| part.attaches.clone())
                .collect(),
            acyclic: !motif.is_cyclic(),
            values,
        };
        for _ in 0..rng.random_range(0..=INITIAL_DEPENDS_EDITS) {
            draft.edit_depends(rng);
        }
        draft
    }

    fn spec(&self) -> WorkspaceSpec {
        WorkspaceSpec {
            installed: self.installed.clone(),
            packages: self.packages.clone(),
            files: self
                .files
                .iter()
                .map(|file| FileSpec {
                    owner: self.owner,
                    path: file.path.clone(),
                    program: file.program.clone(),
                })
                .collect(),
            facts: Default::default(),
            depends: self.depends.clone(),
        }
    }

    /// Leaves room within `MAX_OPS` for the `appended` ops the caller adds
    /// after the history.
    fn history(&mut self, rng: &mut StdRng, appended: usize) -> Vec<Op> {
        let mut ops = Vec::new();
        // Edits change programs, never the file or package lists the queries
        // draw from, so one shape serves the whole history.
        let shape = Shape::of(&self.spec());

        // Reserve `SHINY_MARKER_OPS` for `AppEntry` so its history stays within
        // `MAX_OPS`, enforced when `Scenario::from_json()` replays artifacts.
        // Other Shiny shapes use classifications an edit cannot toggle.
        let reserved = if self.layout == FileLayout::Shiny && self.shape == ShinyShape::AppEntry {
            SHINY_MARKER_OPS
        } else {
            0
        };
        for _ in 0..rng.random_range(1..=3) {
            if ops.len() + MAX_ROUND_OPS + reserved + appended > MAX_OPS {
                break;
            }

            // Preserve unrelated entry points instead of making every query follow an edit.
            ops.push(Op::Query(random_query(rng, &shape)));
            if rng.random_bool(0.3) {
                // Keep consecutive, unobserved replacements reachable. The
                // touched file is drawn even when the value stream picks a
                // value change, so that choice leaves `rng` where it was.
                let touched = FileId(rng.random_range(0..self.files.len()));
                let change = self
                    .values
                    .random_bool(CHANGE_VALUE_ODDS)
                    .then(|| self.change_value())
                    .flatten();
                let edit = match change {
                    Some(edit) => edit,
                    None => self.touch(touched),
                };
                ops.push(edit);
                ops.push(Op::Query(random_query(rng, &shape)));
            }
            let breaking = self.graph().is_cyclic() && rng.random_bool(BREAK_CYCLE_ODDS);
            let depends = (!breaking && rng.random_bool(DEPENDS_EDIT_ODDS))
                .then(|| self.edit_depends(rng))
                .flatten();
            match depends {
                Some(edit) => {
                    ops.push(edit);
                    ops.push(query_after_depends_edit(rng, &shape));
                },
                None => {
                    let cycle_edit = (breaking || rng.random_bool(CYCLE_EDIT_ODDS))
                        .then(|| self.cycle_edit(rng))
                        .flatten();
                    let edit = match cycle_edit {
                        Some(edit) => edit,
                        None => self.toggle_edge(rng),
                    };
                    let edited = edit.file();
                    ops.push(edit);
                    ops.push(self.query_after_edit(rng, &shape, edited));
                },
            }
        }

        // Toggle the only loader classification that is not path-derived,
        // rather than relying on random edge edits.
        if self.layout == FileLayout::Shiny && self.shape == ShinyShape::AppEntry {
            let toggle = self.toggle_shiny_marker();
            let toggled = toggle.file();
            ops.push(toggle);
            ops.push(self.query_after_edit(rng, &shape, toggled));
        }

        ops
    }

    /// Usually targets the edited file, while random draws preserve unrelated
    /// entry points. Inferring true consumers would duplicate effect resolution,
    /// including shadow and provider suppression. Source motifs still exercise
    /// cross-file paths.
    fn query_after_edit(&self, rng: &mut StdRng, shape: &Shape, edited: Option<FileId>) -> Op {
        let Some(edited) = edited else {
            return Op::Query(random_query(rng, shape));
        };
        if !rng.random_bool(OBSERVE_EDIT_ODDS) {
            return Op::Query(random_query(rng, shape));
        }
        Op::Query(observing_query(rng, shape, edited))
    }

    /// Removes a `source()` edge or adds a missing one. In an acyclic draft the
    /// target excludes files whose new edge would close a cycle, falling back
    /// to [`Draft::touch()`] when no target remains, as for a single file.
    fn toggle_edge(&mut self, rng: &mut StdRng) -> Op {
        let files = self.files.len();
        let sourcing = rng.random_range(0..files);
        let graph = self.graph();
        let targets: Vec<usize> = (0..files)
            .filter(|&target| {
                !self.acyclic ||
                    self.edge_position(sourcing, target).is_some() ||
                    !graph.closes_cycle(sourcing, target)
            })
            .collect();
        let Some(&target) = pick_option(rng, &targets) else {
            return self.touch(FileId(rng.random_range(0..files)));
        };

        let existing = self.edge_position(sourcing, target);
        let target_path = self.files[target].path.clone();
        let statements = &mut self.files[sourcing].program.statements;
        match existing {
            Some(position) => {
                statements.remove(position);
            },
            None => {
                let index = leading_calls_end(statements);
                statements.insert(index, source(&target_path));
            },
        }
        self.edit(FileId(sourcing))
    }

    /// Closes a cycle along an existing path when the draft has none, or
    /// removes an edge on a cycle when it has one, so a history can lose its
    /// cycle and later checkpoints compare again. `None` when the graph offers
    /// neither, as for an edgeless draft.
    fn cycle_edit(&mut self, rng: &mut StdRng) -> Option<Op> {
        let graph = self.graph();
        if graph.is_cyclic() {
            let mut on_cycle = Vec::new();
            for (file, draft) in self.files.iter().enumerate() {
                for (position, stmt) in draft.program.statements.iter().enumerate() {
                    let Some(target) = self.file_named(source_file_target(stmt)) else {
                        continue;
                    };
                    if graph.closes_cycle(file, target) {
                        on_cycle.push((file, position));
                    }
                }
            }
            let &(file, position) = pick_option(rng, &on_cycle)?;
            self.files[file].program.statements.remove(position);
            return Some(self.edit(FileId(file)));
        }

        let &(sourcing, target) = pick_option(rng, &graph.back_edges())?;
        let target_path = self.files[target].path.clone();
        let statements = &mut self.files[sourcing].program.statements;
        let index = leading_calls_end(statements);
        statements.insert(index, source(&target_path));
        Some(self.edit(FileId(sourcing)))
    }

    fn graph(&self) -> SourceGraph {
        let files: Vec<(Owner, &str, &Program)> = self
            .files
            .iter()
            .map(|file| (self.owner, file.path.as_str(), &file.program))
            .collect();
        SourceGraph::new(&files)
    }

    /// Position of the first top-level statement in `sourcing` that sources
    /// `target`.
    fn edge_position(&self, sourcing: usize, target: usize) -> Option<usize> {
        let target_path = self.files[target].path.as_str();
        self.files[sourcing]
            .program
            .statements
            .iter()
            .position(|stmt| source_file_target(stmt) == Some(target_path))
    }

    fn file_named(&self, path: Option<&str>) -> Option<usize> {
        let path = path?;
        self.files.iter().position(|file| file.path == path)
    }

    fn edit_depends(&mut self, rng: &mut StdRng) -> Option<Op> {
        let edit = random_depends_edit(
            rng,
            &self.installed,
            &self.packages,
            &self.depends,
            &self.attached,
        )?;
        edit.apply(&mut self.depends);
        Some(Op::Depends(edit))
    }

    /// Toggles Shiny loading for `app.R` and its `R/` siblings.
    fn toggle_shiny_marker(&mut self) -> Op {
        let file = FileId(0);
        let statements = &mut self.files[file.0].program.statements;
        let existing = statements
            .iter()
            .position(|stmt| matches!(stmt, Stmt::Expr(Expr::Call { name }) if name == "shinyApp"));
        match existing {
            Some(position) => {
                statements.remove(position);
            },
            None => statements.push(call("shinyApp")),
        }
        self.edit(file)
    }

    /// Rewrites one top-level constant without changing any name, so name
    /// queries over the edited file can cut off early while value queries
    /// change. `None` when no file holds a constant.
    fn change_value(&mut self) -> Option<Op> {
        let candidates: Vec<(usize, usize)> = self
            .files
            .iter()
            .enumerate()
            .flat_map(|(file, draft)| {
                draft
                    .program
                    .statements
                    .iter()
                    .enumerate()
                    .filter(|(_, stmt)| has_constant(stmt))
                    .map(move |(position, _)| (file, position))
            })
            .collect();
        let &(file, position) = pick_option(&mut self.values, &candidates)?;
        change_value(
            &mut self.values,
            &mut self.files[file].program.statements[position],
        );
        Some(self.edit(FileId(file)))
    }

    /// Changes a binding without changing source edges or attached packages.
    fn touch(&mut self, file: FileId) -> Op {
        let prefix = format!("touch_{}_", file.0);
        let statements = &mut self.files[file.0].program.statements;
        let next = statements
            .iter()
            .filter(|stmt| matches!(stmt, Stmt::Bind { name, .. } if name.starts_with(&prefix)))
            .count();
        let touch = Stmt::bind(&format!("{prefix}{next}"), random_value(&mut self.values));
        match statements.iter().position(|stmt| {
            matches!(stmt, Stmt::Bind {
                value: Expr::Function { .. },
                ..
            })
        }) {
            Some(index) => statements.insert(index, touch),
            None => statements.push(touch),
        }
        self.edit(file)
    }

    fn edit(&self, file: FileId) -> Op {
        Op::Edit(Edit {
            file,
            program: self.files[file.0].program.clone(),
        })
    }
}

/// Makes the binding of the file that the draft's one `source()` edge
/// targets read itself through the sourcing file, as a cycle of values rather
/// than of `source()` calls. The sourcing file binds its value to the sourced
/// file's binding after `sources_before` of its calls, and the sourced file
/// binds its value to the sourcing file's binding, which it reads at the
/// calls that follow. The sourcing file's read reaches the sourced file's
/// binding through an earlier call ([`Motif::DoubleSource`], 1) or through a
/// loader that runs the sourced file first ([`Motif::ValueCycle`], 0). The
/// type layer converges such a cycle as a fixpoint of
/// `infer_definition_types()`, `source_call_place()` and, through a loader,
/// `end_of_file_place()`.
///
/// Both files drop their value statements, which could rebind a name to a
/// constant after its binding and so cut the cycle.
fn close_value_cycle(parts: &mut [FileParts], sources_before: usize) {
    let Some(sourcing) = parts.iter().position(|part| !part.sources.is_empty()) else {
        panic!("harness bug: a value cycle draft has no `source()` edge");
    };
    let target = parts[sourcing].sources[0].target.0;
    parts[sourcing].value = Expr::Ident(binding_name(target));
    parts[sourcing].revalue = None;
    parts[sourcing].sources_before_binding = Some(sources_before);
    parts[target].value = Expr::Ident(binding_name(sourcing));
    parts[target].revalue = None;
}

/// An edit can affect files through attach calls, sourced files, or package
/// dependencies. Sampling files avoids duplicating dependency resolution,
/// but does not guarantee that the query observes the edit.
fn query_after_depends_edit(rng: &mut StdRng, shape: &Shape) -> Op {
    if !rng.random_bool(OBSERVE_EDIT_ODDS) {
        return Op::Query(random_query(rng, shape));
    }
    let file = FileId(rng.random_range(0..shape.files));
    Op::Query(Query::VisibleNamesAt(file, Site::Eof))
}

fn leading_calls_end(statements: &[Stmt]) -> usize {
    statements
        .iter()
        .position(|stmt| matches!(stmt, Stmt::Bind { .. }))
        .unwrap_or(statements.len())
}

impl FileParts {
    fn new(path: String) -> Self {
        FileParts {
            path,
            attaches: Vec::new(),
            sources: Vec::new(),
            shadow: None,
            deferred: None,
            local_export: None,
            shiny_entry_marker: None,
            value: Expr::Num(1),
            revalue: None,
            sources_before_binding: None,
        }
    }

    fn to_draft(&self, index: usize, paths: &[String]) -> FileDraft {
        let mut statements = Vec::new();

        if let Some(name) = self.shadow {
            statements.push(shadow(name));
        }
        for package in &self.attaches {
            statements.push(library(package));
        }
        let split = self
            .sources_before_binding
            .map_or(self.sources.len(), |count| count.min(self.sources.len()));
        let sources: Vec<Stmt> = self
            .sources
            .iter()
            .map(|edge| {
                let target = &paths[edge.target.0];
                if edge.qualified {
                    qualified_source(target)
                } else {
                    source(target)
                }
            })
            .collect();
        statements.extend(sources[..split].iter().cloned());
        statements.push(Stmt::bind(&binding_name(index), self.value.clone()));
        statements.extend(self.revalue.clone());
        statements.extend(sources[split..].iter().cloned());
        if let Some(name) = &self.local_export {
            statements.push(function_def(name, vec![]));
        }
        if let Some(name) = &self.deferred {
            statements.push(function_def("read", vec![Stmt::use_of(name)]));
        }
        if let Some(marker) = self.shiny_entry_marker {
            statements.push(call(marker));
        }

        FileDraft {
            path: self.path.clone(),
            program: Program { statements },
        }
    }
}

/// A testthat draft keeps its first file in `R/` for package collation, then
/// alternates helpers and tests. testthat loads all helpers before each test,
/// exercising the support prefix that `CollationView` narrows.
fn layout_path(
    layout: FileLayout,
    owner: Owner,
    shape: ShinyShape,
    testthat: TestthatShape,
    index: usize,
) -> String {
    match (layout, index) {
        (FileLayout::Plain, _) | (FileLayout::Testthat, 0) => file_path(owner, index),
        (FileLayout::Testthat, _) => testthat_path(testthat, index),
        (FileLayout::Shiny, _) => shiny_path(shape, index),
    }
}

/// Reserve each shape's distinguishing file and a non-support test file, then
/// use the regular alternation for later files to preserve variation.
fn testthat_path(shape: TestthatShape, index: usize) -> String {
    let name = (b'a' + index as u8) as char;
    match (shape, index) {
        (TestthatShape::SetupInterleaved, 1) => format!("tests/testthat/helper-{name}.R"),
        (TestthatShape::SetupInterleaved, 2) => format!("tests/testthat/setup-{name}.R"),
        (TestthatShape::SetupInterleaved, 3) => format!("tests/testthat/test-{name}.R"),
        (TestthatShape::TeardownExcluded, 1) => format!("tests/testthat/teardown-{name}.R"),
        (TestthatShape::NestedNonTestthatFile, 1) => format!("tests/testthat/sub/{name}.R"),
        (_, index) if index % 2 == 1 => format!("tests/testthat/helper-{name}.R"),
        _ => format!("tests/testthat/test-{name}.R"),
    }
}

/// `PackageInstApp` is package-owned but its `inst/app/` files are script-placed,
/// allowing `load_context()` to reach Shiny after package classification.
/// Every other shape uses `Owner::Script`, so `owner` is unnecessary.
fn shiny_path(shape: ShinyShape, index: usize) -> String {
    let name = (b'a' + index as u8) as char;
    let prefix = match shape {
        ShinyShape::PackageInstApp => "inst/app/",
        ShinyShape::AppEntry |
        ShinyShape::DisabledAutoload |
        ShinyShape::UiServerPair |
        ShinyShape::NestedAppFile => "",
    };
    match (shape, index) {
        (ShinyShape::UiServerPair, 0) => format!("{prefix}ui.R"),
        (ShinyShape::UiServerPair, 1) => format!("{prefix}server.R"),
        (_, 0) => format!("{prefix}app.R"),
        (_, 1) => format!("{prefix}global.R"),
        (ShinyShape::DisabledAutoload, 2) => format!("{prefix}R/_disable_autoload.R"),
        (ShinyShape::NestedAppFile, 2) => format!("{prefix}R/app.R"),
        _ => format!("{prefix}R/{name}.R"),
    }
}

/// Places later files in a subdirectory so shallow and recursive walks differ.
/// Deriving paths from `index` lets `add_file()` probe for an unused path.
///
/// Nested package files use `inst/`, because R loads only direct `R/` children.
/// [`classify_in_package()`] skips nested `R/` files, while directory walks can
/// still reach `inst/` scripts.
///
/// [`classify_in_package()`]: crate::classify_in_package
pub(super) fn file_path(owner: Owner, index: usize) -> String {
    let name = (b'a' + index as u8) as char;
    match owner {
        Owner::Script if index >= NESTED_FROM => format!("{NESTED_DIR}/{name}.R"),
        Owner::Script => format!("{name}.R"),
        Owner::Package(_) if index >= NESTED_FROM => format!("inst/{NESTED_DIR}/{name}.R"),
        Owner::Package(_) => format!("R/{name}.R"),
    }
}

fn attachable(rng: &mut StdRng, installed: &[String]) -> String {
    let candidates: Vec<&String> = installed.iter().filter(|name| *name != "base").collect();
    if candidates.is_empty() || rng.random_bool(0.15) {
        return UNINSTALLED.to_string();
    }
    (*pick(rng, &candidates)).clone()
}

fn pick<'items, T>(rng: &mut StdRng, items: &'items [T]) -> &'items T {
    &items[rng.random_range(0..items.len())]
}

fn pick_option<'items, T>(rng: &mut StdRng, items: &'items [T]) -> Option<&'items T> {
    if items.is_empty() {
        return None;
    }
    Some(&items[rng.random_range(0..items.len())])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz::choose::observed_file;
    use crate::fuzz::traversal::programs;

    #[test]
    fn test_seed_corpus_observes_source_motifs() {
        for motif in ACYCLIC_MOTIFS.into_iter().chain(CYCLIC_MOTIFS) {
            for files in motif.min_files()..=MAX_FILES {
                let edges = motif.edges(files);
                if !matches!(motif, Motif::Isolated) {
                    assert!(edges.iter().any(|&(from, _)| from == 0));
                }
                let graph = SourceGraph::from_edges(files, &edges);
                assert_eq!(graph.is_cyclic(), motif.is_cyclic());
            }
        }

        for seed in 0..6 {
            let corpus = seed_corpus(seed);
            let mut start = 0;
            for index in 0..=MOTIFS_PER_SEED + 1 {
                let loader_cycle = index == MOTIFS_PER_SEED;
                let value_cycle = index == MOTIFS_PER_SEED + 1;
                let scenario = &corpus[start + 2];
                let programs: Vec<&Program> = scenario
                    .initial
                    .files
                    .iter()
                    .map(|file| &file.program)
                    .collect();
                assert_eq!(
                    observed_file(&scenario.cold_entry, &programs),
                    Some(FileId(0))
                );
                assert_eq!(
                    SourceGraph::of_spec(&scenario.initial).is_cyclic(),
                    CYCLIC_POSITIONS.contains(&index) || loader_cycle
                );
                start += 4 +
                    usize::from(!value_cycle && package_layer(seed, index) != PackageLayer::Bare) +
                    usize::from(loader_cycle);
            }
            assert_eq!(start, corpus.len());
        }
    }

    /// Cycle recovery coverage rests on the per-seed rotation, so every seed
    /// must keep a cyclic `source()` graph, a re-export cycle, and a cold
    /// entry into that cycle.
    #[test]
    fn test_every_seed_has_a_cyclic_source_scenario_and_a_reexport_cycle() {
        for seed in 0..50 {
            let corpus = seed_corpus(seed);
            assert!(corpus
                .iter()
                .any(|scenario| SourceGraph::of_spec(&scenario.initial).is_cyclic()));
            assert!(corpus.iter().any(|scenario| {
                let packages = &scenario.initial.packages;
                let Query::PackageResolve(entry, ..) = &scenario.cold_entry else {
                    return false;
                };
                let entered = &packages[entry.0];
                entered.reexports.iter().any(|reexport| {
                    packages.iter().any(|other| {
                        other.name == reexport.from &&
                            other.reexports.iter().any(|back| back.from == entered.name)
                    })
                })
            }));
        }
        for position in CYCLIC_POSITIONS {
            let mut cyclic: Vec<Motif> = (0..CYCLIC_MOTIFS.len() as u64)
                .map(|seed| motifs(seed)[position])
                .collect();
            cyclic.sort_by_key(|motif| *motif as usize);
            assert_eq!(cyclic, CYCLIC_MOTIFS.to_vec());
        }
    }

    /// A history that removes a re-export edge removes one of the cycle its
    /// cold entry's group reads, between two reads of the cycle, as its last
    /// operations. Some seed corpora hold such a history.
    #[test]
    fn test_reexport_cycle_histories_remove_an_edge_between_two_reads() {
        let mut removals = 0;
        for seed in 0..10 {
            for scenario in seed_corpus(seed) {
                let Some(position) = scenario
                    .ops
                    .iter()
                    .position(|op| matches!(op, Op::RemoveReexport(_)))
                else {
                    continue;
                };
                removals += 1;
                let [Op::Query(before), Op::RemoveReexport(removal), Op::Query(after)] =
                    &scenario.ops[position - 1..]
                else {
                    panic!("unexpected history:\n{}", scenario.render());
                };
                let Query::PackageResolve(entry, name, _) = before else {
                    panic!("unexpected reader:\n{}", scenario.render());
                };
                assert_eq!(before, after);
                assert_eq!(&removal.name, name);
                let packages = &scenario.initial.packages;
                let removed = &packages[removal.package.0];
                let Some(reexport) = removed
                    .reexports
                    .iter()
                    .find(|reexport| reexport.name == *name)
                else {
                    panic!("the removed edge is absent:\n{}", scenario.render());
                };
                // The edge goes from one cycle library to the other, which
                // re-exports the name back, and the reader enters at one of
                // them.
                let Some(other) = packages
                    .iter()
                    .position(|package| package.name == reexport.from)
                else {
                    panic!("the removed edge dangles:\n{}", scenario.render());
                };
                assert!(packages[other]
                    .reexports
                    .iter()
                    .any(|back| back.name == *name && back.from == removed.name));
                assert!([removal.package.0, other].contains(&entry.0));
            }
        }
        assert!(removals > 0);
    }

    #[test]
    fn test_toggle_edge_never_closes_a_cycle_in_an_acyclic_draft() {
        for seed in 0..20 {
            let mut rng = StdRng::seed_from_u64(seed);
            for (index, motif) in motifs(seed).into_iter().enumerate() {
                if motif.is_cyclic() {
                    continue;
                }
                let layer = package_layer(seed, index);
                let mut draft = Draft::new(
                    motif,
                    layer,
                    file_layout(seed, index, layer),
                    shiny_shape(seed, index),
                    testthat_shape(seed, index),
                    &mut rng,
                    value_rng(seed, index),
                );
                assert!(!draft.graph().is_cyclic());
                for _ in 0..50 {
                    draft.toggle_edge(&mut rng);
                    assert!(!draft.graph().is_cyclic());
                }
            }
        }
    }

    #[test]
    fn test_cycle_edit_closes_a_cycle_then_breaks_it() {
        let mut rng = StdRng::seed_from_u64(0);
        for seed in 0..20 {
            let layer = package_layer(seed, 1);
            let mut draft = Draft::new(
                Motif::Chain,
                layer,
                file_layout(seed, 1, layer),
                shiny_shape(seed, 1),
                testthat_shape(seed, 1),
                &mut rng,
                value_rng(seed, 1),
            );
            assert!(draft.cycle_edit(&mut rng).is_some());
            assert!(draft.graph().is_cyclic());

            // A closed cycle can run along several paths, and each break
            // removes one edge, so it takes as many breaks as edge-disjoint
            // paths.
            let mut breaks = 0;
            while draft.graph().is_cyclic() {
                assert!(draft.cycle_edit(&mut rng).is_some());
                breaks += 1;
                assert!(breaks <= MAX_FILES * MAX_FILES);
            }
        }
    }

    /// Generated scenarios bypass `Runner::check()` validation. Scan beyond
    /// the six canonical seeds because they do not cover every history length
    /// that could exceed `MAX_OPS` and fail artifact replay.
    #[test]
    fn test_seed_corpus_scenarios_stay_within_acceptance_limits() {
        for seed in 0..500 {
            for scenario in seed_corpus(seed) {
                if let Err(err) = scenario.validate() {
                    panic!(
                        "seed {seed} variant {} failed validation: {err}",
                        scenario.variant
                    );
                }
            }
        }
    }

    /// Every seed corpus ends with the value cycle's scenarios, whose `app.R`
    /// reads the `R/` file's binding before sourcing it and whose `R/` file
    /// reads `app.R`'s.
    #[test]
    fn test_every_seed_ends_with_a_value_cycle() {
        for seed in 0..20 {
            let corpus = seed_corpus(seed);
            let Some(last) = corpus.last() else {
                panic!("seed {seed} has an empty corpus");
            };
            let text = |index: usize| last.initial.files[index].program.render().text;
            assert_eq!(last.initial.files[0].path, "app.R");
            assert_eq!(last.initial.files[2].path, "R/c.R");
            let binding = text(0).find("val_0 <- val_2\n");
            let call = text(0).find("source(\"R/c.R\")\n");
            assert!(binding.is_some_and(|binding| call.is_some_and(|call| binding < call)));
            assert!(text(2).contains("val_2 <- val_0\n"));
            assert!(!SourceGraph::of_spec(&last.initial).is_cyclic());
        }
    }

    /// Every value form reaches the seed corpus of the campaign's seeds, and
    /// some history rewrites a value without renaming anything.
    #[test]
    fn test_seed_corpora_hold_every_value_form() {
        let mut forms: Vec<&str> = Vec::new();
        let mut value_edits = 0;
        for seed in 0..6 {
            for scenario in seed_corpus(seed) {
                for program in programs(&scenario) {
                    let text = program.render().text;
                    for (form, marker) in [
                        ("string", "\""),
                        ("logical", "TRUE"),
                        ("NA", "NA"),
                        ("c()", "c("),
                        ("index", "[1] <-"),
                        ("names", "names("),
                        ("if", "if ("),
                        ("for", "for ("),
                        ("while", "while ("),
                    ] {
                        if text.contains(marker) && !forms.contains(&form) {
                            forms.push(form);
                        }
                    }
                }
                let mut previous: Vec<String> = scenario
                    .initial
                    .files
                    .iter()
                    .map(|file| file.program.render().text)
                    .collect();
                for op in &scenario.ops {
                    let Op::Edit(edit) = op else {
                        continue;
                    };
                    let text = edit.program.render().text;
                    let before = &previous[edit.file.0];
                    if text != *before && text.lines().count() == before.lines().count() {
                        value_edits += 1;
                    }
                    previous[edit.file.0] = text;
                }
            }
        }
        forms.sort();
        assert_eq!(forms, [
            "NA", "c()", "for", "if", "index", "logical", "names", "string", "while"
        ]);
        assert!(value_edits > 0);
    }
}
