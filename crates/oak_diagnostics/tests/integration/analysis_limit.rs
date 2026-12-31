//! What [`check_file()`] publishes when Oak skips a helper call because of
//! a work limit or rebuilds a file without imports to break a cycle.

use biome_rowan::TextRange;
use oak_db::testing::workspace_scripts;
use oak_db::testing::TestDb;
use oak_db::File;
use oak_diagnostics::check_file;
use oak_diagnostics::CheckSettings;
use oak_index::builder::limit_expansion_allowance;
use salsa::Setter;

/// `boot('a.R')` costs two units plus one per export. Two exports use
/// all four units. One export leaves a unit to enter `boot('config.R')`.
const MAIN: &str =
    "boot <- function(f) source(f)\nboot('a.R')\nboot('config.R')\nlibrary(missing)\n";
const DENYING_A: &str = "x <- 1\ny <- 2\n";
const ALLOWING_A: &str = "x <- 1\n";

/// Pair each diagnostic code with the source text it covers.
fn reports(db: &TestDb, file: File, experimental: bool) -> Vec<(&'static str, String)> {
    let text = file.source_text(db);
    check_file(db, file, &CheckSettings {
        experimental,
        console_input: false,
    })
    .iter()
    .map(|diagnostic| {
        let range: TextRange = diagnostic.range();
        (diagnostic.kind().as_str(), text[range].to_string())
    })
    .collect()
}

fn owned(reports: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    reports
        .iter()
        .map(|(code, text)| (*code, text.to_string()))
        .collect()
}

/// `analysis-limit` doesn't require experimental reports. The experimental
/// `uninstalled-package` warnings in both files return only when `a.R`
/// exports fewer names and the second `boot()` call can run.
#[test]
fn test_check_file_withholds_every_other_report_while_interrupted() {
    let _allowance = limit_expansion_allowance(4);
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", MAIN),
        ("a.R", DENYING_A),
        ("config.R", "p <- 1\n"),
        ("other.R", "library(absent)\n"),
    ]);
    let (main, a, other) = (files[0], files[1], files[3]);

    let limit = owned(&[("analysis-limit", "boot('config.R')")]);
    for experimental in [false, true] {
        assert_eq!(reports(&db, main, experimental), limit);
        assert_eq!(reports(&db, other, experimental), vec![]);
    }

    a.set_source_text_override(&mut db)
        .to(Some(ALLOWING_A.to_string()));
    assert_eq!(
        reports(&db, main, true),
        owned(&[("uninstalled-package", "library(missing)")])
    );
    assert_eq!(
        reports(&db, other, true),
        owned(&[("uninstalled-package", "library(absent)")])
    );
    assert_eq!(reports(&db, main, false), vec![]);
}

#[test]
fn test_analysis_limit_message() {
    let _allowance = limit_expansion_allowance(4);
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[("main.R", MAIN), ("a.R", DENYING_A)]);
    let messages: Vec<String> = check_file(&db, files[0], &CheckSettings {
        experimental: false,
        console_input: false,
    })
    .iter()
    .map(|diagnostic| diagnostic.message().to_string())
    .collect();
    assert_eq!(messages, [
        "Oak reached its analysis limit at this call and may have missed definitions. Rename and diagnostics that depend on this analysis are disabled across the workspace."
    ]);
}

/// Here only the experimental `uninstalled-package` warning could be
/// withheld, so `check_file()` reads the workspace aggregate only with
/// experimental reports on. `analysis-limit` comes from the file's own index.
#[test]
fn test_check_file_reads_the_aggregate_only_when_it_could_withhold() {
    let _allowance = limit_expansion_allowance(4);
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", MAIN),
        ("a.R", DENYING_A),
        ("config.R", "p <- 1\n"),
        ("other.R", "library(absent)\n"),
    ]);
    let (main, other) = (files[0], files[3]);

    assert_eq!(
        reports(&db, main, false),
        owned(&[("analysis-limit", "boot('config.R')")])
    );
    assert_eq!(reports(&db, other, false), vec![]);
    assert_eq!(db.executions_of("workspace_analysis_limit"), 0);

    assert_eq!(reports(&db, other, true), vec![]);
    assert_eq!(db.executions_of("workspace_analysis_limit"), 1);
}

// == Files rebuilt without imports ==

/// With three units, `boot('a.R')` uses the full allowance. Oak skips
/// `boot('config.R')`, so `source(p)` reads `init` instead of `new.R`.
fn stale_path_main(init: &str) -> String {
    format!(
        "p <- '{init}'\nboot <- function(f) source(f)\nboot('a.R')\nboot('config.R')\nsource(p)\n"
    )
}

