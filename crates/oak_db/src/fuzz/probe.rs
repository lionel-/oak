//! Compares readers from crates above `oak_db`, such as `oak_types`, between
//! an edited database and a fresh one, over the fuzz scenarios.
//!
//! Scenarios come from the generated seed corpora ([`seed_corpus()`]), their
//! mutated descendants ([`Mutator`]) and the named corpus cases
//! ([`named_scenarios()`]). [`check()`] runs a scenario on one historical
//! database. After the cold entry and after every operation, it hands that
//! database to [`Probe::probe()`], then probes a database materialized afresh
//! from the checkpoint's workspace, and passes the outcome to
//! [`Probe::concluded()`].
//!
//! A checkpoint is skipped by the semantic oracle's rule (`Ledger` in
//! `oracle/compare.rs`): when the historical probe may read an `oak_db` cycle
//! fallback, or when an `oak_db` cycle handler fires during the fresh probe.
//! Recovery that does not log to `crate::recovery`, such as Salsa fixpoint
//! iteration, never skips a checkpoint.
//!
//! The probe runs at checkpoints the scenario doesn't schedule, so it warms
//! the historical database between operations. Keep these runs apart from the
//! semantic oracle's, whose cold entry must be Salsa's first query.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use biome_rowan::TextSize;
use mutatis::Session;
use oak_semantic::effects::fuzz::EffectRecipe;
use oak_semantic::fuzz::Block;
use oak_semantic::fuzz::Expr;
use oak_semantic::fuzz::LoopForm;
use oak_semantic::fuzz::Program;
use oak_semantic::fuzz::Stmt;
use oak_semantic::fuzz::LOOP_VARIABLE;
use oak_semantic::semantic_index::SemanticCall;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::SourceRank;
use salsa::plumbing::current_revision;

use crate::fuzz::artifact::Artifact;
use crate::fuzz::corpus;
use crate::fuzz::generate;
use crate::fuzz::mutate::ProbeMutator;
use crate::fuzz::oracle::compare::Ledger;
use crate::fuzz::panics::catch_quietly;
pub use crate::fuzz::run::Checkpoint;
pub use crate::fuzz::run::EventCallback;
use crate::fuzz::run::Unobserved;
use crate::fuzz::run::World;
pub use crate::fuzz::scenario::Scenario;
use crate::fuzz::scenario::Site;
use crate::fuzz::spec::FileId;
use crate::fuzz::Runner;
use crate::recovery;
use crate::Db;
use crate::File;

/// The generated seed corpus for `seed`.
pub fn seed_corpus(seed: u64) -> Vec<Scenario> {
    generate::seed_corpus(seed)
}

/// Every named corpus case, with its name.
pub fn named_scenarios() -> Vec<(&'static str, Scenario)> {
    corpus::cases()
        .into_iter()
        .map(|case| (case.name, case.scenario))
        .collect()
}

/// The scenario's header and rendered workspace and operations, for a failure
/// message.
pub fn describe(scenario: &Scenario) -> String {
    format!("{}\n{}", scenario.header(), scenario.render())
}

/// Mutates scenarios into descendants, deterministically for a seed.
pub struct Mutator {
    session: Session,
}

impl Mutator {
    pub fn new(seed: u64) -> Mutator {
        Mutator {
            session: Session::new().seed(seed),
        }
    }

    /// Mutates `scenario` in place. Returns `false` when no mutation applies,
    /// leaving it unchanged.
    pub fn mutate(&mut self, scenario: &mut Scenario) -> bool {
        self.session
            .mutate_with(&mut ProbeMutator, scenario)
            .is_ok()
    }
}

/// Which database a probe runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The scenario's database, with every operation so far applied to it.
    Historical,
    /// A database materialized from the checkpoint's workspace, which has run
    /// nothing before the probe.
    Fresh,
}

/// The outcome of one checkpoint.
#[derive(Debug)]
pub enum Verdict<A> {
    Agreed,
    Differed {
        historical: A,
        fresh: A,
    },
    /// The historical probe may have read an `oak_db` cycle fallback.
    SkippedHistorical,
    /// An `oak_db` cycle handler fired during the fresh probe.
    SkippedFresh,
}

/// A reader to compare at every checkpoint.
pub trait Probe {
    type Answer: PartialEq;

