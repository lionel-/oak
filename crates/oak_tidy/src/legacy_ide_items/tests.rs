use super::violations;

fn check(source: &str) -> Vec<String> {
    violations(&[("src/foo.rs".to_string(), source.to_string())])
}

#[test]
fn allows_listed_items() {
    let source = "\
use legacy_ide::diagnostics::generate_diagnostics;
use legacy_ide::indent::{IndentStyle, IndentationConfig};
use legacy_ide::indent::IndentStyle::{self as Style, Space};
use legacy_ide::symbols::symbols as workspace_symbols;

fn f(config: legacy_ide::diagnostics::DiagnosticsConfig) {
    let style = IndentStyle::Space;
    let style = Style::Tab;
    workspace_symbols();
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
    assert!(r#legacy_ide::treesitter::NodeType::Comment == x);
}
";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::coordinates::get_line`",
        "src/foo.rs: `legacy_ide::db::FileLegacyExt`",
        "src/foo.rs: `legacy_ide::treesitter::NodeType::Comment`",
    ]);
}

#[test]
fn rejects_unlisted_path_in_macro() {
    let source = "\
fn f() {
    assert!(::legacy_ide::treesitter::NodeType::Comment == x);
}
";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::treesitter::NodeType::Comment`"
    ]);
}

#[test]
fn checks_imports_in_macro() {
    let source = "\
macro_rules! m {
    () => {
        use legacy_ide::db::{FileLegacyExt as _};
        use legacy_ide::{indent::{IndentStyle, IndentationConfig}, symbols};
        use legacy_ide::coordinates;
    };
}
";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::coordinates`",
        "src/foo.rs: `legacy_ide::db::FileLegacyExt`",
        "src/foo.rs: `legacy_ide::symbols`",
    ]);
}

#[test]
fn rejects_unparseable_group_in_macro() {
    let source = "m!(legacy_ide::db::{FileLegacyExt +});";
    assert_eq!(check(source), vec![
        "src/foo.rs: `legacy_ide::db::{...}` in a macro (can't be checked)"
    ]);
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
