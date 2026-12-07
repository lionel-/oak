//! `workspace/symbol` latency over the dplyr corpus.
//!
//! Run `just bench` or `just bench-compare`, which run this benchmark after
//! the diagnostics one. `support/corpus.rs` describes the corpus and its
//! fixtures. These cases need no R session, because symbols come from the
//! workspace's definitions alone.
//!
//! Each case sends `workspace/symbol` to an `LspSession` and times until the
//! main loop has answered it. The main loop answers the request synchronously,
//! so the time covers the events queued ahead of it, the handler, and the
//! conversion of each symbol to the protocol.
//!
//! Diagnostics are disabled, so they neither compete with the request nor
//! index files ahead of it. The `edit.*` timings include indexing work that
//! diagnostics could otherwise have completed before the search.
//!
//! `edit.new` adds a top-level name to one file. The other package files'
//! indexes depend on its exports, so the changed export set invalidates them
//! too. `edit.move` shifts name ranges without changing the export set, so
//! only the edited file needs reindexing.
//!
//! The `*.all` cases use an empty query to match every symbol, as when an
//! editor opens its symbol picker. The other cases search for [`QUERY`].
//!
//! Case IDs are limited to 15 characters. Criterion wraps `id` onto its own
//! line when `"symbols/".len() + id.len()` exceeds 23, breaking the
//! one-line-per-case output from `just bench`.

use std::time::Duration;

use corpus::corpus_harness;
use corpus::document_versions;
use corpus::end_session;
use corpus::measure;
use corpus::read_source;
use corpus::session_runtime;
use corpus::Fixtures;
use criterion::measurement::WallTime;
use criterion::BenchmarkGroup;
use criterion::Criterion;
use criterion::SamplingMode;
use oak_lsp::harness::LspSession;
use oak_source::SourceCache;
use serde_json::Value;
use tokio::runtime::Runtime;

#[path = "support/corpus.rs"]
mod corpus;

/// Matches names like `mutate_cols()` and `transmute()` as well as `mutate()`,
/// since matching is by subsequence.
const QUERY: &str = "mutate";

const EDITED: &str = "R/across.R";

/// Appended to [`EDITED`] by `edit.new`. Matches [`QUERY`].
const NEW_DEFINITION: &str = "mutate_bench <- function() NULL\n";

const EXPECTED_QUERY_SYMBOLS: usize = 29;

/// `test_workspace_symbol_counts_on_dplyr()` breaks this down by folder.
const EXPECTED_ALL_SYMBOLS: usize = 1878;

#[derive(Clone, Copy)]
enum Query {
    Name,
    All,
}

impl Query {
    fn text(self) -> &'static str {
        match self {
            Query::Name => QUERY,
            Query::All => "",
        }
    }

    fn expected_symbols(self) -> usize {
        match self {
            Query::Name => EXPECTED_QUERY_SYMBOLS,
            Query::All => EXPECTED_ALL_SYMBOLS,
        }
    }
}

#[derive(Clone, Copy)]
enum Edit {
    NewName,
    Move,
}

impl Edit {
    fn apply(self, original: &str) -> String {
        match self {
            Edit::NewName => format!("{original}\n{NEW_DEFINITION}"),
            Edit::Move => format!("\n{original}"),
        }
    }

    fn added_symbols(self) -> usize {
        match self {
            Edit::NewName => 1,
            Edit::Move => 0,
        }
    }
}

fn main() {
    let fixtures = Fixtures::new();

    if std::env::args().any(|arg| arg == "--populate") {
        if let Err(err) = fixtures.populate() {
            eprintln!("Failed to populate bench fixtures: {err:?}");
            std::process::exit(1);
        }
        return;
    }

    let cache = fixtures.open_source_cache();
    let runtime = session_runtime();

    // Cold iterations each start a session, so default to ten samples.
    // `--sample-size` can override this.
    let mut criterion = Criterion::default().sample_size(10).configure_from_args();

    let mut group = criterion.benchmark_group("symbols");
    // Use flat sampling because each cold iteration pays the session startup
    // cost, which limits how many iterations fit the measurement window.
    group.sampling_mode(SamplingMode::Flat);
    bench_cold(&mut group, &runtime, &fixtures, &cache, Query::Name);
    bench_cold(&mut group, &runtime, &fixtures, &cache, Query::All);
    bench_warm(&mut group, &runtime, &fixtures, &cache, Query::Name);
    bench_warm(&mut group, &runtime, &fixtures, &cache, Query::All);
    bench_edit(&mut group, &runtime, &fixtures, &cache, Edit::NewName);
    bench_edit(&mut group, &runtime, &fixtures, &cache, Edit::Move);
    group.finish();

    criterion.final_summary();
}

