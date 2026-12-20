//! Compares type answers of an edited database against a fresh one at every
//! checkpoint of `oak_db`'s fuzz scenarios: the generated seed corpora, their
//! mutated descendants and the named corpus cases.
//!
//! In each database, also check every grouped callee type against a direct
//! walk from its own use. Compare the results of these calls across edits
//! and fresh databases. Across databases compare display strings and
//! identify functions by path and scope ordinal, since different literals
//! can display the same header. Salsa ids never enter that comparison.
//! `oak_db::fuzz::probe` skips a checkpoint by the semantic oracle's rule
//! when an `oak_db` cycle fallback may be read. Cycles of this crate's
//! fixpoint queries (`infer_definition_types()`, `callee_type()`,
//! `end_of_file_place()` and `source_call_place()`) skip nothing: a converged
//! fixpoint must depend only on the workspace, not on what the database
//! memoized before, so checkpoints are compared during those cycles too.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::mem;
use std::ops::ControlFlow;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_db::fuzz::probe;
use oak_db::fuzz::probe::Checkpoint;
use oak_db::fuzz::probe::EventCallback;
use oak_db::fuzz::probe::FileView;
use oak_db::fuzz::probe::Mutator;
use oak_db::fuzz::probe::Probe;
use oak_db::fuzz::probe::Scenario;
use oak_db::fuzz::probe::Side;
use oak_db::fuzz::probe::Verdict;
use oak_db::fuzz::probe::WorldView;
use oak_db::fuzz::Runner;
use oak_db::stub_file;
use oak_db::Db;
use oak_db::File;
use oak_db::Name;
use oak_db::OakDatabase;
use oak_scan::DbScan;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::semantic_index::Use;
use oak_semantic::semantic_index::UseKind;
use salsa::EventKind;
use salsa::Setter;
use url::Url;

use super::fixtures::union;
use crate::infer::use_ids;
use crate::place::Definedness;
use crate::place::Place;
use crate::place_load::callee_type;
use crate::place_load::end_of_file_place;
use crate::place_load::place_load;
use crate::place_load::source_call_place;
use crate::place_load::SourcePoint;
use crate::Length;
use crate::Resolver;
use crate::SemanticModel;
use crate::Type;

const SEEDS: Range<u64> = 0..4;

const MUTATIONS_PER_SEED: usize = 40;

/// Every fixpoint query not in [`UNREACHABLE`] must converge a cycle on the
/// historical side, in the campaign and in every seed corpus. Prints the
/// comparisons by fixpoint cycle state and the cycles converged per fixpoint
/// query.
#[test]
fn test_types_agree_with_a_fresh_database() {
    let runner = Runner::open();
    let queries = FixpointQueries::load();
    let mut probe = TypeProbe::new(&queries);

    let mut fixtures = Vec::new();
    for (name, scenario) in probe::named_scenarios() {
        let before = probe.coverage();
        check(&runner, &mut probe, &scenario);
        if FIXPOINT_FIXTURES.contains(&name) {
            fixtures.push((name, probe.coverage().since(&before)));
        }
    }
    let mut seed_gaps = Vec::new();
    let mut descendants = FunctionCases::default();
    for seed in SEEDS {
        let mut corpus = probe::seed_corpus(seed);
        let before = probe.summary().historical.finalized.clone();
        for scenario in &corpus {
            check(&runner, &mut probe, scenario);
        }
        let converged = difference(&probe.summary().historical.finalized, &before);
        eprintln!("seed {seed} corpus, historical fixpoint cycles by head: {converged:?}");
        seed_gaps.push((seed, queries.gaps(&converged)));

        let mut mutator = Mutator::new(seed);
        for round in 0..MUTATIONS_PER_SEED {
            let entry = round % corpus.len();
            if !mutator.mutate(&mut corpus[entry]) {
                continue;
            }
            check(&runner, &mut probe, &corpus[entry]);
            descendants.add(&probe.scenario_functions);
        }
    }
    eprintln!("mutated descendants: {descendants:?}");
    assert!(descendants.aliases > 0);
    assert!(descendants.package_values > 0);
    assert!(descendants.with_scalar > 0);
    assert!(descendants.with_function > 0);
    assert!(descendants.shared_heads > 0);
    assert!(descendants.argument_fallbacks > 0);
    assert!(descendants.argument_lookups > 0);

    let summary = probe.summary();
    eprintln!("{}", summary.render());
    for (name, coverage) in &fixtures {
        eprintln!("{name}: {coverage:?}");
    }
    assert_eq!(
        fixtures.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        FIXPOINT_FIXTURES
    );
    for (name, coverage) in fixtures {
        let covered = coverage.during > 0 && coverage.after > 0 && !coverage.finalized.is_empty();
        assert_eq!((name, covered), (name, true));
    }
    assert_eq!(queries.gaps(&summary.historical.finalized), Gaps::default());
    for (seed, gaps) in seed_gaps {
        assert_eq!((seed, gaps), (seed, Gaps::default()));
    }
    assert!(summary.agreed_during_cycle > 0);
    assert!(summary.agreed_after_cycle > 0);
    assert!(summary.agreed_without_cycle > 0);
    assert_eq!(summary.agreed_by_fresh_offset[0], 0);
    assert!(summary.agreed_by_fresh_offset[1] > 0);
    assert!(summary.agreed_by_fresh_offset[2] > 0);
    // An `oak_db` recovery on the fresh side alone means the edited database
    // missed a cycle that a fresh one sees, which signals a stale dependency.
    assert_eq!(summary.skipped_fresh, 0);
}

