//! Signature help, references and rename from a shared definition in a workspace of scripts.
//! Measure repeated requests after the workspace has been indexed.

use aether_path::FilePath;
use biome_text_size::TextSize;
use criterion::Criterion;
use oak_db::OakDatabase;
use oak_ide::find_references;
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