/// The first search after startup, with no document open. Startup has scanned
/// the workspace but indexed no file, so the search parses and indexes every
/// workspace file: all 219 R files, not only the 109 under `R/`.
fn bench_cold(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
    query: Query,
) {
    let id = match query {
        Query::Name => "cold",
        Query::All => "cold.all",
    };
    group.bench_function(id, |bencher| {
        bencher.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let mut session = start_session(runtime, fixtures, cache);
                let (symbols, elapsed) = measure(runtime, &mut session, async |session| {
                    search(session, query.text()).await
                });
                assert_eq!(symbols, query.expected_symbols());
                total += elapsed;
                end_session(runtime, session);
            }
            total
        });
    });
}

/// Repeats a search in the same revision using cached query results. The
/// handler still walks every file's exports and converts each match.
fn bench_warm(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
    query: Query,
) {
    let id = match query {
        Query::Name => "warm",
        Query::All => "warm.all",
    };
    group.bench_function(id, |bencher| {
        bencher.iter_custom(|iters| {
            let mut session = start_session(runtime, fixtures, cache);
            let symbols = runtime.block_on(search(&mut session, query.text()));
            assert_eq!(symbols, query.expected_symbols());

            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let (symbols, elapsed) = measure(runtime, &mut session, async |session| {
                    search(session, query.text()).await
                });
                assert_eq!(symbols, query.expected_symbols());
                total += elapsed;
            }
            end_session(runtime, session);
            total
        });
    });
}

/// Change [`EDITED`], then search. The change alternates between `edit` and
/// restoring the original, so every iteration changes the text and the
/// edited file is parsed and indexed again within the measurement.
fn bench_edit(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
    edit: Edit,
) {
    let path = fixtures.dplyr().join(EDITED);
    let original = read_source(&path);
    let edited = edit.apply(&original);

    let id = match edit {
        Edit::NewName => "edit.new",
        Edit::Move => "edit.move",
    };
    group.bench_function(id, |bencher| {
        bencher.iter_custom(|iters| {
            let mut session = start_session(runtime, fixtures, cache);
            runtime.block_on(async {
                session.send_did_open(&path, &original);
                let symbols = search(&mut session, QUERY).await;
                assert_eq!(symbols, EXPECTED_QUERY_SYMBOLS);
                session.settle().await;
            });

            let mut total = Duration::ZERO;
            for version in document_versions(iters) {
                let (contents, expected) = if version % 2 == 1 {
                    (&edited, EXPECTED_QUERY_SYMBOLS + edit.added_symbols())
                } else {
                    (&original, EXPECTED_QUERY_SYMBOLS)
                };
                let (symbols, elapsed) = measure(runtime, &mut session, async |session| {
                    session.send_did_change(&path, contents, version);
                    search(session, QUERY).await
                });
                assert_eq!(symbols, expected);
                total += elapsed;
            }
            end_session(runtime, session);
            total
        });
    });
}

/// A settled session over the corpus with diagnostics disabled and no
/// document open.
fn start_session(runtime: &Runtime, fixtures: &Fixtures, cache: &SourceCache) -> LspSession {
    let harness = match corpus_harness(fixtures, cache) {
        Ok(harness) => harness,
        Err(err) => panic!("Failed to build the bench world: {err:?}"),
    };
    runtime.block_on(harness.start(&[("oak.diagnostics.enabled", Value::Bool(false))]))
}

/// Returns only the count to avoid copying symbols in the measured section.
async fn search(session: &mut LspSession, query: &str) -> usize {
    let request = session.send_workspace_symbol(query);
    let answer = session.wait_for_workspace_symbol_answer(request).await;
    match &answer.response {
        Ok(Some(symbols)) => symbols.len(),
        Ok(None) => panic!("`workspace/symbol` returned no result"),
        Err(err) => panic!("`workspace/symbol` failed: {err:?}"),
    }
}