/// The named corpus cases of `oak_db`'s `corpus/fixpoints.rs`, in corpus
/// order. Each must compare at least one checkpoint during its fixpoint cycle
/// and one after an edit breaks it, and converge a cycle on the historical
/// side, so a fixture that stops reaching its cycle fails even when the other
/// scenarios keep the campaign's totals up.
const FIXPOINT_FIXTURES: [&str; 4] = [
    "source_call_value_reaches_itself",
    "loop_definition_reaches_itself",
    "shiny_sibling_reads_reach_each_other",
    "shiny_global_reads_reach_each_other",
];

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

/// The counts of `after` beyond those of `before`, per query.
fn difference(
    after: &BTreeMap<String, usize>,
    before: &BTreeMap<String, usize>,
) -> BTreeMap<String, usize> {
    after
        .iter()
        .map(|(query, count)| {
            let earlier = before.get(query).copied().unwrap_or(0);
            (query.clone(), count - earlier)
        })
        .filter(|(_, count)| *count > 0)
        .collect()
}

/// Fixpoint queries the fuzz world cannot converge, with the reason. A listed
/// query that converges fails the campaign, so its entry must go once some
/// scenario reaches it.
const UNREACHABLE: [(&str, &str); 0] = [];

/// This crate's fixpoint queries: those of the cycle recovery section of
/// `oak_tidy::salsa_inventory()`, which lists every query with a `cycle_fn`
/// in this crate's source, so a fixpoint query added later is required too.
struct FixpointQueries {
    /// Salsa debug names, such as `infer_definition_types`.
    queries: Arc<BTreeSet<String>>,
    /// [`UNREACHABLE`]'s queries.
    unreachable: BTreeSet<&'static str>,
}

/// What separates the converged queries from the required set. Empty exactly
/// when every reachable query converged and no unreachable one did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Gaps {
    unconverged: Vec<String>,
    converged_unreachable: Vec<String>,
}

impl FixpointQueries {
    fn load() -> FixpointQueries {
        let source_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let queries = cycle_recovery_queries(&oak_tidy::salsa_inventory(&source_dir));
        let unreachable = UNREACHABLE.iter().map(|(query, _)| *query).collect();
        FixpointQueries::new(queries, unreachable)
    }

    fn new(queries: BTreeSet<String>, unreachable: BTreeSet<&'static str>) -> FixpointQueries {
        for query in &unreachable {
            if !queries.contains(*query) {
                panic!("the unreachable list names {query}, which isn't a fixpoint query");
            }
        }
        FixpointQueries {
            queries: Arc::new(queries),
            unreachable,
        }
    }

