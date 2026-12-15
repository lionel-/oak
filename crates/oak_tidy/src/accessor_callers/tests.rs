use std::path::Path;

use super::crate_dirs_in;
use super::read_sources;
use super::render_report;
use super::Accessor;
use super::CallerReport;
use super::BROAD_ACCESSORS;
use super::INDEX_ACCESSORS;

/// Inference needs `PackageResolution::value()`. Navigation sites can
/// have different signatures from the shipped declarations. Only the
/// request-time resolver may ask oak_db to project a walk to sites. No
/// module in oak_types reads package sites directly.
#[test]
fn inference_does_not_read_package_sites() {
    const SITES: CallerReport = CallerReport {
        title: "package navigation in oak_types",
        accessors: &[
            Accessor::with_method_args("sites", 1),
            Accessor::with_method_args("resolve", 3),
        ],
        skipped_crates: &[],
    };
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let files = read_sources(&crates, &[crates.join("oak_types")]);
    assert_eq!(
        render_report(&files, &SITES),
        "== package navigation in oak_types =="
    );
    const RESOLUTION: CallerReport = CallerReport {
        title: "navigation in inference",
        accessors: &[
            Accessor::named("resolve_at"),
            Accessor::named("resolve_variable_at"),
            Accessor::named("resolve_uses_of"),
            Accessor::named("suppliers_at"),
        ],
        skipped_crates: &[],
    };
    let mut inference = files;
    inference.retain(|(path, _)| path != "oak_types/src/resolver.rs");
    assert_eq!(
        render_report(&inference, &RESOLUTION),
        "== navigation in inference =="
    );
}

/// The resolver supplies the classifier. Inference prepares value walks,
/// and help explicitly asks for a supplier report without skipping scalars.
#[test]
fn lookup_boundaries() {
    const LOOKUP: CallerReport = CallerReport {
        title: "lookup outside oak_db",
        accessors: &[
            Accessor::named("cursor_lookup"),
            Accessor::named("use_lookup"),
            Accessor::named("walk_values"),
            Accessor::named("resolve_with"),
            Accessor::named("suppliers_with"),
            Accessor::named("suppliers_without_skipping"),
        ],
        skipped_crates: &["oak_db"],
    };
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut dirs = crate_dirs_in(&crates);
    dirs.push(crates.join("../editors/zed"));
    let files = read_sources(&crates, &dirs);
    assert_eq!(
        render_report(&files, &LOOKUP),
        "\
== lookup outside oak_db ==
oak_ide/src/name_resolution.rs: resolve_name -> cursor_lookup
oak_ide/src/name_resolution.rs: resolve_name -> suppliers_without_skipping
oak_types/src/place_load.rs: fold_lookup -> walk_values
oak_types/src/place_load.rs: place_load -> use_lookup
oak_types/src/resolver.rs: Resolver::resolve -> resolve_with
oak_types/src/resolver.rs: Resolver::resolve_at -> cursor_lookup
oak_types/src/resolver.rs: Resolver::resolve_uses_of -> use_lookup
oak_types/src/resolver.rs: Resolver::suppliers_at -> cursor_lookup
oak_types/src/resolver.rs: Resolver::suppliers_at -> suppliers_with
oak_types/src/resolver.rs: assert_lookup_paths -> suppliers_with
oak_types/src/resolver.rs: assert_lookup_paths -> use_lookup"
    );
}

fn report(files: &[(&str, &str)]) -> String {
    report_of(files, &BROAD_ACCESSORS)
}

fn report_of(files: &[(&str, &str)], report: &CallerReport) -> String {
    let owned: Vec<(String, String)> = files
        .iter()
        .map(|(rel_path, source)| (rel_path.to_string(), source.to_string()))
        .collect();
    render_report(&owned, report)
}

const EMPTY_REPORT: &str = "== broad accessor callers ==";

#[test]
fn lists_index_callers_outside_oak_db_and_oak_semantic() {
    let source = "\
fn place_load(db: &dyn Db, scope: Scope, use_id: UseId) {
    let bindings = scope.use_def_map(db).bindings_at_use(use_id);
    let symbols = scope.symbol_table(db);
    let root = scope.file(db).syntax_tree(db);
}
";
    let expected = "\
== semantic index callers ==
oak_types/src/place_load.rs: place_load -> symbol_table
oak_types/src/place_load.rs: place_load -> use_def_map";
    assert_eq!(
        report_of(
            &[
                ("oak_types/src/place_load.rs", source),
                ("oak_db/src/scope_queries.rs", source),
                ("oak_semantic/src/semantic_index.rs", source),
            ],
            &INDEX_ACCESSORS
        ),
        expected
    );
}

#[test]
fn tells_index_accessors_from_same_named_methods_by_argument_count() {
    let source = "\
fn place_load(db: &dyn Db, scope: Scope, bindings: &Bindings) {
    let ids = bindings.definitions();
}

fn print_types(db: &dyn Db, scope: Scope) {
    let definitions = scope.definitions(db);
}
";
    let expected = "\
== semantic index callers ==
oak_types/src/printer.rs: print_types -> definitions";
    assert_eq!(
        report_of(&[("oak_types/src/printer.rs", source)], &INDEX_ACCESSORS),
        expected
    );
}