    /// Receives every Salsa event of the database for `side`. Called as each
    /// database is created: once per scenario for [`Side::Historical`], and
    /// at each checkpoint that probes a fresh database for [`Side::Fresh`].
    fn event_callback(&mut self, _side: Side) -> Option<EventCallback> {
        None
    }

    /// Reads `db`, whose files and positions `world` maps. Runs on the
    /// historical database first, then on the fresh one unless the checkpoint
    /// is skipped.
    fn probe(&mut self, side: Side, db: &dyn Db, world: &WorldView<'_>) -> Self::Answer;

    /// `Break` ends the scenario.
    fn concluded(
        &mut self,
        checkpoint: Checkpoint,
        verdict: Verdict<Self::Answer>,
    ) -> ControlFlow<()>;
}

/// Runs `scenario`, probing at every checkpoint. Returns a panic's message and
/// location, from the scenario or from the probe, as an error.
pub fn check<P: Probe>(
    runner: &Runner,
    scenario: &Scenario,
    probe: &mut P,
) -> std::result::Result<(), String> {
    let artifact = runner.artifact();
    artifact.reset(describe(scenario));
    catch_quietly(|| run(scenario, artifact, probe)).map_err(|panic| {
        format!(
            "{}\n{panic}\n  artifact: {}",
            scenario.header(),
            runner.artifact_path().display()
        )
    })
}

fn run<P: Probe>(scenario: &Scenario, artifact: &Artifact, probe: &mut P) {
    recovery::reset();
    let mut ledger = Ledger::default();
    let callback = ledger.event_callback(probe.event_callback(Side::Historical));
    let mut world = World::materialize_with_events(&scenario.initial, callback);

    let checkpoint = Checkpoint::ColdEntry;
    artifact.entering(&format!(
        "{}: {}",
        checkpoint.render(),
        scenario.cold_entry.render()
    ));
    world.query(&scenario.cold_entry, &mut Unobserved);
    if compare(&world, &mut ledger, probe, checkpoint).is_break() {
        return;
    }

    for (index, op) in scenario.ops.iter().enumerate() {
        let checkpoint = Checkpoint::Op(index);
        artifact.entering(&format!("{}: {}", checkpoint.render(), op.render()));
        world.apply(op, &mut Unobserved);
        if compare(&world, &mut ledger, probe, checkpoint).is_break() {
            return;
        }
    }
}

/// The historical probe runs before the ledger is consulted, because its own
/// reads are what may validate a memoized fallback in this revision.
fn compare<P: Probe>(
    world: &World,
    ledger: &mut Ledger,
    probe: &mut P,
    checkpoint: Checkpoint,
) -> ControlFlow<()> {
    let historical = probe.probe(Side::Historical, world.db(), &WorldView { world });
    ledger.account_historical();
    if ledger.reads_fallback(current_revision(world.db())) {
        return probe.concluded(checkpoint, Verdict::SkippedHistorical);
    }

    let fresh_world = match probe.event_callback(Side::Fresh) {
        Some(callback) => World::materialize_with_events(world.spec(), callback),
        None => World::materialize(world.spec()),
    };
    let start = recovery::fired().len();
    let fresh = probe.probe(Side::Fresh, fresh_world.db(), &WorldView {
        world: &fresh_world,
    });
    let end = recovery::fired().len();
    if start < end {
        ledger.account_reference(&(start..end));
        return probe.concluded(checkpoint, Verdict::SkippedFresh);
    }

    let verdict = if historical == fresh {
        Verdict::Agreed
    } else {
        Verdict::Differed { historical, fresh }
    };
    probe.concluded(checkpoint, verdict)
}

/// The files of a probed database and the positions in their current text.
pub struct WorldView<'world> {
    world: &'world World,
}

impl<'world> WorldView<'world> {
    /// Every file of the workspace, in the scenario's order.
    pub fn files(&self) -> Vec<FileView<'world>> {
        let spec = self.world.spec();
        spec.ids()
            .map(|id| FileView {
                world: self.world,
                id,
                path: spec.absolute_path(id),
                program: &spec.file(id).program,
            })
            .collect()
    }

    /// Every name a file of the workspace binds or reads, including in nested
    /// bodies.
    pub fn names(&self) -> BTreeSet<String> {
        let spec = self.world.spec();
        let mut names = BTreeSet::new();
        for id in spec.ids() {
            block_names(&spec.file(id).program.statements, &mut names);
        }
        names
    }
}

