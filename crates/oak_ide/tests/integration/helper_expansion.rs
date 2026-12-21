//! Navigation and hover can use a partial index. Oak blocks rename if
//! a work limit or a rebuild after a loading cycle could have hidden
//! imports in any workspace file.

use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::workspace_analysis_limit;
use oak_db::AnalysisLimitFinding;
use oak_db::AnalysisLimitReason;
use oak_db::DiagnosticFinding;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::prepare_rename;
use oak_ide::rename;
use oak_ide::type_hover;
use oak_scan::DbScan;
use oak_semantic::builder::limit_expansion_allowance;

use crate::support::install_workspace_package_files;
use crate::support::place_in_workspace_scripts;
use crate::support::upsert;
use crate::support::workspace_url;

/// `boot("a.R")` costs four units for one operation, one target and two
/// exports. With four units, neither `boot("config.R")` nor `path()` can
/// start.
const BOOT: &str = "p <- \"old.R\"\n\
boot <- function(f) { source(f); \"ok.R\" }\n\
boot(\"a.R\")\n\
q <- boot(\"config.R\")\n\
source(q)\n\
source(p)\n\
source(\"tail.R\")\n\
x\n\
y\n\
z\n\
p\n\
q\n\
path <- function() \"next.R\"\n\
source(path())\n\
source(\"next.R\")\n";

