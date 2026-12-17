//! Skipping a package search must not change anything the index publishes.

use std::collections::BTreeSet;
use std::fs;

use oak_package_metadata::namespace::Namespace;
use salsa::Setter;
use syn::visit::Visit;
use syn::LitStr;
use walkdir::WalkDir;

use super::attach_to_workspace;
use super::file_path;
use super::install_library;
use super::make_package;
use super::make_script;
use super::setup_workspace;
use super::DiagnosticKind;
use super::File;
use super::FileRevision;
use super::TestDb;

#[path = "../../../../oak_lsp/src/tests/fixtures.rs"]
mod fixtures;

pub(super) fn assert_same_index(db: &TestDb, file: File, full: &TestDb, other: File) {
    assert_eq!(
        file.semantic_index(db),
        other.semantic_index(full),
        "{}",
        file.source_text(db)
    );
    assert_eq!(
        file.diagnostics(db),
        other.diagnostics(full),
        "{}",
        file.source_text(db)
    );
}

#[test]
fn full_lookup_reaches_both_skipped_names() {
    let mut db = TestDb::new();
    let mut full = TestDb::with_full_package_lookup();
    let setup = |db: &mut TestDb| {
        install_library(db, &[(
            "relay",
            "export(identity, lapply)\nimportFrom(base, identity, lapply)",
            None,
            "",
        )]);
        make_script(db, "main.R", "relay::identity(1); relay::lapply(xs, print)")
    };
    let file = setup(&mut db);
    let other = setup(&mut full);
    assert_same_index(&db, file, &full, other);
    assert_eq!(db.executions_of("Package::declared_binding"), 0);
    assert_eq!(full.executions_of("Package::declared_binding"), 2);
}

const EVAL_CALLS: [&str; 4] = [
    "library(relay); do.call('eval', list(quote(x <- 1)))",
    "library(relay); lapply(exprs, 'eval')",
    "library(front); do.call('eval', list(quote(x <- 1)))",
    "library(front); lapply(exprs, eval)",
];

fn install_lookup_packages(db: &mut TestDb) {
    let front = install_library(db, &[
        ("front", "export(eval, lapply, source)", None, ""),
        (
            "relay",
            "export(eval, source)\nimportFrom(base, eval, source)",
            None,
            "",
        ),
        ("mask", "export(identity, lapply, evalq)", None, ""),
        (
            "wrapper",
            "export(lapply)\nimportFrom(base, lapply)",
            None,
            "",
        ),
        ("shiny", "export(reactive)", None, ""),
        ("rlang", "export(current_env, on_load)", None, ""),
    ])[0];
    front.set_has_lazy_data_index(db).to(true);
}

#[test]
fn indirect_eval_may_write_through_a_reexport_or_dataset_mask() {
    // R reaches base through relay or by skipping datasets in front. With
    // base's functions, do.call binds x in the file's frame and lapply
    // evaluates exprs in its own frame. Oak cannot rule out writes in either.
    let mut db = TestDb::new();
    install_lookup_packages(&mut db);
    let dynamic = EVAL_CALLS.map(|code| {
        let file = make_script(&mut db, "main.R", code);
        file.semantic_index(&db)
            .export_writes()
            .has_dynamic_exports()
    });
    assert_eq!(dynamic, [true; 4]);
}

#[test]
fn package_lookup_shortcuts_preserve_import_and_declaration_fixtures() -> anyhow::Result<()> {
    // Run the string literals as scripts in a shared workspace. The attach
    // parity table tests both lookup modes with each case's own packages,
    // loaders and stub overrides.
    let mut programs = Programs::default();
    for tests in [
        include_str!("../file_imports.rs"),
        include_str!("../file_imports_at.rs"),
        include_str!("../resolver.rs"),
        include_str!("../../../../oak_semantic/tests/integration/declarations.rs"),
    ] {
        programs.visit_file(&syn::parse_file(tests)?);
    }
    assert!(programs.0.len() >= 200);
    // A re-export or a dataset mask can lead R to base's eval even when
    // the argument names it only by a string.
    programs.0.extend(EVAL_CALLS.map(String::from));
    let setup = |db: &mut TestDb| {
        install_lookup_packages(db);
        setup_workspace(db, &[("a.R", "helper <- 'b.R'"), ("b.R", "v <- 1")]);
    };
    let mut db = TestDb::new();
    let mut full = TestDb::with_full_package_lookup();
    setup(&mut db);
    setup(&mut full);
    for code in programs.0 {
        let file = make_script(&mut db, "main.R", &code);
        let other = make_script(&mut full, "main.R", &code);
        assert_same_index(&db, file, &full, other);
    }
    Ok(())
}

#[derive(Default)]
struct Programs(BTreeSet<String>);

impl Visit<'_> for Programs {
    fn visit_lit_str(&mut self, literal: &LitStr) {
        let code = literal.value();
        if code.contains('(') || code.contains("<-") {
            self.0.insert(code);
        }
    }
}

#[test]
fn package_lookup_shortcuts_preserve_dplyr() -> anyhow::Result<()> {
    let Some(root) = fixtures::dplyr_for_test() else {
        return Ok(());
    };
    let namespace = Namespace::parse(&fs::read_to_string(root.join("NAMESPACE"))?)?;
    let mut sources = Vec::new();
    for entry in WalkDir::new(&root).sort_by_file_name() {
        let path = entry?.into_path();
        if path.extension().is_some_and(|ext| ext == "R") {
            sources.push((
                path.strip_prefix(&root)?.to_owned(),
                fs::read_to_string(path)?,
            ));
        }
    }
    assert_eq!(sources.len(), 219);
    let setup = |db: &mut TestDb| {
        let (package, _) = make_package(db, "dplyr", namespace.clone(), &[]);
        let mut files = Vec::new();
        let mut scripts = Vec::new();
        for (path, code) in &sources {
            let file = File::new(
                db,
                file_path(&format!("ws/dplyr/{}", path.display())),
                FileRevision::zero(),
                Some(code.clone()),
                Some(package),
            );
            if path.starts_with("R") {
                files.push(file);
            } else {
                scripts.push(file);
            }
        }
        package.set_source_files(db, files.clone());
        package.set_scripts(db).to(scripts.clone());
        attach_to_workspace(db, package);
        files.into_iter().chain(scripts)
    };
    let mut db = TestDb::new();
    let mut full = TestDb::with_full_package_lookup();
    for (file, other) in setup(&mut db).zip(setup(&mut full)) {
        assert_same_index(&db, file, &full, other);
        // Some scripts outside `R/` attach packages the test omits.
        for diagnostic in file.diagnostics(&db) {
            assert_eq!(
                diagnostic.kind(),
                DiagnosticKind::UninstalledPackage,
                "{}",
                file.path(&db)
            );
        }
    }
    Ok(())
}