/// One file of a probed database.
pub struct FileView<'world> {
    world: &'world World,
    id: FileId,
    path: String,
    program: &'world Program,
}

impl FileView<'_> {
    pub fn file(&self) -> File {
        self.world.file(self.id)
    }

    /// The file's path, the same on both sides.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The number of load-time `source()` operations that `db` records for
    /// the file (see [`source_operation_count()`]). One written call can
    /// represent several operations. The historical and fresh databases each
    /// supply their own count. A caller that answers per name at each rank
    /// sees a difference in counts as extra lines on one side, but only when
    /// the scenario has a name to probe.
    pub fn source_operation_count(&self, db: &dyn Db) -> u32 {
        source_operation_count(self.file().semantic_index(db))
    }

    /// The offsets of the scenario's query sites, in order: the first
    /// `source()` or `library()` callee, the last identifier, and the end of
    /// the file. A site the text lacks falls back to offset 0, as for a
    /// scheduled query.
    pub fn sites(&self) -> [TextSize; 3] {
        [Site::FirstCall, Site::LastIdentifier, Site::Eof]
            .map(|site| self.world.offset(self.id, site))
    }

    /// The offset of every lazy use, with its name, in source order (see
    /// [`oak_semantic::fuzz::LazyUse`]).
    pub fn lazy_uses(&self) -> Vec<(String, TextSize)> {
        self.program
            .render()
            .lazy_uses
            .into_iter()
            .map(|lazy_use| (lazy_use.name, TextSize::from(lazy_use.offset as u32)))
            .collect()
    }
}

/// The number of load-time `source()` operations in `index`. All targets of
/// a directory source share one rank. A call in a lazy scope has no rank.
///
/// The builder assigns consecutive ranks from zero and records at least one
/// `Source` call per operation. This function panics if the recorded ranks
/// have a gap, since the probe treats every rank below the count as valid.
pub fn source_operation_count(index: &SemanticIndex) -> u32 {
    let ranks: BTreeSet<SourceRank> = index
        .semantic_calls()
        .iter()
        .filter_map(SemanticCall::source_operation)
        .map(|operation| operation.rank)
        .collect();
    let count = ranks.len() as u32;
    let dense = ranks.into_iter().eq((0..count).map(SourceRank::from));
    if !dense {
        panic!("Source operation ranks have a gap");
    }
    count
}

fn block_names(block: &Block, names: &mut BTreeSet<String>) {
    for stmt in block {
        stmt_names(stmt, names);
    }
}

fn stmt_names(stmt: &Stmt, names: &mut BTreeSet<String>) {
    match stmt {
        Stmt::Bind { name, value } |
        Stmt::Replace {
            target: name,
            value,
            ..
        } => {
            names.insert(name.clone());
            expr_names(value, names);
        },
        Stmt::Expr(expr) => expr_names(expr, names),
        Stmt::Effect { recipe, .. } => match recipe {
            EffectRecipe::Assign { name, value } | EffectRecipe::Rebind { name, value, .. } => {
                names.insert(name.clone());
                expr_names(value, names);
            },
            EffectRecipe::Eval { body, .. } |
            EffectRecipe::Quote { body } |
            EffectRecipe::QuoteHoles { body } |
            EffectRecipe::Substitute { body } => block_names(body, names),
            EffectRecipe::Source { .. } | EffectRecipe::Attach { .. } => {},
        },
        Stmt::If {
            condition,
            then,
            otherwise,
        } => {
            expr_names(condition, names);
            block_names(then, names);
            block_names(otherwise, names);
        },
        Stmt::Loop { form, body } => {
            match form {
                LoopForm::For => {
                    names.insert(LOOP_VARIABLE.to_string());
                },
                LoopForm::While { condition } => expr_names(condition, names),
            }
            block_names(body, names);
        },
    }
}

fn expr_names(expr: &Expr, names: &mut BTreeSet<String>) {
    match expr {
        Expr::Ident(name) => {
            names.insert(name.clone());
        },
        Expr::Apply { args, .. } => {
            for arg in args {
                expr_names(arg, names);
            }
        },
        Expr::Function { body } | Expr::Hole(body) => block_names(body, names),
        Expr::Num(_) | Expr::Null | Expr::Str(_) | Expr::Logical(_) | Expr::Call { .. } => {},
    }
}