/// IDE results for `main.R`. Locations use one-based lines and columns.
#[derive(Debug, PartialEq)]
struct BootAnswers {
    /// Resolved targets in `path@line` format.
    sources: Vec<String>,
    diagnostics: Vec<String>,
    /// Each read on lines 8 to 12, its definition sites and its hover type.
    reads: Vec<(&'static str, Vec<String>, Option<String>)>,
    /// Both reference lists include the declaration of `p`.
    caller_references: Vec<String>,
    config_references: Vec<String>,
    caller_rename: Result<Vec<String>, String>,
    config_rename: Result<Vec<String>, String>,
}

fn boot_answers(main_text: &str, allowance: Option<u32>) -> BootAnswers {
    let _allowance = allowance.map(limit_expansion_allowance);
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", main_text);
    let a = upsert(&mut db, "a.R", "x <- 1\ny <- 2\n");
    let config = upsert(&mut db, "config.R", "p <- \"new.R\"\nz <- 3\n");
    let mut files = vec![main, a, config];
    for name in ["old.R", "new.R", "ok.R", "tail.R", "next.R"] {
        files.push(upsert(&mut db, name, ""));
    }
    place_in_workspace_scripts(&mut db, files);

    let line_start = |line: usize| -> TextSize {
        let start: usize = main_text
            .split_inclusive('\n')
            .take(line - 1)
            .map(str::len)
            .sum();
        TextSize::from(start as u32)
    };

    let sources = main
        .source_sites(&db)
        .iter()
        .filter(|source| source.target().is_some())
        .map(|source| {
            let at = site(&db, main, TextRange::empty(source.offset()));
            let line = at.split(':').nth(1).unwrap_or_default().to_string();
            format!("{}@{line}", source.path())
        })
        .collect();
    let diagnostics = main
        .diagnostics(&db)
        .iter()
        .map(|diagnostic| match diagnostic {
            DiagnosticFinding::AnalysisLimit(AnalysisLimitFinding::Denied { call }) => {
                format!("AnalysisLimit at {}", site(&db, main, *call))
            },
            _ => format!("{diagnostic:?}"),
        })
        .collect();
    let reads = ["x", "y", "z", "p", "q"]
        .into_iter()
        .zip(8..)
        .map(|(name, line)| {
            let offset = line_start(line);
            let goto = goto_definition(&db, main, offset)
                .into_iter()
                .map(|target| site(&db, target.file, target.focus_range))
                .collect();
            (name, goto, type_hover(&db, main, offset))
        })
        .collect();
    let references = |file: File| -> Vec<String> {
        find_references(&db, file, TextSize::from(0), true)
            .iter()
            .map(|reference| site(&db, reference.file, reference.range))
            .collect()
    };
    BootAnswers {
        sources,
        diagnostics,
        reads,
        caller_references: references(main),
        config_references: references(config),
        caller_rename: renamed(&db, main, TextSize::from(0)),
        config_rename: renamed(&db, config, TextSize::from(0)),
    }
}

/// Format the start of `range` as `file:line:column`, counting from one.
fn site(db: &OakDatabase, file: File, range: TextRange) -> String {
    let text = file.source_text(db);
    let start = usize::from(range.start());
    let line = text[..start].matches('\n').count() + 1;
    let column = start - text[..start].rfind('\n').map_or(0, |at| at + 1) + 1;
    let name = file.path(db).file_name().unwrap_or_default().to_string();
    format!("{name}:{line}:{column}")
}

fn renamed(db: &OakDatabase, file: File, offset: TextSize) -> Result<Vec<String>, String> {
    match rename(db, file, offset, "r") {
        Ok(edits) => Ok(edits
            .iter()
            .map(|edit| site(db, edit.file, edit.range))
            .collect()),
        Err(err) => Err(err.to_string()),
    }
}

fn limit_error(location: &str) -> String {
    format!(
        "Can't rename: Oak reached a helper evaluation limit at {location} and may have missed definitions."
    )
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

/// `config.R` replaces `p` before both reads. If Oak skips the helper
/// that loads it, Oak misses both imports, `p` and `z`. The helper's
/// result is unknown, so Oak can't resolve `source(q)`.
///
/// Navigation and references then link both reads of `p` to `main.R`.
/// Renaming those sites together would leave `config.R` writing to the
/// old name, so R would load `old.R` instead of `new.R`. Oak blocks
/// rename from either definition and points to the skipped call.
///
/// Exhausting the file allowance also prevents `path()` from running.
/// Exceeding one call's byte limit leaves `path()` its own allowance.
/// Neither limit stops the direct `source("next.R")`.
#[test]
fn test_a_refused_entry_hides_the_imports_rename_relies_on() {
    let unrestricted = BootAnswers {
        sources: strings(&[
            "a.R@3",
            "config.R@4",
            "ok.R@5",
            "new.R@6",
            "tail.R@7",
            "next.R@14",
            "next.R@15",
        ]),
        diagnostics: vec![],
        reads: vec![
            ("x", strings(&["a.R:1:1"]), Some(String::from("1"))),
            ("y", strings(&["a.R:2:1"]), Some(String::from("2"))),
            ("z", strings(&["config.R:2:1"]), Some(String::from("3"))),
            (
                "p",
                strings(&["config.R:1:1"]),
                Some(String::from("\"new.R\"")),
            ),
            ("q", strings(&["main.R:4:1"]), None),
        ],
        caller_references: strings(&["main.R:1:1"]),
        config_references: strings(&["config.R:1:1", "main.R:6:8", "main.R:11:1"]),
        caller_rename: Ok(strings(&["main.R:1:1"])),
        config_rename: Ok(strings(&["config.R:1:1", "main.R:6:8", "main.R:11:1"])),
    };
    let refused = BootAnswers {
        sources: strings(&["a.R@3", "old.R@6", "tail.R@7", "next.R@15"]),
        diagnostics: strings(&["AnalysisLimit at main.R:4:6"]),
        reads: vec![
            ("x", strings(&["a.R:1:1"]), Some(String::from("1"))),
            ("y", strings(&["a.R:2:1"]), Some(String::from("2"))),
            ("z", vec![], None),
            (
                "p",
                strings(&["main.R:1:1"]),
                Some(String::from("\"old.R\"")),
            ),
            ("q", strings(&["main.R:4:1"]), None),
        ],
        caller_references: strings(&["main.R:1:1", "main.R:6:8", "main.R:11:1"]),
        config_references: strings(&["config.R:1:1"]),
        caller_rename: Err(limit_error("main.R:4:6")),
        config_rename: Err(limit_error("main.R:4:6")),
    };
    assert_eq!(boot_answers(BOOT, None), unrestricted);
    assert_eq!(boot_answers(BOOT, Some(u32::MAX)), unrestricted);
    assert_eq!(boot_answers(BOOT, Some(4)), refused);

    let padding = " ".repeat(33 * 1024);
    let oversized = BOOT
        .replacen(
            "\"ok.R\" }\n",
            &format!("\"ok.R\" }}; big <- function(f) {{ source(f); \"ok.R\"{padding} }}\n"),
            1,
        )
        .replacen("q <- boot(", "q <- big(", 1);
    let oversized_answers = BootAnswers {
        sources: strings(&["a.R@3", "old.R@6", "tail.R@7", "next.R@14", "next.R@15"]),
        ..refused
    };
    assert_eq!(boot_answers(&oversized, None), oversized_answers);
}

/// `main.R` links a definition to a use without mentioning `p` itself.
const NO_NAME_MAIN: &str =
    "boot <- function(f) source(f)\nboot(\"a.R\")\nboot(\"config.R\")\nsource(\"consumer.R\")\n";

fn guarded_scripts(main: &str) -> Vec<(&'static str, String)> {
    vec![
        ("main.R", main.to_string()),
        ("a.R", "x <- 1\ny <- 2\n".to_string()),
        ("config.R", "p <- 1\n".to_string()),
        ("consumer.R", "answer <- p\n".to_string()),
        ("other.R", "z <- 1\nz\n".to_string()),
    ]
}

fn workspace(scripts: &[(&str, String)]) -> (OakDatabase, Vec<File>) {
    let mut db = OakDatabase::new();
    let files: Vec<File> = scripts
        .iter()
        .map(|(name, text)| upsert(&mut db, name, text))
        .collect();
    place_in_workspace_scripts(&mut db, files.clone());
    (db, files)
}

fn offset_in(db: &OakDatabase, file: File, needle: &str) -> TextSize {
    let Some(start) = file.source_text(db).rfind(needle) else {
        panic!("Missing `{needle}`")
    };
    TextSize::from(start as u32)
}

/// Try the definition of `p`, its use in `consumer.R` and an unrelated `z`.
fn guarded_renames(db: &OakDatabase, files: &[File]) -> [Result<Vec<String>, String>; 3] {
    let [_, _, config, consumer, other] = files else {
        panic!("Expected five scripts")
    };
    [
        renamed(db, *config, TextSize::from(0)),
        renamed(db, *consumer, offset_in(db, *consumer, "p")),
        renamed(db, *other, TextSize::from(0)),
    ]
}

/// Skipping `boot("config.R")` hides the only link between `p` and its
/// use in `consumer.R`. Renaming the definition alone would break that use.
/// Removing the earlier call that spent the allowance restores the link.
#[test]
fn test_a_refusal_blocks_every_rename_until_its_cause_is_removed() {
    let _allowance = limit_expansion_allowance(4);
    let (mut db, files) = workspace(&guarded_scripts(NO_NAME_MAIN));
    let refused = Err(limit_error("main.R:3:1"));
    assert_eq!(guarded_renames(&db, &files), [
        refused.clone(),
        refused.clone(),
        refused
    ]);

    let recovered = NO_NAME_MAIN.replacen("boot(\"a.R\")\n", "", 1);
    upsert(&mut db, "main.R", &recovered);
    assert_eq!(guarded_renames(&db, &files), [
        Ok(strings(&["config.R:1:1", "consumer.R:1:11"])),
        Ok(strings(&["consumer.R:1:11", "config.R:1:1"])),
        Ok(strings(&["other.R:1:1", "other.R:2:1"])),
    ]);
}

/// An edit between [`prepare_rename()`] and [`rename()`] can introduce a
/// limit. A cursor on a literal still gets `Ok(None)`, not a limit error.
#[test]
fn test_rename_checks_the_limit_again_after_prepare() {
    let _allowance = limit_expansion_allowance(4);
    let recovered = NO_NAME_MAIN.replacen("boot(\"a.R\")\n", "", 1);
    let (mut db, files) = workspace(&guarded_scripts(&recovered));
    let config = files[2];
    let prepared = prepare_rename(&db, config, TextSize::from(0)).map_err(|err| err.to_string());
    assert_eq!(
        prepared,
        Ok(Some((
            TextRange::at(TextSize::from(0), TextSize::of("p")),
            String::from("p")
        )))
    );

    upsert(&mut db, "main.R", NO_NAME_MAIN);
    let refused = limit_error("main.R:3:1");
    assert_eq!(
        renamed(&db, config, TextSize::from(0)),
        Err(refused.clone())
    );
    let prepared = prepare_rename(&db, config, TextSize::from(0)).map_err(|err| err.to_string());
    assert_eq!(prepared, Err(refused));
    let literal = offset_in(&db, config, "1");
    let prepared = prepare_rename(&db, config, literal).map_err(|err| err.to_string());
    assert_eq!(prepared, Ok(None));
}

/// A single 33 KiB body exceeds the 32 KiB limit. Two 20 KiB bodies
/// exceed it together whether the inner call is in an argument or in
/// the outer body.
#[test]
fn test_each_byte_limit_blocks_rename() {
    let padding = " ".repeat(20 * 1024);
    let big = " ".repeat(33 * 1024);
    let owner = format!("load <- function(f) {{ source(f){big} }}\nload(\"config.R\")\n");
    let shared = format!(
        "own <- function(x) {{ x{padding} }}\nload <- function(f) {{ source(f){padding} }}\nown(load(\"config.R\"))\n"
    );
    let nested = format!(
        "load <- function(f) {{ source(f){padding} }}\nouter <- function() {{ load(\"config.R\"){padding} }}\nouter()\n"
    );
    for (main, location) in [
        (owner, "main.R:2:1"),
        (shared, "main.R:3:5"),
        (nested, "main.R:2:23"),
    ] {
        let (db, files) = workspace(&guarded_scripts(&main));
        assert_eq!(
            renamed(&db, files[2], TextSize::from(0)),
            Err(limit_error(location))
        );
    }
}

/// `d1()` through `d{depth}()` are active when the last one calls
/// `boot()`. Eight active bodies refuse the ninth, which hides the link
/// between `config.R`'s `p` and its use, so rename refuses in both
/// directions. With seven, rename links both sites.
#[test]
fn test_the_depth_limit_blocks_rename() {
    let main = |depth: usize| -> String {
        let chain: String = (1..depth)
            .map(|level| format!("d{level} <- function() d{}()\n", level + 1))
            .collect();
        format!(
            "boot <- function(f) source(f)\n{chain}d{depth} <- function() boot(\"config.R\")\nd1()\nsource(\"consumer.R\")\n"
        )
    };
    let (db, files) = workspace(&guarded_scripts(&main(7)));
    assert_eq!(guarded_renames(&db, &files), [
        Ok(strings(&["config.R:1:1", "consumer.R:1:11"])),
        Ok(strings(&["consumer.R:1:11", "config.R:1:1"])),
        Ok(strings(&["other.R:1:1", "other.R:2:1"])),
    ]);

    let (db, files) = workspace(&guarded_scripts(&main(8)));
    let refused = Err(limit_error("main.R:9:18"));
    assert_eq!(guarded_renames(&db, &files), [
        refused.clone(),
        refused.clone(),
        refused
    ]);
}

/// The open buffer counts as a workspace file even outside every root.
/// The unresolved `a.R` costs two units, so `h(2)` blocks rename until
/// the buffer closes.
#[test]
fn test_an_orphan_buffer_blocks_rename_while_open() {
    let _allowance = limit_expansion_allowance(2);
    let (mut db, files) = workspace(&[("main.R", "z <- 1\nz\n".to_string())]);
    let scratch = FilePath::from_url(&workspace_url("scratch.R"));
    db.upsert_editor(
        scratch.clone(),
        "h <- function(n) source('a.R')\nh(1)\nh(2)\n".to_string(),
    );
    assert_eq!(
        renamed(&db, files[0], TextSize::from(0)),
        Err(limit_error("scratch.R:3:1"))
    );

    db.close_editor(&scratch);
    assert_eq!(
        renamed(&db, files[0], TextSize::from(0)),
        Ok(strings(&["main.R:1:1", "main.R:2:1"]))
    );
}

// == Files rebuilt without imports ==

fn rebuilt_error(file: &str) -> String {
    format!(
        "Can't rename: Oak found a loading cycle and analyzed {file} without imports. It may have missed definitions."
    )
}

fn analysis_limit(db: &OakDatabase) -> Option<(String, AnalysisLimitReason)> {
    let limit = workspace_analysis_limit(db)?;
    let name = limit.file.path(db).file_name().unwrap_or_default();
    Some((name.to_string(), limit.reason))
}

fn findings(db: &OakDatabase, file: File) -> Vec<String> {
    file.diagnostics(db)
        .iter()
        .map(|finding| match finding {
            DiagnosticFinding::AnalysisLimit(AnalysisLimitFinding::Denied { call }) => {
                format!("Denied at {}", site(db, file, *call))
            },
            _ => format!("{finding:?}"),
        })
        .collect()
}

const REBUILT: &str = "AnalysisLimit(RebuiltWithoutImports { loader: None })";

/// `boot("a.R")` costs three units for one operation, one target and one
/// export. R then loads `config.R`, which changes `p` from `init` to
/// `"new.R"` before `source(p)` runs.
fn stale_path_main(init: &str) -> String {
    format!(
        "p <- \"{init}\"\nboot <- function(f) source(f)\nboot(\"a.R\")\nboot(\"config.R\")\nsource(p)\n"
    )
}

fn stale_path_workspace(init: &str, extra: &[(&str, &str)]) -> (OakDatabase, Vec<File>) {
    let main = stale_path_main(init);
    let mut scripts = vec![
        ("main.R", main),
        ("a.R", "x <- 1L\n".to_string()),
        ("config.R", "p <- \"new.R\"\n".to_string()),
        ("new.R", "result <- 2L\n".to_string()),
    ];
    scripts.extend(extra.iter().map(|(name, text)| (*name, text.to_string())));
    workspace(&scripts)
}

/// Try both definitions of `p`, in `main.R` and `config.R`.
fn stale_path_renames(db: &OakDatabase, files: &[File]) -> [Result<Vec<String>, String>; 2] {
    [
        renamed(db, files[0], TextSize::from(0)),
        renamed(db, files[2], TextSize::from(0)),
    ]
}

/// With the default allowance, `source(p)` reads `p` from `config.R`.
/// With three units, Oak skips `boot("config.R")` and follows the old
/// path back to `main.R`.
///
/// The rebuild doesn't recognize the bare `source()` calls, so it spends
/// no expansion units and refuses no helper calls. The rebuild alone
/// must still block rename from either definition of `p`.
#[test]
fn test_a_stale_path_cycle_interrupts_the_analysis() {
    let (db, files) = stale_path_workspace("main.R", &[]);
    assert_eq!(analysis_limit(&db), None);
    assert_eq!(stale_path_renames(&db, &files), [
        Ok(strings(&["main.R:1:1"])),
        Ok(strings(&["config.R:1:1", "main.R:5:8"])),
    ]);

    let _allowance = limit_expansion_allowance(3);
    let (db, files) = stale_path_workspace("main.R", &[]);
    assert_eq!(
        analysis_limit(&db),
        Some((
            String::from("main.R"),
            AnalysisLimitReason::RebuiltWithoutImports
        ))
    );
    assert_eq!(findings(&db, files[0]), [REBUILT]);
    let refused = Err(rebuilt_error("main.R"));
    assert_eq!(stale_path_renames(&db, &files), [refused.clone(), refused]);
}

/// Both files report the rebuild. The rename error must name whichever
/// file [`workspace_analysis_limit()`] returns first.
#[test]
fn test_an_indirect_stale_path_cycle_interrupts_the_analysis() {
    let old = [("old.R", "source(\"main.R\")\n")];
    let (db, files) = stale_path_workspace("old.R", &old);
    assert_eq!(analysis_limit(&db), None);
    assert_eq!(stale_path_renames(&db, &files), [
        Ok(strings(&["main.R:1:1"])),
        Ok(strings(&["config.R:1:1", "main.R:5:8"])),
    ]);

    let _allowance = limit_expansion_allowance(3);
    let (db, files) = stale_path_workspace("old.R", &old);
    assert_eq!(findings(&db, files[0]), [REBUILT]);
    assert_eq!(findings(&db, files[4]), [REBUILT]);
    let Some((name, reason)) = analysis_limit(&db) else {
        panic!("Expected an analysis limit")
    };
    assert!(name == "main.R" || name == "old.R");
    assert_eq!(reason, AnalysisLimitReason::RebuiltWithoutImports);
    let refused = Err(rebuilt_error(&name));
    assert_eq!(stale_path_renames(&db, &files), [refused.clone(), refused]);
}

/// Removing `boot("a.R")` leaves enough allowance to follow `config.R`.
/// The path then leads to `new.R` instead of back to `main.R`.
#[test]
fn test_a_stale_path_cycle_clears_once_its_cause_is_removed() {
    let _allowance = limit_expansion_allowance(3);
    let (mut db, files) = stale_path_workspace("main.R", &[]);
    assert_eq!(
        renamed(&db, files[2], TextSize::from(0)),
        Err(rebuilt_error("main.R"))
    );

    let recovered = stale_path_main("main.R").replacen("boot(\"a.R\")\n", "", 1);
    upsert(&mut db, "main.R", &recovered);
    assert_eq!(analysis_limit(&db), None);
    assert_eq!(findings(&db, files[0]), Vec::<String>::new());
    assert_eq!(stale_path_renames(&db, &files), [
        Ok(strings(&["main.R:1:1"])),
        Ok(strings(&["config.R:1:1", "main.R:4:8"])),
    ]);
}

/// A loading cycle alone blocks rename, even in an unrelated file.
#[test]
fn test_an_ordinary_cycle_interrupts_the_analysis() {
    let (db, files) = workspace(&[
        ("a.R", "source(\"b.R\")\nx <- 1\nx\n".to_string()),
        ("b.R", "source(\"a.R\")\n".to_string()),
        ("other.R", "z <- 1\nz\n".to_string()),
    ]);
    assert_eq!(findings(&db, files[0]), [REBUILT]);
    assert_eq!(findings(&db, files[1]), [REBUILT]);
    let Some((name, reason)) = analysis_limit(&db) else {
        panic!("Expected an analysis limit")
    };
    assert!(name == "a.R" || name == "b.R");
    assert_eq!(reason, AnalysisLimitReason::RebuiltWithoutImports);
    let refused = Err(rebuilt_error(&name));
    assert_eq!(
        renamed(&db, files[0], offset_in(&db, files[0], "x")),
        refused
    );
    assert_eq!(renamed(&db, files[2], TextSize::from(0)), refused);
}

// == Deferred reloads of the file ==

fn reload_error(file: &str, location: &str) -> String {
    format!(
        "Can't rename: the edit touches {file}, which can be affected by a reload at {location} that Oak skipped. Oak may have missed what the reload changes and which definitions the reloaded code reads."
    )
}

fn other_z() -> (&'static str, String) {
    ("other.R", "z <- 1\nz\n".to_string())
}

/// The offsets of each identifier `name` in `text`, skipping matches inside
/// longer names and right after a quote.
fn occurrences(text: &str, name: &str) -> Vec<TextSize> {
    let in_name = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.');
    text.match_indices(name)
        .filter(|(at, _)| {
            let before = text[..*at].chars().next_back();
            let after = text[at + name.len()..].chars().next();
            !in_name(before) && !in_name(after) && !matches!(before, Some('"' | '\''))
        })
        .map(|(at, _)| TextSize::from(at as u32))
        .collect()
}

/// The cursor location, whether `prepare_rename()` offers a rename there,
/// and the sites `rename()` edits.
type RenameAnswer = (String, Result<bool, String>, Result<Vec<String>, String>);

fn rename_answers(db: &OakDatabase, files: &[File], name: &str) -> Vec<RenameAnswer> {
    let mut answers = Vec::new();
    for &file in files {
        let text = file.source_text(db).clone();
        for offset in occurrences(&text, name) {
            let prepared = prepare_rename(db, file, offset)
                .map(|found| found.is_some())
                .map_err(|err| err.to_string());
            answers.push((
                site(db, file, TextRange::empty(offset)),
                prepared,
                renamed(db, file, offset),
            ));
        }
    }
    answers
}

/// Both rename errors should name the file at the cursor and the location
/// of the skipped reload, which can be in a different file.
fn refused_everywhere(
    db: &OakDatabase,
    files: &[File],
    name: &str,
    location: &str,
) -> Vec<RenameAnswer> {
    rename_answers(db, files, name)
        .into_iter()
        .map(|(at, ..)| {
            let file = at.split(':').next().unwrap_or_default().to_string();
            let error = reload_error(&file, location);
            (at, Err(error.clone()), Err(error))
        })
        .collect()
}

fn z_renamable() -> Vec<RenameAnswer> {
    let edits = Ok(strings(&["other.R:1:1", "other.R:2:1"]));
    ["other.R:1:1", "other.R:2:1"]
        .into_iter()
        .map(|at| (at.to_string(), Ok(true), edits.clone()))
        .collect()
}

/// Even a possible write to an unknown global name in `main.R` doesn't
/// connect `other.R` to the reload. Only known `source()` calls count.
#[test]
fn test_a_deferred_reload_leaves_unconnected_files_renamable() {
    let cases = [
        "f <- function() source(\"main.R\")\n",
        "local({\n  setHook(\"x\", function(...) source(\"main.R\"))\n})\n",
        "local({\n  nm <- readline()\n  assign(nm, 1, envir = globalenv())\n  setHook(\"x\", function(...) source(\"main.R\"))\n})\n",
    ];
    for main in cases {
        let (db, files) = workspace(&[("main.R", main.to_string()), other_z()]);
        assert_eq!((main, analysis_limit(&db)), (main, None));
        assert_eq!(
            (main, findings(&db, files[0])),
            (main, Vec::<String>::new())
        );
        assert_eq!(
            (main, rename_answers(&db, &files[1..], "z")),
            (main, z_renamable())
        );
    }
}

/// The first run enters `local()`, whose exit handler reloads `main.R` into
/// the block's environment. There `again` exists, so the reload prints the
/// private `x`, 2. `main.R` binds no name at top level, but renaming
/// `x <- 2` alone would leave `print(x)` reading an unbound `x`.
#[test]
fn test_a_reload_into_a_private_environment_blocks_rename() {
    let main = "if (exists(\"again\")) {\n  print(x)\n} else {\n  local({\n    again <- TRUE\n    x <- 2\n    on.exit(source(\"main.R\", local = TRUE))\n  })\n}\n";
    let (db, files) = workspace(&[("main.R", main.to_string()), other_z()]);
    let answers = rename_answers(&db, &files[..1], "x");
    assert_eq!(answers.len(), 2);
    assert_eq!(
        answers,
        refused_everywhere(&db, &files[..1], "x", "main.R:7:13")
    );
    assert_eq!(rename_answers(&db, &files[1..], "z"), z_renamable());
}

/// `driver.R` sources `main.R`, whose `print(x)` reads 1, then runs the
/// hook, which sources `a.R` and reloads `main.R`, so `print(x)` reads 2.
/// `main.R` binds no name, but renaming `a.R`'s `x` alone would make the
/// second print read 1.
#[test]
fn test_a_reload_that_reads_a_later_definition_blocks_rename() {
    let (db, files) = workspace(&[
        (
            "driver.R",
            "x <- 1\nsource(\"main.R\")\ngetHook(\"reload\")[[1]]()\n".to_string(),
        ),
        (
            "main.R",
            "print(x)\nsetHook(\"reload\", function() {\n  source(\"a.R\")\n  source(\"main.R\")\n}, action = \"replace\")\n".to_string(),
        ),
        ("a.R", "x <- 2\n".to_string()),
        other_z(),
    ]);
    let answers = rename_answers(&db, &files[..3], "x");
    assert_eq!(answers.len(), 3);
    assert_eq!(
        answers,
        refused_everywhere(&db, &files[..3], "x", "main.R:4:3")
    );
    assert_eq!(rename_answers(&db, &files[3..], "z"), z_renamable());
}

/// When `f()` runs, the reload of `main.R` restores `x <- 1` after `a.R`
/// set `x <- 2`, so `f()` returns 1. The read of `x` in `f` links only to
/// `a.R`. Renaming `x` there would also rename the read but not `x <- 1`.
/// That would make `f()` return 2, as would renaming `x <- 1` alone.
#[test]
fn test_a_deferred_reload_after_an_import_blocks_rename() {
    let main = "x <- 1\nf <- function() {\n  source(\"a.R\")\n  source(\"main.R\")\n  x\n}\n";
    let (db, files) = workspace(&[
        ("main.R", main.to_string()),
        ("a.R", "x <- 2\n".to_string()),
        other_z(),
    ]);
    let answers = rename_answers(&db, &files[..2], "x");
    assert_eq!(answers.len(), 3);
    assert_eq!(
        answers,
        refused_everywhere(&db, &files[..2], "x", "main.R:4:3")
    );
    assert_eq!(rename_answers(&db, &files[2..], "z"), z_renamable());
}

/// The exit handler of the eager `local()` runs at load, before
/// `result <- x`, and its reload restores `x <- 1`. Oak scans the handler
/// as deferred code, so the reload blocks rename in `main.R` and `a.R`
/// but not in `other.R`.
#[test]
fn test_a_reload_in_an_exit_handler_blocks_rename() {
    let main = "x <- 1\nif (!exists(\"loaded\")) {\n  loaded <- TRUE\n  source(\"a.R\")\n  local({ on.exit(source(\"main.R\")) })\n  result <- x\n}\n";
    let (db, files) = workspace(&[
        ("main.R", main.to_string()),
        ("a.R", "x <- 2\n".to_string()),
        other_z(),
    ]);
    let answers = rename_answers(&db, &files[..2], "x");
    assert_eq!(answers.len(), 3);
    assert_eq!(
        answers,
        refused_everywhere(&db, &files[..2], "x", "main.R:5:19")
    );
    assert_eq!(rename_answers(&db, &files[2..], "z"), z_renamable());
}

/// `main.R` binds nothing at top level, but its `assign()` to the global
/// environment writes `x`, which the reload restores after the hook's
/// `source("a.R")`. The refusal comes from the reload, not from the
/// string in `assign()`: rename from `a.R` refuses with the same reason.
#[test]
fn test_a_reload_restoring_a_global_write_blocks_rename() {
    let main = "local({\n  assign(\"x\", 1, envir = globalenv())\n  setHook(\"reload\", function() {\n    source(\"a.R\")\n    source(\"main.R\")\n    x\n  }, action = \"replace\")\n})\n";
    let (db, files) = workspace(&[
        ("main.R", main.to_string()),
        ("a.R", "x <- 2\n".to_string()),
        other_z(),
    ]);
    assert_eq!(analysis_limit(&db), None);
    let answers = rename_answers(&db, &files[..2], "x");
    assert_eq!(answers.len(), 2);
    assert_eq!(
        answers,
        refused_everywhere(&db, &files[..2], "x", "main.R:5:5")
    );
    assert_eq!(rename_answers(&db, &files[2..], "z"), z_renamable());
}

/// After `a.R` sets `x` to 2, the reload runs `setup.R` again. That's
/// why `consumer.R` prints 1 even though `run()` never sources `setup.R`
/// directly.
#[test]
fn test_a_deferred_reload_refuses_rename_in_connected_files() {
    let (db, files) = workspace(&[
        (
            "main.R",
            "source('setup.R')\nrun <- function() {source('a.R'); source('main.R'); source('consumer.R')}\n"
                .to_string(),
        ),
        ("setup.R", "x <- 1L\n".to_string()),
        ("a.R", "x <- 2L\n".to_string()),
        ("consumer.R", "print(x)\n".to_string()),
    ]);
    let answers = rename_answers(&db, &files, "x");
    assert_eq!(answers.len(), 3);
    assert_eq!(answers, refused_everywhere(&db, &files, "x", "main.R:2:35"));
}

/// `main.R` neither reads nor writes `x`. Oak still refuses to rename `x`
/// because `source()` calls link both `driver.R` and `data.R` to `main.R`
/// through `init.R`.
#[test]
fn test_a_deferred_reload_refuses_a_safe_rename_in_a_connected_file() {
    let (db, files) = workspace(&[
        ("main.R", "f <- function() source('main.R')\n".to_string()),
        ("init.R", "source('main.R')\n".to_string()),
        (
            "driver.R",
            "source('init.R')\nsource('data.R')\nx()\n".to_string(),
        ),
        ("data.R", "x <- function() 1L\n".to_string()),
    ]);
    let answers = rename_answers(&db, &files, "x");
    assert_eq!(answers.len(), 2);
    assert_eq!(answers, refused_everywhere(&db, &files, "x", "main.R:1:17"));
}

/// No `source()` call connects the files, so `prepare_rename()` succeeds
/// in `a.R`. The package namespace links `x()` to its use in `b.R`, so
/// `rename()` would also have to edit the file that reloads itself.
#[test]
fn test_a_site_in_a_reloading_package_file_blocks_rename() {
    let mut db = OakDatabase::new();
    let files = install_workspace_package_files(&mut db, "pkg", &[], &[
        ("a.R", "x <- function() 1L\n"),
        ("b.R", "value <- x()\nf <- function() source('R/b.R')\n"),
    ]);
    assert!(files[0].source_sites(&db).is_empty());
    let site_error = reload_error("R/b.R", "R/b.R:2:17");
    assert_eq!(rename_answers(&db, &files, "x"), vec![
        ("a.R:1:1".to_string(), Ok(true), Err(site_error.clone())),
        (
            "b.R:1:10".to_string(),
            Err(site_error.clone()),
            Err(site_error)
        ),
    ]);
}

/// Calling `outer()` at load time blocks rename throughout the workspace.
/// Sourcing `other.R` instead blocks rename there by connecting it to the
/// deferred reload in `main.R`.
#[test]
fn test_rename_in_another_file_follows_edits_to_the_reloading_file() {
    let main = "outer <- function() { f <- function() source('main.R'); f() }\n";
    let (mut db, files) = workspace(&[
        ("main.R", main.to_string()),
        ("other.R", "x <- 1L\nx\n".to_string()),
    ]);
    let editable = Ok(strings(&["other.R:1:1", "other.R:2:1"]));
    let rows = [
        ("", editable.clone()),
        ("outer()\n", Err(rebuilt_error("main.R"))),
        ("", editable.clone()),
        (
            "source('other.R')\n",
            Err(reload_error("other.R", "main.R:1:39")),
        ),
        ("", editable),
    ];
    for (appended, expected) in rows {
        upsert(&mut db, "main.R", &format!("{main}{appended}"));
        assert_eq!(
            (appended, renamed(&db, files[1], TextSize::from(0))),
            (appended, expected)
        );
    }
}

/// Calling `g()` would reload `main.R`, so Oak should refuse the rename.
/// It allows it because the scan of the uncalled body doesn't pass
/// `'main.R'` to `f()`, leaving `source(p)` unresolved.
#[test]
fn test_a_reload_through_a_parameter_in_an_uncalled_body_allows_rename() {
    let main = "f <- function(p) source(p)\ng <- function() f('main.R')\nx <- 1\nx\n";
    let (db, files) = workspace(&[("main.R", main.to_string())]);
    assert_eq!(
        renamed(&db, files[0], offset_in(&db, files[0], "x <- 1")),
        Ok(strings(&["main.R:3:1", "main.R:4:1"]))
    );
}

/// Known gap. With `source(p, local = TRUE)`, Oak resolves `a.R` but
/// renames only the definition in `main.R`, leaving `x` unbound in
/// `print(x)`. It refuses a rename from `a.R`. Starting from either file
/// should rename both occurrences, as it does with a literal path.
#[test]
fn test_rename_misses_a_file_a_helper_sources_privately_through_a_parameter() {
    let answers = |path: &str| {
        let (db, files) = workspace(&[
            (
                "main.R",
                format!("x <- 2\nf <- function(p) source({path}, local = TRUE)\nf(\"a.R\")\n"),
            ),
            ("a.R", "print(x)\n".to_string()),
        ]);
        [
            renamed(&db, files[0], TextSize::from(0)),
            renamed(&db, files[1], offset_in(&db, files[1], "x")),
        ]
    };
    assert_eq!(answers("\"a.R\""), [
        Ok(strings(&["main.R:1:1", "a.R:1:7"])),
        Ok(strings(&["a.R:1:7", "main.R:1:1"])),
    ]);
    assert_eq!(answers("p"), [
        Ok(strings(&["main.R:1:1"])),
        Err("Can't rename: symbol has no binding in the workspace.".to_string()),
    ]);
}

/// Known gap. `print(x)` in `a.R` reads the `x` that `f()` sets to 1.
/// Renaming that local `x` should edit `a.R`, but Oak skips it with both
/// forms of the path. With a literal path, Oak edits `a.R` when renaming
/// the global `x` instead, which makes R print 2 instead of 1.
#[test]
fn test_rename_misses_the_private_binding_a_sourced_file_reads() {
    let answers = |path: &str| {
        let main = format!(
            "x <- 2\nf <- function(p) {{\n  x <- 1\n  source({path}, local = TRUE)\n}}\nf(\"a.R\")\nx\n"
        );
        let (db, files) = workspace(&[("main.R", main), ("a.R", "print(x)\n".to_string())]);
        [
            renamed(&db, files[0], TextSize::from(0)),
            renamed(&db, files[0], offset_in(&db, files[0], "x <- 1")),
        ]
    };
    let private = Ok(strings(&["main.R:3:3"]));
    assert_eq!(answers("\"a.R\""), [
        Ok(strings(&["main.R:1:1", "main.R:7:1", "a.R:1:7"])),
        private.clone(),
    ]);
    assert_eq!(answers("p"), [
        Ok(strings(&["main.R:1:1", "main.R:7:1"])),
        private
    ]);
}

/// `reload()` captures the frame of `f()`, so the reloaded `main.R` can
/// read the `x` that `a.R` defined there. Oak blocks rename in both files
/// even when only evaluating `f("a.R")` reveals the path. This also blocks
/// a rename of `y`, which the reload never reads.
///
/// If `local()` might be `identity()`, Oak can't tell whether `a.R` runs
/// in a new frame or in the frame of `f()`. In the `bquote()` case, the
/// first call to `f()` quotes `source()`. The second evaluates it because
/// `bquote` now names `identity()`.
#[test]
fn test_a_reload_after_a_private_source_blocks_rename() {
    let load = "reload <- f(\"a.R\")";
    let twice = "f(\"a.R\")\n  bquote <- identity\n  reload <- f(\"a.R\")";
    for (source, load) in [
        ("source(\"a.R\", local = TRUE)", load),
        ("source(p, local = TRUE)", load),
        (
            "if (k) local <- identity; local(source(p, local = TRUE))",
            load,
        ),
        ("bquote({ source(p, local = TRUE); .(1) })", twice),
    ] {
        let (db, files) = workspace(&[
            ("main.R", reloading_main(source, load)),
            ("a.R", "x <- 2\ny <- 3\n".to_string()),
            ("driver.R", reload_driver()),
            other_z(),
        ]);
        for name in ["x", "y"] {
            let answers = rename_answers(&db, &files[..3], name);
            assert_eq!((source, answers.is_empty()), (source, false));
            assert_eq!(
                (source, answers),
                (
                    source,
                    refused_everywhere(&db, &files[..3], name, "main.R:8:16")
                )
            );
        }
        assert_eq!(rename_answers(&db, &files[3..], "z"), z_renamable());
    }
}

/// Known gap. Oak doesn't track the environment `e`, so it renames `x`
/// only in `a.R`. It should refuse because the reload reads `x` from `e`.
/// After the rename, `print(x)` finds `x` in `driver.R` instead and prints
/// 1 rather than 2.
#[test]
fn test_rename_misses_a_reload_after_a_source_into_an_environment() {
    let main = "if (exists(\"again\")) {\n  print(x)\n} else {\n  f <- function() {\n    e <- new.env()\n    source(\"a.R\", local = e)\n    e$again <- TRUE\n    function() source(\"main.R\", local = e)\n  }\n  reload <- f()\n}\n";
    let (db, files) = workspace(&[
        ("main.R", main.to_string()),
        ("a.R", "x <- 2\n".to_string()),
        ("driver.R", reload_driver()),
    ]);
    assert_eq!(
        renamed(&db, files[1], TextSize::from(0)),
        Ok(strings(&["a.R:1:1"]))
    );
}

/// The reload runs in the frame of `reload()`. It finds `again` in the
/// enclosing frame of `f()`, so it reads `x` instead of calling `f()` again.
fn reloading_main(source: &str, load: &str) -> String {
    format!(
        "if (exists(\"again\")) {{\n  print(x)\n}} else {{\n  . <- identity\n  f <- function(p) {{\n    {source}\n    again <- TRUE\n    function() source(\"main.R\", local = TRUE)\n  }}\n  {load}\n}}\n"
    )
}

fn reload_driver() -> String {
    "k <- TRUE\nx <- 1\nsource(\"main.R\")\nreload()\n".to_string()
}

/// Defining `g()` must not trigger a rebuild that would erase the earlier
/// refusal of `boot("config.R")`. The rename error points to that call,
/// not the skipped reload in `g()`.
#[test]
fn test_a_body_that_sources_its_own_file_keeps_a_denial() {
    let main = format!("{BOOT}g <- function() source(\"main.R\")\n");
    let answers = boot_answers(&main, Some(4));
    assert_eq!(
        answers.diagnostics,
        strings(&["AnalysisLimit at main.R:4:6"])
    );
    assert_eq!(answers.caller_rename, Err(limit_error("main.R:4:6")));
    assert_eq!(answers.config_rename, Err(limit_error("main.R:4:6")));
}

/// Unlike the expansion cost of a bare `source()` call, the size of
/// `big()` doesn't change on rebuild. Both scans refuse `big("config.R")`,
/// so the finding and rename error point to that call, not the file start.
#[test]
fn test_a_denial_that_survives_a_rebuild_is_the_only_explanation() {
    let padding = " ".repeat(33 * 1024);
    let main = format!(
        "p <- \"main.R\"\nboot <- function(f) source(f)\nbig <- function(f) {{ source(f){padding} }}\nboot(\"a.R\")\nbig(\"config.R\")\nsource(p)\n"
    );
    let (db, files) = workspace(&[
        ("main.R", main),
        ("a.R", "x <- 1L\n".to_string()),
        ("config.R", "p <- \"new.R\"\n".to_string()),
        ("new.R", "result <- 2L\n".to_string()),
    ]);
    // The rebuild resolves no `source()` call, not even `boot("a.R")`.
    assert!(files[0]
        .source_sites(&db)
        .iter()
        .all(|source| source.target().is_none()));
    assert_eq!(findings(&db, files[0]), ["Denied at main.R:5:1"]);
    let Some((name, AnalysisLimitReason::Denied(_))) = analysis_limit(&db) else {
        panic!("Expected a denial")
    };
    assert_eq!(name, "main.R");
    assert_eq!(
        renamed(&db, files[2], TextSize::from(0)),
        Err(limit_error("main.R:5:1"))
    );
}

/// After the oversized call is removed, rename still fails but the error
/// must now identify a file in the independent cycle.
#[test]
fn test_each_reason_holds_until_it_is_resolved() {
    let padding = " ".repeat(33 * 1024);
    let denying = format!("load <- function(f) {{ source(f){padding} }}\nload(\"x.R\")\n");
    let (mut db, files) = workspace(&[
        ("deny.R", denying),
        ("a.R", "source(\"b.R\")\n".to_string()),
        ("b.R", "source(\"a.R\")\n".to_string()),
        ("other.R", "z <- 1\nz\n".to_string()),
    ]);
    assert_eq!(findings(&db, files[0]), ["Denied at deny.R:2:1"]);
    assert_eq!(findings(&db, files[1]), [REBUILT]);
    assert_eq!(findings(&db, files[2]), [REBUILT]);
    assert_eq!(
        renamed(&db, files[3], TextSize::from(0)),
        Err(limit_error("deny.R:2:1"))
    );

    upsert(&mut db, "deny.R", "y <- 1\n");
    assert_eq!(findings(&db, files[0]), Vec::<String>::new());
    assert_eq!(findings(&db, files[1]), [REBUILT]);
    let Some((name, _)) = analysis_limit(&db) else {
        panic!("Expected an analysis limit")
    };
    assert_eq!(
        renamed(&db, files[3], TextSize::from(0)),
        Err(rebuilt_error(&name))
    );

    upsert(&mut db, "b.R", "w <- 1\n");
    assert_eq!(analysis_limit(&db), None);
    assert_eq!(
        renamed(&db, files[3], TextSize::from(0)),
        Ok(strings(&["other.R:1:1", "other.R:2:1"]))
    );
}