fn stale_path_scripts<'a>(main: &'a str, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut scripts = vec![
        ("main.R", main),
        ("a.R", "x <- 1L\n"),
        ("config.R", "p <- 'new.R'\n"),
        ("new.R", "result <- 2L\n"),
        ("other.R", "library(absent)\n"),
    ];
    scripts.extend_from_slice(extra);
    scripts
}

/// A rebuild reports at the file start, so it covers no text.
fn rebuilt() -> Vec<(&'static str, String)> {
    owned(&[("analysis-limit", "")])
}

/// The old path leads back to `main.R` directly or through `old.R`.
/// Each rebuilt file gets one `analysis-limit`, not a second warning for
/// `source-cycle`. With the default allowance there is no cycle.
#[test]
fn test_a_stale_path_cycle_publishes_only_its_rebuilds() {
    for (init, extra) in [
        ("main.R", vec![]),
        ("old.R", vec![("old.R", "source('main.R')\n")]),
    ] {
        let main = stale_path_main(init);
        let scripts = stale_path_scripts(&main, &extra);

        let mut db = TestDb::new();
        let files = workspace_scripts(&mut db, &scripts);
        assert_eq!(reports(&db, files[0], true), vec![]);
        assert_eq!(
            reports(&db, files[4], true),
            owned(&[("uninstalled-package", "library(absent)")])
        );

        let _allowance = limit_expansion_allowance(3);
        let mut db = TestDb::new();
        let files = workspace_scripts(&mut db, &scripts);
        assert_eq!(reports(&db, files[0], true), rebuilt());
        if init == "old.R" {
            assert_eq!(reports(&db, files[5], true), rebuilt());
        }
        assert_eq!(reports(&db, files[4], true), vec![]);
    }
}

/// Fixing the refused call clears its warning, but the independent cycle
/// still suppresses `uninstalled-package` across the workspace.
#[test]
fn test_each_reason_publishes_until_it_is_resolved() {
    let _allowance = limit_expansion_allowance(4);
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", MAIN),
        ("a.R", DENYING_A),
        ("config.R", "p <- 1\n"),
        ("cycle_a.R", "source('cycle_b.R')\n"),
        ("cycle_b.R", "source('cycle_a.R')\n"),
        ("other.R", "library(absent)\n"),
    ]);
    let (main, a, cycle_a, cycle_b, other) = (files[0], files[1], files[3], files[4], files[5]);
    let limit = owned(&[("analysis-limit", "boot('config.R')")]);
    assert_eq!(reports(&db, main, true), limit);
    assert_eq!(reports(&db, cycle_a, true), rebuilt());
    assert_eq!(reports(&db, cycle_b, true), rebuilt());
    assert_eq!(reports(&db, other, true), vec![]);

    a.set_source_text_override(&mut db)
        .to(Some(ALLOWING_A.to_string()));
    assert_eq!(reports(&db, main, true), vec![]);
    assert_eq!(reports(&db, cycle_a, true), rebuilt());
    assert_eq!(reports(&db, cycle_b, true), rebuilt());
    assert_eq!(reports(&db, other, true), vec![]);

    cycle_b
        .set_source_text_override(&mut db)
        .to(Some("y <- 1\n".to_string()));
    assert_eq!(reports(&db, cycle_a, true), vec![]);
    assert_eq!(reports(&db, cycle_b, true), vec![]);
    assert_eq!(
        reports(&db, main, true),
        owned(&[("uninstalled-package", "library(missing)")])
    );
    assert_eq!(
        reports(&db, other, true),
        owned(&[("uninstalled-package", "library(absent)")])
    );
}

/// A cycle in Oak's analysis need not mean that R recurses.
#[test]
fn test_rebuild_message() {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("a.R", "source('b.R')\n"),
        ("b.R", "source('a.R')\n"),
    ]);
    let messages: Vec<String> = check_file(&db, files[0], &CheckSettings {
        experimental: false,
        console_input: false,
    })
    .iter()
    .map(|diagnostic| diagnostic.message().to_string())
    .collect();
    assert_eq!(messages, [
        "Oak found a loading cycle and analyzed this file without imports, so it may have missed definitions.\nRename and diagnostics that depend on this analysis are disabled across the workspace."
    ]);
}

// == Deferred reloads of the file ==

/// Defining `f()` doesn't reload `main.R`, so Oak can still report
/// `uninstalled-package` in `other.R`.
#[test]
fn test_a_deferred_reload_publishes_no_limit() {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", "f <- function() source('main.R')\n"),
        ("other.R", "library(missing)\n"),
    ]);
    for experimental in [false, true] {
        assert_eq!(reports(&db, files[0], experimental), vec![]);
    }
    assert_eq!(
        reports(&db, files[1], true),
        owned(&[("uninstalled-package", "library(missing)")])
    );
}
