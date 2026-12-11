//! Compares type answers of an edited database against a fresh one at every
//! checkpoint of `oak_db`'s fuzz scenarios: the generated seed corpora, their
//! mutated descendants and the named corpus cases.
//!
//! The answers are display strings, so the two databases' Salsa ids never
//! enter the comparison. `oak_db::fuzz::probe` skips a checkpoint by the
//! semantic oracle's rule when an `oak_db` cycle fallback may be read. The
//! cycles of this crate's three fixpoint queries (`infer_definition_types()`,
//! `end_of_file_place()` and `source_call_place()`) skip nothing: a converged
//! fixpoint must depend only on the workspace, not on what the database
//! memoized before, so checkpoints are compared during those cycles too.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::mem;
use std::ops::ControlFlow;
use std::ops::Range;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use oak_db::fuzz::probe;
use oak_db::fuzz::probe::Checkpoint;
use oak_db::fuzz::probe::EventCallback;
use oak_db::fuzz::probe::Mutator;
use oak_db::fuzz::probe::Probe;
use oak_db::fuzz::probe::Scenario;
use oak_db::fuzz::probe::Side;
use oak_db::fuzz::probe::Verdict;
use oak_db::fuzz::probe::WorldView;
use oak_db::fuzz::Runner;
use oak_db::Db;
use oak_db::Name;
use oak_semantic::effects::fuzz::EffectRecipe;
use oak_semantic::fuzz::Block;
use oak_semantic::fuzz::Expr;
use oak_semantic::fuzz::Stmt;
use oak_semantic::semantic_index::SourceRank;
use salsa::EventKind;

use crate::place::Definedness;
use crate::place::Place;
use crate::place_load::end_of_file_place;
use crate::place_load::source_call_place;
use crate::SemanticModel;

const SEEDS: Range<u64> = 0..4;

const MUTATIONS_PER_SEED: usize = 40;

/// Prints the comparisons by fixpoint cycle state and the cycles converged
/// per fixpoint query.
#[test]
fn test_types_agree_with_a_fresh_database() {
    let runner = Runner::open();
    let mut probe = TypeProbe::default();

    for (_, scenario) in probe::named_scenarios() {
        check(&runner, &mut probe, &scenario);
    }
    for seed in SEEDS {
        let mut corpus = probe::seed_corpus(seed);
        for scenario in &corpus {
            check(&runner, &mut probe, scenario);
        }
        let mut mutator = Mutator::new(seed);
        for round in 0..MUTATIONS_PER_SEED {
            let entry = round % corpus.len();
            if !mutator.mutate(&mut corpus[entry]) {
                continue;
            }
            check(&runner, &mut probe, &corpus[entry]);
        }
    }

    let summary = probe.summary();
    eprintln!("{}", summary.render());
    assert!(summary.agreed_without_cycle > 0);
    // An `oak_db` recovery on the fresh side alone means the edited database
    // missed a cycle that a fresh one sees, which signals a stale dependency.
    assert_eq!(summary.skipped_fresh, 0);
}

/// Panics with the scenario on a divergence or a panic.
fn check(runner: &Runner, probe: &mut TypeProbe, scenario: &Scenario) {
    probe.summary.scenarios += 1;
    let outcome = probe::check(runner, scenario, probe);
    if let Some(finding) = probe.finding.take() {
        panic!(
            "type answers diverge from a fresh database at {}\n{}\n{}",
            finding.checkpoint.render(),
            finding.render(),
            probe::describe(scenario),
        );
    }
    if let Err(panic) = outcome {
        panic!("panicked while probing types\n{panic}");
    }
}

#[derive(Default)]
struct TypeProbe {
    historical: Arc<Mutex<Fixpoints>>,
    fresh: Arc<Mutex<Fixpoints>>,
    summary: Summary,
    finding: Option<Finding>,
}

/// The Salsa debug names of this crate's fixpoint queries.
const FIXPOINT_QUERIES: [&str; 3] = [
    "infer_definition_types",
    "end_of_file_place",
    "source_call_place",
];

/// Cycles Salsa reports for one database, by the query of the cycle head:
/// `DidFinalizeCycle` once per converged cycle, and `WillIterateCycle` once
/// per extra iteration.
///
/// Salsa runs `oak_db`'s `cycle_result` handlers through the same cycle
/// machinery, so their heads report these events too. They are counted apart,
/// since their fallbacks are what `oak_db`'s recovery log tracks.
#[derive(Default)]
struct Fixpoints {
    finalized: BTreeMap<String, usize>,
    iterations: BTreeMap<String, usize>,
    oak_db_finalized: BTreeMap<String, usize>,
}

impl Fixpoints {
    fn total(&self) -> usize {
        self.finalized.values().sum()
    }