    fn gaps(&self, converged: &BTreeMap<String, usize>) -> Gaps {
        let mut gaps = Gaps::default();
        for query in self.queries.iter() {
            let unreachable = self.unreachable.contains(query.as_str());
            let fired = converged.get(query).is_some_and(|count| *count > 0);
            match (unreachable, fired) {
                (false, false) => gaps.unconverged.push(query.clone()),
                (true, true) => gaps.converged_unreachable.push(query.clone()),
                (false, true) | (true, false) => {},
            }
        }
        gaps
    }
}

/// The queries of the `== cycle recovery ==` section, whose lines read
/// `infer.rs: infer_definition_types -> cycle_fn = ..., cycle_initial = ...`.
fn cycle_recovery_queries(inventory: &str) -> BTreeSet<String> {
    let Some((_, section)) = inventory.split_once("== cycle recovery ==\n") else {
        panic!("the inventory has no cycle recovery section:\n{inventory}");
    };
    section
        .lines()
        .take_while(|line| !line.starts_with("== "))
        .map(|line| {
            let query = line
                .split_once(": ")
                .and_then(|(_, entry)| entry.split_once(" -> "))
                .map(|(query, _)| query);
            match query {
                Some(query) => query.to_string(),
                None => panic!("unexpected cycle recovery line: {line}"),
            }
        })
        .collect()
}

