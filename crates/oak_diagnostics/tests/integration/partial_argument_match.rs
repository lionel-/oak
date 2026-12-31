//! How Oak reports partial argument matches. `oak_semantic` tests which
//! matches Oak can prove.

use oak_db::testing::file_path;
use oak_db::testing::workspace_scripts;
use oak_db::testing::TestDb;
use oak_db::File;
use oak_db::FileRevision;
use oak_diagnostics::check_file;
use oak_diagnostics::CheckSettings;
use oak_diagnostics::Severity;
use oak_index::builder::limit_expansion_allowance;
use salsa::Setter;

const SCRIPT: CheckSettings = CheckSettings {
    experimental: false,
    console_input: false,
};

/// Counting executions of `FunctionId::signature()` distinguishes skipping
/// argument matching from discarding its reports.
const SIGNATURE: &str = "FunctionId < 'db >::signature";

fn new_file(db: &TestDb, contents: &str) -> File {
    File::new(
        db,
        file_path("a.R"),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

/// Pair each diagnostic code with the source text it covers.
fn codes(db: &TestDb, file: File, settings: &CheckSettings) -> Vec<(&'static str, String)> {
    let text = file.source_text(db);
    check_file(db, file, settings)
        .iter()
        .map(|diagnostic| {
            let covered = text[diagnostic.range()].to_string();
            (diagnostic.kind().as_str(), covered)
        })
        .collect()
}

fn owned(reports: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    let reports = reports.iter();
    reports
        .map(|(code, text)| (*code, text.to_string()))
        .collect()
}

#[test]
fn test_message_names_the_parameter_and_its_function() {
    let cases = [
        (
            "test_that_cli <- function(configs) configs\ntest_that_cli(config = 1)\n",
            "Argument `config` partially matches `configs` in `test_that_cli()`. A new parameter could make this ambiguous.",
        ),
        // `width` belongs to `h()`, not the wrapper `relay()` or its alias `r()`.
        (
            "h <- function(width) width\nrelay <- function(...) h(...)\nr <- relay\nr(`w` = 1)\n",
            "Argument `w` partially matches `width` in `h()`. A new parameter could make this ambiguous.",
        ),
        (
            "(function(width) width)(\"\\x77\" = 1)\n",
            "Argument `w` partially matches `width`. A new parameter could make this ambiguous.",
        ),
    ];
    for (source, expected) in cases {
        let db = TestDb::new();
        let reports = check_file(&db, new_file(&db, source), &SCRIPT);
        let messages: Vec<_> = reports.iter().map(|report| report.message()).collect();
        assert_eq!(
            (source, messages.as_slice()),
            (source, [expected].as_slice())
        );
        assert_eq!(reports[0].kind().severity(), Severity::Warning);
        assert_eq!(reports[0].annotations(), []);
    }
}

/// The warning about `library()` comes first even though the first
/// abbreviated name precedes it in the source.
#[test]
fn test_reports_follow_the_other_findings() {
    let db = TestDb::new();
    let source = "h <- function(width) width\nh(w = 1)\nlibrary(missing)\nh(wi = 1)\n";
    let file = new_file(&db, source);
    let partial = [
        ("partial-argument-match", "w"),
        ("partial-argument-match", "wi"),
    ];
    assert_eq!(codes(&db, file, &SCRIPT), owned(&partial));

    let experimental = CheckSettings {
        experimental: true,
        ..SCRIPT
    };
    let uninstalled = ("uninstalled-package", "library(missing)");
    assert_eq!(
        codes(&db, file, &experimental),
        owned(&[&[uninstalled], partial.as_slice()].concat())
    );
}

/// For console input, `check_file()` skips argument matching without
/// suppressing other reports.
#[test]
fn test_console_input_has_no_report() {
    let source = "h <- function(width) width\nh(w = 1)\nlibrary(missing)\n";
    let settings = |console_input| CheckSettings {
        experimental: true,
        console_input,
    };
    let uninstalled = ("uninstalled-package", "library(missing)");
    let partial = ("partial-argument-match", "w");

    let db = TestDb::new();
    let file = new_file(&db, source);
    assert_eq!(codes(&db, file, &settings(true)), owned(&[uninstalled]));
    assert_eq!(db.executions_of(SIGNATURE), 0);

    let expected = owned(&[uninstalled, partial]);
    assert_eq!(codes(&db, file, &settings(false)), expected);
    assert_eq!(db.executions_of(SIGNATURE), 1);
}

/// `boot('a.R')` uses the whole allowance, so Oak skips `boot('b.R')`.
/// The workspace limit withholds the warning even in `other.R`, which
/// doesn't depend on either script.
#[test]
fn test_analysis_limit_withholds_the_report() {
    let _allowance = limit_expansion_allowance(4);
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "boot <- function(f) source(f)\nboot('a.R')\nboot('b.R')\n",
        ),
        ("a.R", "x <- 1\ny <- 2\n"),
        ("b.R", "p <- 1\n"),
        ("other.R", "h <- function(width) width\nh(w = 1)\n"),
    ]);
    let (a, other) = (files[1], files[3]);
    for experimental in [false, true] {
        let settings = CheckSettings {
            experimental,
            ..SCRIPT
        };
        assert_eq!(codes(&db, other, &settings), vec![]);
    }

    a.set_source_text_override(&mut db)
        .to(Some("x <- 1\n".to_string()));
    assert_eq!(
        codes(&db, other, &SCRIPT),
        owned(&[("partial-argument-match", "w")])
    );
}