    fn record(&mut self, event: &salsa::Event) {
        let (database_key, finalized) = match event.kind {
            EventKind::DidFinalizeCycle { database_key, .. } => (database_key, true),
            EventKind::WillIterateCycle { database_key, .. } => (database_key, false),
            _ => return,
        };
        let Some(key) = salsa::with_attached_database(|_| format!("{database_key:?}")) else {
            panic!("Salsa reported a cycle event without an attached database");
        };
        let query = match key.split_once('(') {
            Some((query, _)) => query.to_string(),
            None => key,
        };
        let counts = match (FIXPOINT_QUERIES.contains(&query.as_str()), finalized) {
            (true, true) => &mut self.finalized,
            (true, false) => &mut self.iterations,
            (false, true) => &mut self.oak_db_finalized,
            (false, false) => return,
        };
        *counts.entry(query).or_default() += 1;
    }

    fn add(&mut self, other: Fixpoints) {
        let Fixpoints {
            finalized,
            iterations,
            oak_db_finalized,
        } = other;
        for (totals, counts) in [
            (&mut self.finalized, finalized),
            (&mut self.iterations, iterations),
            (&mut self.oak_db_finalized, oak_db_finalized),
        ] {
            for (query, count) in counts {
                *totals.entry(query).or_default() += count;
            }
        }
    }
}

#[derive(Default)]
struct Summary {
    scenarios: usize,
    checkpoints: usize,
    /// Compared checkpoints whose fresh probe converged a fixpoint cycle,
    /// which a fresh database does exactly when the checkpoint's workspace
    /// has one in the probed closure.
    agreed_during_cycle: usize,
    /// Compared checkpoints without a cycle in the fresh probe, after the
    /// historical database converged one earlier in the scenario.
    agreed_after_cycle: usize,
    agreed_without_cycle: usize,
    skipped_historical: usize,
    skipped_fresh: usize,
    historical: Fixpoints,
    fresh: Fixpoints,
}

impl Summary {
    fn render(&self) -> String {
        let compared =
            self.agreed_during_cycle + self.agreed_after_cycle + self.agreed_without_cycle;
        let mut out = format!(
            "scenarios: {}, checkpoints: {}, compared: {compared} (during a fixpoint cycle {}, after one {}, without {}), skipped: historical fallback {}, fresh recovery {}\n",
            self.scenarios,
            self.checkpoints,
            self.agreed_during_cycle,
            self.agreed_after_cycle,
            self.agreed_without_cycle,
            self.skipped_historical,
            self.skipped_fresh,
        );
        for (side, fixpoints) in [("historical", &self.historical), ("fresh", &self.fresh)] {
            out.push_str(&format!(
                "{side} fixpoint cycles by head: {:?}, extra iterations: {:?}, oak_db cycle heads: {:?}\n",
                fixpoints.finalized, fixpoints.iterations, fixpoints.oak_db_finalized
            ));
        }
        out
    }
}

struct Finding {
    checkpoint: Checkpoint,
    historical: Vec<String>,
    fresh: Vec<String>,
}

impl Finding {
    /// The answers only one side gave.
    fn render(&self) -> String {
        let mut out = String::new();
        for line in self
            .historical
            .iter()
            .filter(|line| !self.fresh.contains(line))
        {
            out.push_str(&format!("  historical: {line}\n"));
        }
        for line in self
            .fresh
            .iter()
            .filter(|line| !self.historical.contains(line))
        {
            out.push_str(&format!("  fresh:      {line}\n"));
        }
        out
    }
}

impl TypeProbe {
    fn summary(&mut self) -> &Summary {
        self.flush(Side::Historical);
        self.flush(Side::Fresh);
        &self.summary
    }

    /// Adds the cycles counted since `side`'s last database was created to the
    /// summary, and starts counting afresh for the next one.
    fn flush(&mut self, side: Side) -> Arc<Mutex<Fixpoints>> {
        let (current, total) = match side {
            Side::Historical => (&self.historical, &mut self.summary.historical),
            Side::Fresh => (&self.fresh, &mut self.summary.fresh),
        };
        total.add(mem::take(&mut *lock(current)));
        Arc::clone(current)
    }
}

impl Probe for TypeProbe {
    type Answer = Vec<String>;

    /// Counting restarts with each database, so the historical count covers
    /// the scenario so far and the fresh count covers the checkpoint.
    fn event_callback(&mut self, side: Side) -> Option<EventCallback> {
        let fixpoints = self.flush(side);
        Some(Box::new(move |event| lock(&fixpoints).record(&event)))
    }