#[test]
fn lists_method_call() {
    let source = "\
fn recognize(db: &dyn Db, file: File) {
    let root = file.syntax_tree(db);
}
";
    let expected = "\
== broad accessor callers ==
ide/src/foo.rs: recognize -> syntax_tree";
    assert_eq!(report(&[("ide/src/foo.rs", source)]), expected);
}

#[test]
fn lists_path_call() {
    let source = "\
fn recognize(db: &dyn Db, file: File) {
    let root = File::syntax_tree(file, db);
}
";
    let expected = "\
== broad accessor callers ==
ide/src/foo.rs: recognize -> syntax_tree";
    assert_eq!(report(&[("ide/src/foo.rs", source)]), expected);
}

#[test]
fn lists_function_reference() {
    let source = "\
fn recognize(db: &dyn Db, files: Vec<File>) {
    let roots = files.into_iter().map(File::syntax_tree);
    let roots = files.into_iter().map(<File>::syntax_tree);
}
";
    let expected = "\
== broad accessor callers ==
ide/src/foo.rs: recognize -> syntax_tree";
    assert_eq!(report(&[("ide/src/foo.rs", source)]), expected);
}

#[test]
fn lists_calls_inside_macros() {
    let source = "\
fn method_in_macro(db: &dyn Db, file: File) {
    log::trace!(\"{:?}\", file.syntax_tree(db));
}

fn path_in_macro(db: &dyn Db, file: File) {
    assert_eq!(File::syntax_tree(file, db), other);
}

fn field_in_macro(holder: Holder) {
    log::trace!(\"{:?}\", holder.syntax_tree);
}
";
    let expected = "\
== broad accessor callers ==
ide/src/foo.rs: method_in_macro -> syntax_tree
ide/src/foo.rs: path_in_macro -> syntax_tree";
    assert_eq!(report(&[("ide/src/foo.rs", source)]), expected);
}

#[test]
fn does_not_list_calls_inside_owning_crate() {
    let source = "\
fn classify(db: &dyn Db, file: File) {
    let root = file.syntax_tree(db);
}
";
    assert_eq!(
        report(&[("oak_db/src/identifier.rs", source)]),
        EMPTY_REPORT
    );
}

#[test]
fn does_not_list_same_name_non_calls_or_other_names() {
    let source = "\
fn other_names(db: &dyn Db, file: File, holder: Holder) {
    let number = \"1\".parse::<u32>();
    let parsed = file.parse(db);
    let tree = holder.syntax_tree;
    let syntax_tree = 1;
    let copy = syntax_tree;
    let text = file.syntax_tree_text(db);
    let built = syntax_tree(db);
}
";
    assert_eq!(report(&[("ide/src/foo.rs", source)]), EMPTY_REPORT);
}

#[test]
fn names_enclosing_method_and_closure() {
    let source = "\
impl<'db> Recognizer<'db> {
    fn context(&self, db: &dyn Db) {
        let root = self.file.syntax_tree(db);
    }
}

impl Handler for Server {
    fn handle(&self, db: &dyn Db) {
        self.files.iter().for_each(|file| {
            let root = file.syntax_tree(db);
        });
    }
}

fn outer(db: &dyn Db, file: File) {
    fn inner(db: &dyn Db, file: File) {
        let root = file.syntax_tree(db);
    }
}

mod nested {
    fn free(db: &dyn Db, file: File) {
        let root = file.syntax_tree(db);
    }
}
";
    let expected = "\
== broad accessor callers ==
ide/src/foo.rs: Recognizer::context -> syntax_tree
ide/src/foo.rs: Server::handle -> syntax_tree
ide/src/foo.rs: nested::free -> syntax_tree
ide/src/foo.rs: outer::inner -> syntax_tree";
    assert_eq!(report(&[("ide/src/foo.rs", source)]), expected);
}

#[test]
fn deduplicates_calls_within_one_function() {
    let source = "\
fn twice(db: &dyn Db, file: File) {
    let first = file.syntax_tree(db);
    let second = File::syntax_tree(file, db);
}
";
    let expected = "\
== broad accessor callers ==
ide/src/foo.rs: twice -> syntax_tree";
    assert_eq!(report(&[("ide/src/foo.rs", source)]), expected);
}

#[test]
fn skips_test_code() {
    let source = "\
#[cfg(test)]
mod tests {
    fn helper(db: &dyn Db, file: File) {
        let root = file.syntax_tree(db);
    }
}

#[test]
fn loose_test() {
    let root = file.syntax_tree(db);
}
";
    let test_file = "\
fn helper(db: &dyn Db, file: File) {
    let root = file.syntax_tree(db);
}
";
    assert_eq!(
        report(&[
            ("ide/src/foo.rs", source),
            ("ide/src/tests/support.rs", test_file),
            ("ide/src/foo/tests.rs", test_file),
        ]),
        EMPTY_REPORT
    );
}

#[test]
fn sorts_across_files() {
    let source = "\
fn caller(db: &dyn Db, file: File) {
    let root = file.syntax_tree(db);
}
";
    let expected = "\
== broad accessor callers ==
a/src/lib.rs: caller -> syntax_tree
b/src/lib.rs: caller -> syntax_tree";
    assert_eq!(
        report(&[("b/src/lib.rs", source), ("a/src/lib.rs", source)]),
        expected
    );
}
