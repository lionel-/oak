//! Signature help, references and rename from a shared definition in a workspace of scripts.
//! Measure repeated requests after the workspace has been indexed.
//!
//! The `*.lookup` cases are a mixed workload over the same fixture. Each
//! caller passes the shared function bare to `lapply()` and names it in a
//! string to `do.call()`, so both reach it through a lookup the callee
//! declares. A third of the callers read the function itself, a third first
//! bind the name to a number, which makes the bare argument look the function
//! up instead, and a third bind the number on one branch only, which keeps
//! both answers.

use aether_path::FilePath;
use biome_text_size::TextSize;
use criterion::Criterion;
use oak_db::OakDatabase;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::rename;
use oak_ide::static_signature_help;
use oak_lsp::tests::utils::default_package;
use oak_lsp::tests::utils::write_sources;
use oak_lsp::tests::utils::DescriptionWriter;
use oak_lsp::tests::utils::NamespaceWriter;
use oak_scan::DbScan;
use tempfile::TempDir;

fn main() -> anyhow::Result<()> {
    const FILES: usize = 100;
    const CALLS: usize = 20;
    let mut criterion = Criterion::default().sample_size(10).configure_from_args();
    let mut group = criterion.benchmark_group("navigation");
    let dir = TempDir::new()?;
    let library = dir.path().join("library");
    let packages = ["first", "second", "third"];
    for name in packages {
        let path = library.join(name);
        DescriptionWriter::new()
            .package(name)
            .version("1.0.0")
            .write_installed(&path);
        NamespaceWriter::new().export("other").write(&path);
        write_sources(&path.join("R"), &[(
            "other.R",
            "other <- function(target) target()\n",
        )]);
    }
    let path = |name: &str| {
        FilePath::from_path_buf(dir.path().join(name))
            .unwrap_or_else(|| panic!("Invalid script path for {name}"))
    };
    for (case, shadow) in [("shared", false), ("shadow", true)] {
        let mut db = OakDatabase::new();
        db.set_library_paths(std::slice::from_ref(&library));
        let mut prelude = String::new();
        for name in packages {
            let package = default_package(&db, name).unwrap_or_else(|| panic!("Missing {name}"));
            db.set_package_sources(package, &library.join(name).join("R"));
            prelude.push_str(&format!("library({name})\n"));
        }
        prelude.push_str("source('defs.R')\nrun <- function() {\n");
        let defs = db.upsert_editor(path("defs.R"), "target <- function() 1\n".to_string());
        for index in 0..FILES {
            let mut script = prelude.clone();
            if shadow && index % 2 == 0 {
                script.push_str("target <- 1\n");
            }
            script.push_str(&"target()\n".repeat(CALLS));
            script.push_str("}\n");
            db.upsert_editor(path(&format!("caller{index}.R")), script);
        }
        // A missing literal name should rule out these files without
        // indexing their lambdas or interpreting ordinary string escapes.
        for index in 0..FILES {
            db.upsert_editor(
                path(&format!("other{index}.R")),
                r#"other <- \(x) paste(x, "\n")"#.to_owned(),
            );
        }
        let offset = TextSize::from(0);
        let references = || find_references(&db, defs, offset, true);
        let edits = || rename(&db, defs, offset, "renamed");
        let expected = 1 + CALLS * FILES;
        assert_eq!(references().len(), expected);
        assert_eq!(edits()?.len(), expected);
        group.bench_function(format!("references.{case}"), |bencher| {
            bencher.iter(references)
        });
        group.bench_function(format!("rename.{case}"), |bencher| bencher.iter(edits));
    }
    // Declared argument lookups. References and rename link every caller's
    // arguments; rename also links the callers' own numbers, which the bare
    // arguments read.
    const LOOKUP_FILES: usize = 60;
    let mut db = OakDatabase::new();
    db.set_library_paths(std::slice::from_ref(&library));
    let mut prelude = String::new();
    for name in packages {
        let package = default_package(&db, name).unwrap_or_else(|| panic!("Missing {name}"));
        db.set_package_sources(package, &library.join(name).join("R"));
        prelude.push_str(&format!("library({name})\n"));
    }
    prelude.push_str("source('defs.R')\nrun <- function() {\n");
    let defs = db.upsert_editor(path("defs.R"), "target <- function() 1\n".to_string());
    let calls = "lapply(xs, target)\ndo.call(\"target\", list())\n".repeat(CALLS / 2);
    let mut callers = Vec::new();
    for index in 0..LOOKUP_FILES {
        let local = ["", "target <- 1\n", "if (flag) target <- 1\n"][index % 3];
        let script = format!("{prelude}{local}{calls}}}\n");
        callers.push(db.upsert_editor(path(&format!("lookup{index}.R")), script));
    }
    for index in 0..FILES {
        db.upsert_editor(
            path(&format!("other{index}.R")),
            r#"other <- \(x) paste(x, "\n")"#.to_owned(),
        );
    }
    // Check which lookups apply. A function read needs no fallback; a
    // number makes the bare argument navigate to the function only; a
    // number on one branch keeps both. The string always looks up the
    // function.
    let target = (defs, TextSize::from(0));
    for (index, joined) in [(0, false), (1, false), (2, true)] {
        let file = callers[index];
        let text = file.source_text(&db);
        let offset_of = |needle: &str| {
            let start = text.find(needle).unwrap_or_else(|| panic!("No {needle}"));
            TextSize::from(start as u32)
        };
        let sites = |offset| {
            goto_definition(&db, file, offset)
                .into_iter()
                .map(|site| (site.file, site.focus_range.start()))
                .collect::<Vec<_>>()
        };
        let mut expected = vec![target];
        if joined {
            expected.insert(0, (file, offset_of("target <- 1")));
        }
        assert_eq!(sites(offset_of("target)")), expected);
        assert_eq!(sites(offset_of("\"target\"")), [target]);
    }
    let references = || find_references(&db, defs, TextSize::from(0), true);
    let edits = || rename(&db, defs, TextSize::from(0), "renamed");
    assert_eq!(references().len(), 1 + CALLS * LOOKUP_FILES);
    let renamed = edits()?;
    assert_eq!(
        renamed.len(),
        1 + CALLS * LOOKUP_FILES + 2 * LOOKUP_FILES / 3
    );
    // Which sites the rename edits, in one caller of each kind: every bare
    // argument and every string, and the caller's own number where it binds
    // one, which the bare arguments read. Renaming them all together keeps
    // the function each call selects.
    for (index, binds_number) in [(0, false), (1, true), (2, true)] {
        let file = callers[index];
        let text = file.source_text(&db);
        let starts = |needle: &str| {
            text.match_indices(needle)
                .map(|(start, _)| TextSize::from(start as u32))
                .collect::<Vec<_>>()
        };
        let mut expected: Vec<_> = starts("target)")
            .into_iter()
            .map(|start| (start, "renamed"))
            .chain(
                starts("\"target\"")
                    .into_iter()
                    .map(|start| (start, "\"renamed\"")),
            )
            .chain(
                starts("target <- 1")
                    .into_iter()
                    .filter(|_| binds_number)
                    .map(|start| (start, "renamed")),
            )
            .collect();
        expected.sort();
        assert_eq!(expected.len(), CALLS + usize::from(binds_number));
        let mut actual: Vec<_> = renamed
            .iter()
            .filter(|edit| edit.file == file)
            .map(|edit| (edit.range.start(), edit.new_text.as_str()))
            .collect();
        actual.sort();
        assert_eq!(actual, expected);
    }
    let in_defs: Vec<_> = renamed
        .iter()
        .filter(|edit| edit.file == defs)
        .map(|edit| (edit.range.start(), edit.new_text.as_str()))
        .collect();
    assert_eq!(in_defs, [(TextSize::from(0), "renamed")]);
    group.bench_function("references.lookup", |bencher| bencher.iter(references));
    group.bench_function("rename.lookup", |bencher| bencher.iter(edits));

    let mut db = OakDatabase::new();
    let prelude = "f <- function(x, y = 1) x + y\nrun <- function() { f <- 1; f(";
    let file = db.upsert_editor(path("signature.R"), format!("{prelude}) }}"));
    let cursor = TextSize::of(prelude);
    let signature = || static_signature_help(&db, file, cursor);
    let parameters = signature()
        .and_then(|help| help.parameters)
        .unwrap_or_default();
    assert_eq!(
        parameters
            .iter()
            .map(|parameter| parameter.label.as_str())
            .collect::<Vec<_>>(),
        ["x", "y = 1"]
    );
    group.bench_function("signature.shadow", |bencher| bencher.iter(signature));
    group.finish();
    criterion.final_summary();
    Ok(())
}