    fn probe(&mut self, _side: Side, db: &dyn Db, world: &WorldView<'_>) -> Vec<String> {
        let files = world.files();
        let names: BTreeSet<String> = files
            .iter()
            .flat_map(|file| names_in(&file.program().statements))
            .collect();

        let mut answers = Vec::new();
        for file in &files {
            let path = file.path();
            let model = SemanticModel::new(db, file.file());
            for (site, offset) in file.sites().into_iter().enumerate() {
                let ty = model.type_at(offset).map(|ty| ty.display(db).to_string());
                answers.push(format!("{path} site {site} at {offset:?}: {ty:?}"));
            }
            for (name, offset) in file.lazy_uses() {
                let ty = model.type_at(offset).map(|ty| ty.display(db).to_string());
                answers.push(format!("{path} lazy {name} at {offset:?}: {ty:?}"));
            }

            // An upper bound on the file's load-time `source()` calls, since
            // every provider's name contains `source`. A rank past the last
            // call answers `Undefined` on both sides.
            let ranks = file.program().render().text.matches("source").count() as u32;
            for name in &names {
                let interned = Name::new(db, name.as_str());
                let place = end_of_file_place(db, file.file(), interned);
                answers.push(format!(
                    "{path} end of file {name}: {}",
                    render_place(db, place)
                ));
                for rank in 0..ranks {
                    let place =
                        source_call_place(db, file.file(), SourceRank::from(rank), interned);
                    answers.push(format!(
                        "{path} source call {rank} {name}: {}",
                        render_place(db, place)
                    ));
                }
            }
        }
        answers
    }

    fn concluded(
        &mut self,
        checkpoint: Checkpoint,
        verdict: Verdict<Vec<String>>,
    ) -> ControlFlow<()> {
        self.summary.checkpoints += 1;
        match verdict {
            Verdict::Agreed => {
                if lock(&self.fresh).total() > 0 {
                    self.summary.agreed_during_cycle += 1;
                } else if lock(&self.historical).total() > 0 {
                    self.summary.agreed_after_cycle += 1;
                } else {
                    self.summary.agreed_without_cycle += 1;
                }
                ControlFlow::Continue(())
            },
            Verdict::SkippedHistorical => {
                self.summary.skipped_historical += 1;
                ControlFlow::Continue(())
            },
            Verdict::SkippedFresh => {
                self.summary.skipped_fresh += 1;
                ControlFlow::Continue(())
            },
            Verdict::Differed { historical, fresh } => {
                self.finding = Some(Finding {
                    checkpoint,
                    historical,
                    fresh,
                });
                ControlFlow::Break(())
            },
        }
    }
}

fn render_place(db: &dyn Db, place: Place<'_>) -> String {
    match place {
        Place::Undefined => "undefined".to_string(),
        Place::Defined { ty, definedness } => {
            let definedness = match definedness {
                Definedness::AlwaysDefined => "always",
                Definedness::PossiblyUndefined => "possibly",
            };
            format!("{definedness} {}", ty.display(db))
        },
    }
}

/// Every name a block binds or reads, including in nested bodies.
fn names_in(block: &Block) -> Vec<String> {
    let mut names = Vec::new();
    for stmt in block {
        stmt_names(stmt, &mut names);
    }
    names
}

fn stmt_names(stmt: &Stmt, names: &mut Vec<String>) {
    match stmt {
        Stmt::Bind { name, value } => {
            names.push(name.clone());
            expr_names(value, names);
        },
        Stmt::Expr(expr) => expr_names(expr, names),
        Stmt::Effect { recipe, .. } => match recipe {
            EffectRecipe::Assign { name, value } | EffectRecipe::Rebind { name, value, .. } => {
                names.push(name.clone());
                expr_names(value, names);
            },
            EffectRecipe::Eval { body, .. } |
            EffectRecipe::Quote { body } |
            EffectRecipe::QuoteHoles { body } |
            EffectRecipe::Substitute { body } => names.extend(names_in(body)),
            EffectRecipe::Source { .. } | EffectRecipe::Attach { .. } => {},
        },
        Stmt::Replace { target, value, .. } => {
            names.push(target.clone());
            expr_names(value, names);
        },
        Stmt::If {
            condition,
            then,
            otherwise,
        } => {
            expr_names(condition, names);
            names.extend(names_in(then));
            names.extend(names_in(otherwise));
        },
    }
}

fn expr_names(expr: &Expr, names: &mut Vec<String>) {
    match expr {
        Expr::Ident(name) => names.push(name.clone()),
        Expr::Apply { args, .. } => {
            for arg in args {
                expr_names(arg, names);
            }
        },
        Expr::Function { body } | Expr::Hole(body) => names.extend(names_in(body)),
        Expr::Num(_) | Expr::Null | Expr::Str(_) | Expr::Logical(_) | Expr::Call { .. } => {},
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