struct TypeProbe {
    queries: Arc<BTreeSet<String>>,
    historical: Arc<Mutex<Fixpoints>>,
    fresh: Arc<Mutex<Fixpoints>>,
    /// Cycles the scenario's historical database converged before the current
    /// checkpoint's probe.
    historical_before: usize,
    /// Whether either side converged a cycle at an earlier checkpoint of the
    /// scenario.
    cycle_earlier: bool,
    /// The checkpoints of the scenario concluded so far.
    scenario_checkpoints: usize,
    /// Count a checkpoint's end-of-file bindings only if both sides agreed.
    checkpoint_functions: FunctionCases,
    scenario_functions: FunctionCases,
    summary: Summary,
    finding: Option<Finding>,
}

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

    fn record(&mut self, queries: &BTreeSet<String>, event: &salsa::Event) {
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
        let counts = match (queries.contains(&query), finalized) {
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
    /// Compared checkpoints whose probe converged a fixpoint cycle on either
    /// side.
    agreed_during_cycle: usize,
    /// Compared checkpoints without a converged cycle on either side, after
    /// an earlier checkpoint of the scenario converged one. The fresh probe
    /// converges every cycle among the answers it reads, so the workspace no
    /// longer has the earlier cycle there.
    agreed_after_cycle: usize,
    agreed_without_cycle: usize,
    /// Compared checkpoints by [`TypeProbe::fresh_offset()`], which is never
    /// 0.
    agreed_by_fresh_offset: [usize; GROUPS],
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
            "scenarios: {}, checkpoints: {}, compared: {compared} (during a fixpoint cycle {}, after one {}, without {}; fresh order one group later {}, two groups later {}), skipped: historical fallback {}, fresh recovery {}\n",
            self.scenarios,
            self.checkpoints,
            self.agreed_during_cycle,
            self.agreed_after_cycle,
            self.agreed_without_cycle,
            self.agreed_by_fresh_offset[1],
            self.agreed_by_fresh_offset[2],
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

/// The comparisons and historical fixpoint cycles of the campaign so far.
#[derive(Debug)]
struct Coverage {
    during: usize,
    after: usize,
    /// Historical fixpoint cycles by head.
    finalized: BTreeMap<String, usize>,
}

impl Coverage {
    /// The coverage gained since `before`.
    fn since(&self, before: &Coverage) -> Coverage {
        Coverage {
            during: self.during - before.during,
            after: self.after - before.after,
            finalized: difference(&self.finalized, &before.finalized),
        }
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
    fn new(queries: &FixpointQueries) -> TypeProbe {
        TypeProbe {
            queries: Arc::clone(&queries.queries),
            historical: Arc::default(),
            fresh: Arc::default(),
            historical_before: 0,
            cycle_earlier: false,
            scenario_checkpoints: 0,
            checkpoint_functions: FunctionCases::default(),
            scenario_functions: FunctionCases::default(),
            summary: Summary::default(),
            finding: None,
        }
    }

    fn summary(&mut self) -> &Summary {
        self.flush(Side::Historical);
        self.flush(Side::Fresh);
        &self.summary
    }

    /// Call between scenarios only: the historical flush restarts the count
    /// that [`Probe::concluded()`] compares against within a scenario.
    fn coverage(&mut self) -> Coverage {
        let summary = self.summary();
        Coverage {
            during: summary.agreed_during_cycle,
            after: summary.agreed_after_cycle,
            finalized: summary.historical.finalized.clone(),
        }
    }

    /// Adds the cycles counted since `side`'s last flush to the summary, and
    /// starts counting afresh. Returns the cycles converged since that flush.
    fn flush(&mut self, side: Side) -> usize {
        let (current, total) = match side {
            Side::Historical => (&self.historical, &mut self.summary.historical),
            Side::Fresh => (&self.fresh, &mut self.summary.fresh),
        };
        let counted = mem::take(&mut *lock(current));
        let converged = counted.total();
        total.add(counted);
        converged
    }

    /// Which group of answers [`Probe::probe()`] reads first. Salsa reports a
    /// cycle under the query entered first, its head, so a fixed order would
    /// leave some fixpoint queries never the head of a cycle they share with
    /// another. A historical database memoizes a cycle at the first
    /// checkpoint that reads it, so the order rotates with the scenarios as
    /// well as with their checkpoints: consecutive scenarios with the same
    /// initial workspace, as a seed corpus drafts them, enter it from every
    /// group at their cold entry.
    ///
    /// The fresh database starts [`TypeProbe::fresh_offset()`] groups later,
    /// so every comparison pits two entry orders against each other. A
    /// converged fixpoint must not depend on which query headed its cycle,
    /// and comparing in one order would leave that to the historical side's
    /// memoized answers, which may have converged from another entry at an
    /// earlier checkpoint.
    fn first_group(&self, side: Side) -> usize {
        let offset = match side {
            Side::Historical => 0,
            Side::Fresh => self.fresh_offset(),
        };
        (self.summary.scenarios + self.scenario_checkpoints + offset) % GROUPS
    }

    /// 1 or 2, alternating with the scenarios, so both other entry orders are
    /// compared against the historical one.
    fn fresh_offset(&self) -> usize {
        1 + self.summary.scenarios % 2
    }
}

/// The groups of answers [`Probe::probe()`] gives, in this order: types at
/// sites and lazy uses, end-of-file places, and places at and after `source()` calls.
const GROUPS: usize = 3;

impl Probe for TypeProbe {
    type Answer = Vec<String>;

    /// The historical database is created at the start of a scenario, and a
    /// fresh one at each checkpoint it probes.
    fn event_callback(&mut self, side: Side) -> Option<EventCallback> {
        let fixpoints = match side {
            Side::Historical => {
                self.flush(Side::Historical);
                self.historical_before = 0;
                self.cycle_earlier = false;
                self.scenario_checkpoints = 0;
                self.scenario_functions = FunctionCases::default();
                Arc::clone(&self.historical)
            },
            Side::Fresh => Arc::clone(&self.fresh),
        };
        let queries = Arc::clone(&self.queries);
        Some(Box::new(move |event| {
            lock(&fixpoints).record(&queries, &event)
        }))
    }

    fn probe(&mut self, side: Side, db: &dyn Db, world: &WorldView<'_>) -> Vec<String> {
        let files = world.files();
        let names = world.names();

        self.checkpoint_functions = FunctionCases::default();
        let first_group = self.first_group(side);
        let mut groups: [Vec<String>; GROUPS] = Default::default();
        for offset in 0..GROUPS {
            let group = (first_group + offset) % GROUPS;
            groups[group] = match group {
                0 => types(db, &files, &mut self.checkpoint_functions),
                1 => end_of_file_places(db, &files, &names, &mut self.checkpoint_functions),
                _ => source_call_places(db, &files, &names),
            };
        }
        groups.concat()
    }

    fn concluded(
        &mut self,
        checkpoint: Checkpoint,
        verdict: Verdict<Vec<String>>,
    ) -> ControlFlow<()> {
        self.summary.checkpoints += 1;
        self.scenario_checkpoints += 1;
        let historical = lock(&self.historical).total();
        let converged_historical = historical > self.historical_before;
        self.historical_before = historical;
        // A skipped checkpoint probes no fresh database, so this is zero then.
        let converged_fresh = self.flush(Side::Fresh) > 0;
        let during = converged_historical || converged_fresh;
        let after = !during && self.cycle_earlier;
        self.cycle_earlier |= during;

        match verdict {
            Verdict::Agreed => {
                self.scenario_functions.add(&self.checkpoint_functions);
                self.summary.agreed_by_fresh_offset[self.fresh_offset()] += 1;
                let bucket = if during {
                    &mut self.summary.agreed_during_cycle
                } else if after {
                    &mut self.summary.agreed_after_cycle
                } else {
                    &mut self.summary.agreed_without_cycle
                };
                *bucket += 1;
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

/// The type at each query site and lazy use of every file.
fn types(db: &dyn Db, files: &[FileView<'_>], functions: &mut FunctionCases) -> Vec<String> {
    let mut answers = Vec::new();
    for file in files {
        let path = file.path();
        let model = SemanticModel::new(db, file.file());
        for (site, offset) in file.sites().into_iter().enumerate() {
            let ty = model.type_at(offset).map(|ty| render_type(db, ty));
            answers.push(format!("{path} site {site} at {offset:?}: {ty:?}"));
        }
        for (name, offset) in file.lazy_uses() {
            let ty = model.type_at(offset).map(|ty| render_type(db, ty));
            answers.push(format!("{path} lazy {name} at {offset:?}: {ty:?}"));
        }
        check_shared_uses(db, file.file());
        for &scope in file.file().scopes(db) {
            let uses = scope.use_sites(db);
            let mut previous: Option<&Use> = None;
            for (id, site) in uses.iter() {
                // A lookup a callee adds at an argument: a fallback when it
                // follows the argument's read at the same site.
                if !site.is_expression() {
                    if previous.is_some_and(|read| read.range() == site.range()) {
                        functions.argument_fallbacks += 1;
                    } else {
                        functions.argument_lookups += 1;
                    }
                }
                previous = Some(site);
                // Call heads only. A function lookup at an argument types
                // nothing.
                if site.kind() != UseKind::Function || !site.is_expression() {
                    continue;
                }
                let at = site.range();
                // The generator writes `(` immediately after the head. Probe
                // the call as well as the head, even outside a query site.
                let result = model.type_at(at.end()).map(|ty| render_type(db, ty));
                answers.push(format!("{path} call at {at:?}: {result:?}"));
                let head = use_ids(db, scope)[&at];
                functions.shared_heads += usize::from(head != id);

                // A new walk input can make a previously safe grouping wrong.
                // Compare exact members, including function identities. Cycle
                // recovery may mark only the memoized union as recursive.
                let grouped = callee_type(db, scope, head);
                let direct = place_load(db, scope, id);
                crate::assert_lookup_paths(db, scope, id);
                match (grouped, direct) {
                    (Type::Union(grouped), Type::Union(direct)) => {
                        assert_eq!(
                            grouped.elements(db),
                            direct.elements(db),
                            "{path} at {at:?}: {id:?} grouped under {head:?}"
                        );
                    },
                    _ => assert_eq!(
                        grouped, direct,
                        "{path} at {at:?}: {id:?} grouped under {head:?}"
                    ),
                }
            }
        }
    }
    answers
}

/// Compare shared walks with independent cursor walks in both databases,
/// including the no-site and masking evidence that never appears in a type.
fn check_shared_uses(db: &dyn Db, file: File) {
    let mut names = BTreeSet::new();
    for &scope in file.scopes(db) {
        let symbols = scope.symbol_table(db);
        for (_, site) in scope.use_sites(db).iter() {
            names.insert(symbols.symbol(site.symbol()).name());
        }
    }
    for name in names {
        let name = Name::new(db, name);
        let resolver = Resolver::new(db);
        let uses = file.uses_of(db, name);
        let cursor = resolver.resolve_at(file, uses[uses.len() / 2].start());
        let shared = resolver.resolve_uses_of(file, name, Some(&cursor));
        assert_eq!(shared.len(), uses.len());
        for (site, range) in shared.into_iter().zip(uses) {
            assert_eq!(site.range, range);
            let fresh = resolver.resolve_at(file, range.start());
            assert_eq!(&site.resolution, fresh.linked());
        }
    }
}

/// The end-of-file place of every name in every file, reading the files last
/// first. A Shiny app's loader runs `global.R` and the `R/` files, which
/// follow the entry file in a scenario's order, before it, so this order can
/// enter a cycle through a loader at the end-of-file place of a file the
/// loader runs first.
fn end_of_file_places(
    db: &dyn Db,
    files: &[FileView<'_>],
    names: &BTreeSet<String>,
    functions: &mut FunctionCases,
) -> Vec<String> {
    let mut answers = Vec::new();
    for file in files.iter().rev() {
        let path = file.path();
        for name in names {
            let symbol = Name::new(db, name.as_str());
            let place = end_of_file_place(db, file.file(), symbol);
            functions.record(db, file.file(), symbol, place);
            answers.push(format!(
                "{path} end of file {name}: {}",
                render_place(db, place)
            ));
        }
    }
    answers
}

/// Grouped heads, package reads, aliases and conditional rebindings of
/// functions. A literal reaching its own binding exercises none of them.
/// Argument lookups count the uses a declared callee adds: a fallback
/// beside a bare argument's read, or a lookup alone at a string.
#[derive(Debug, Default)]
struct FunctionCases {
    shared_heads: usize,
    argument_fallbacks: usize,
    argument_lookups: usize,
    aliases: usize,
    package_values: usize,
    with_scalar: usize,
    with_function: usize,
}

impl FunctionCases {
    fn record<'db>(&mut self, db: &'db dyn Db, file: File, name: Name<'db>, place: Place<'db>) {
        let union = match place.chain_type() {
            Some(Type::Function(function)) => {
                if Some(function.file(db)) == stub_file(db, "base") {
                    self.package_values += 1;
                    return;
                }
                if let [definition] = file.resolve_export(db, name)[..] {
                    self.aliases += usize::from(definition.function(db).is_none());
                }
                return;
            },
            Some(Type::Union(union)) => union,
            _ => return,
        };
        let mut functions = 0;
        let mut scalar = false;
        for member in union.elements(db) {
            match member {
                Type::Function(_) => functions += 1,
                Type::Literal(value) => scalar |= value.len(db) == Length::known(1),
                _ => {},
            }
        }
        self.with_scalar += usize::from(functions > 0 && scalar);
        self.with_function += usize::from(functions > 1);
    }

    fn add(&mut self, other: &Self) {
        self.shared_heads += other.shared_heads;
        self.argument_fallbacks += other.argument_fallbacks;
        self.argument_lookups += other.argument_lookups;
        self.aliases += other.aliases;
        self.package_values += other.package_values;
        self.with_scalar += other.with_scalar;
        self.with_function += other.with_function;
    }
}

fn source_call_places(
    db: &dyn Db,
    files: &[FileView<'_>],
    names: &BTreeSet<String>,
) -> Vec<String> {
    let mut answers = Vec::new();
    for file in files {
        let path = file.path();
        // Include the first unused rank, even when the file has no operations.
        // Both databases answer `Place::Undefined` at and after that rank.
        for rank in 0..=file.source_operation_count(db) {
            for name in names {
                let rank = SourceRank::from(rank);
                for point in [SourcePoint::At(rank), SourcePoint::After(rank)] {
                    let place =
                        source_call_place(db, file.file(), point, Name::new(db, name.as_str()));
                    answers.push(format!(
                        "{path} source call {point:?} {name}: {}",
                        render_place(db, place)
                    ));
                }
            }
        }
    }
    answers
}

fn render_place(db: &dyn Db, place: Place<'_>) -> String {
    match place {
        Place::Undefined => "undefined".to_string(),
        Place::Defined { ty, definedness } => {
            let definedness = match definedness {
                Definedness::AlwaysDefined => "always",
                Definedness::PossiblyUndefined => "possibly",
            };
            format!("{definedness} {}", render_type(db, ty))
        },
    }
}

fn render_type<'db>(db: &'db dyn Db, ty: Type<'db>) -> String {
    match ty {
        Type::Function(function) => format!(
            "{} at {}:{:?}",
            ty.display(db),
            function.file(db).path(db),
            function.scope_id(db)
        ),
        Type::Union(union) => union
            .elements(db)
            .iter()
            .map(|member| render_type(db, *member))
            .collect::<Vec<_>>()
            .join(" | "),
        _ => ty.display(db).to_string(),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[test]
fn test_fixpoint_queries_are_the_inventory_cycle_recovery_queries() {
    let queries = FixpointQueries::load();
    let expected = [
        "callee_type",
        "end_of_file_place",
        "infer_definition_types",
        "source_call_place",
    ];
    assert_eq!(
        queries
            .queries
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        expected
    );
}

/// A reachable query that never converges and an unreachable one that does
/// are both gaps.
#[test]
fn test_gaps_report_unconverged_and_converged_unreachable_queries() {
    let queries = ["a", "b", "c"].map(String::from).into_iter().collect();
    let queries = FixpointQueries::new(queries, BTreeSet::from(["c"]));
    let converged = BTreeMap::from([(String::from("a"), 1), (String::from("c"), 2)]);
    assert_eq!(queries.gaps(&converged), Gaps {
        unconverged: vec![String::from("b")],
        converged_unreachable: vec![String::from("c")],
    });
    let converged = BTreeMap::from([(String::from("a"), 1), (String::from("b"), 1)]);
    assert_eq!(queries.gaps(&converged), Gaps::default());
}

/// Edit the head and arguments in one database. Compare the joined
/// call with separate calls at the same arguments. `contains()` alone would
/// let a spurious `Unknown` hide a lost alternative.
#[test]
fn calls_agree_with_binding_the_members_separately() {
    let mut db = OakDatabase::new();
    let url = match Url::parse("file:///project/R/calls.R") {
        Ok(url) => url,
        Err(err) => panic!("Invalid test URL: {err}"),
    };
    let file = db.upsert_editor(FilePath::from_url(&url), String::new());
    let heads = [
        "c",
        "stop",
        "globalenv",
        "environment",
        "(function() 1)",
        "unknown()",
    ];
    for first in heads {
        for second in heads {
            for args in ["", "TRUE, 1L", "call. = TRUE, call. = FALSE", "..."] {
                let source = format!(
                    "function(...) {{
                    f <- if (flag) {first} else {second}
                    x <- {first}({args})
                    y <- {second}({args})
                    z <- f({args})
                }}"
                );
                file.set_source_text_override(&mut db).to(Some(source));
                let model = SemanticModel::new(&db, file);
                let source = file.source_text(&db);
                let [left, right, joined] = ["x <-", "y <-", "z <-"].map(|target| {
                    let Some(offset) = source.find(target) else {
                        panic!("missing target: {target}")
                    };
                    let Some(ty) = model.type_at(TextSize::from(offset as u32)) else {
                        panic!("missing type: {source}")
                    };
                    ty
                });
                assert_eq!(joined, union(&db, &[left, right]), "{source}");
            }
        }
    }
}
