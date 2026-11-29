use super::violations;

fn check(source: &str) -> Vec<String> {
    violations(&[("src/foo.rs".to_string(), source.to_string())])
}

#[test]
fn allows_listed_items() {
    let source = "\
use legacy_ide::diagnostics::{generate_diagnostics, workspace_environment_fixes};
use legacy_ide::diagnostics::DiagnosticsConfig::{self as Config};
use legacy_ide::folding_range::folding_range as folds;

fn f(config: legacy_ide::diagnostics::DiagnosticsConfig, db: &dyn legacy_ide::db::LegacyDb) {
    let config = Config::default();
    let config = legacy_ide::diagnostics::DiagnosticsConfig::default();
    workspace_environment_fixes();
    folds();
    legacy_ide::symbols::document_symbols();
    generate_diagnostics();
}
";
    assert_eq!(check(source), Vec::<String>::new());
}

#[test]
fn rejects_unlisted_use() {
    let source = "use legacy_ide::document_context::DocumentContext;";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::document_context::DocumentContext`"
    ]);
}

#[test]
fn rejects_unlisted_path() {
    let source = "fn f() { legacy_ide::coordinates::get_line(); }";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::coordinates::get_line`"
    ]);
}

#[test]
fn rejects_trait_imported_for_its_methods() {
    let source = "\
use legacy_ide::db::FileLegacyExt as _;

fn f(file: File, db: &dyn Db) { file.tree_sitter(db); }
";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::db::FileLegacyExt`"
    ]);
}

#[test]
fn rejects_module_import() {
    let source = "\
use legacy_ide::symbols;
use legacy_ide::indent::{self as ind};
";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::indent`",
        "src/foo.rs: `legacy_ide::symbols`",
    ]);
}

#[test]
fn rejects_crate_import() {
    assert_eq!(check("use legacy_ide;"), vec!["src/foo.rs: `legacy_ide`"]);
    assert_eq!(check("use ::legacy_ide as legacy;"), vec![
        "src/foo.rs: `legacy_ide`"
    ]);
    assert_eq!(check("use legacy_ide::{self as legacy};"), vec![
        "src/foo.rs: `legacy_ide`"
    ]);
}

#[test]
fn rejects_extern_crate() {
    let expected =
        vec!["src/foo.rs: `extern crate legacy_ide` (binds the crate under other paths)"];
    assert_eq!(check("extern crate legacy_ide;"), expected);
    assert_eq!(check("extern crate legacy_ide as legacy;"), expected);
}

#[test]
fn rejects_glob_import() {
    let source = "use legacy_ide::db::*;";
    assert_eq!(check(source), vec![
        "src/foo.rs: `use legacy_ide::db::*` (glob imports from `legacy_ide` can't be checked)"
    ]);
}

#[test]
fn rejects_raw_identifiers() {
    let source = "\
use r#legacy_ide::db::FileLegacyExt;

fn f() {
    r#legacy_ide::coordinates::get_line();
}
";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::coordinates::get_line`",
        "src/foo.rs: `legacy_ide::db::FileLegacyExt`",
    ]);
}

#[test]
fn rejects_legacy_ide_identifiers_in_macros() {
    for source in [
        "macro_rules! m { () => { use ::legacy_ide::coordinates; }; }",
        "macro_rules! m { () => { use legacy_ide::indent::IndentStyle::*; }; }",
        "m!(r#legacy_ide::indent::IndentStyle);",
    ] {
        assert_eq!(check(source), vec![
            "src/foo.rs: `legacy_ide` in a macro (import the item outside the macro)"
        ]);
    }
}

#[test]
fn allows_imported_items_in_macros() {
    let source = "\
use legacy_ide::diagnostics::DiagnosticsConfig;
m!(DiagnosticsConfig, \"legacy_ide\");
";
    assert!(check(source).is_empty());
}

#[test]
fn rejects_unlisted_item_in_qualified_self() {
    let source = "fn f() { <File as legacy_ide::db::FileLegacyExt>::tree_sitter(file, db); }";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::db::FileLegacyExt::tree_sitter`"
    ]);
}

#[test]
fn ignores_other_crates() {
    let source = "\
use crate::coordinates::get_line;
use other::legacy_ide::db::FileLegacyExt;

fn f() { crate::legacy_ide::db::FileLegacyExt::tree_sitter(); }
";
    assert_eq!(check(source), Vec::<String>::new());
}

#[test]
fn ignores_local_names_of_legacy_modules() {
    let source = "\
mod a {
    use std::path as symbols;
    fn f() { symbols::Path::new(); }
}
";
    assert_eq!(check(source), Vec::<String>::new());
}
