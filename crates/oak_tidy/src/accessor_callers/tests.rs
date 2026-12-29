use std::path::Path;

use super::crate_dirs_in;
use super::read_sources;
use super::render_report;
use super::Accessor;
use super::CallerReport;
use super::BROAD_ACCESSORS;
use super::INDEX_ACCESSORS;

const PACKAGE_SITES: CallerReport = CallerReport {
    title: "package navigation in oak_semantic",
    accessors: &[
        Accessor::with_method_args("sites", 1),
        Accessor::with_method_args("resolve", 3),
    ],
    skipped_crates: &[],
};

const RAW_NAVIGATION: CallerReport = CallerReport {
    title: "raw navigation",
    accessors: &[
        Accessor::named("resolve_at"),
        Accessor::named("resolve_variable_at"),
        Accessor::named("resolve_uses_of"),
        Accessor::named("suppliers_at"),
    ],
    skipped_crates: &[],
};

/// The entry points of `name_sites.rs` and `pipe_operator.rs`, and the methods
/// that expose them.
const NAME_QUESTIONS: CallerReport = CallerReport {
    title: "questions about a name",
    accessors: &[
        Accessor::named("definition_targets"),
        Accessor::named("definition_targets_at"),
        Accessor::named("references"),
        Accessor::named("references_at"),
        Accessor::named("rename_cursor"),
        Accessor::named("rename_cursor_at"),
        Accessor::named("pipe_operator"),
    ],
    skipped_crates: &[],
};

/// Inference needs `PackageResolution::value()`. Navigation sites can
/// have different signatures from the shipped declarations. Only the
/// request-time resolver may ask oak_db to project a walk to sites.
///
/// Outside `resolver.rs`, only `name_sites.rs` and `pipe_operator.rs` may call
/// the raw navigation methods. `name_sites.rs` also reads package sites
/// directly. Only `SemanticModel` calls their entry points.
///
/// These reports check direct callers in non-test code in `oak_semantic`.
/// Before accepting a new caller, check that no inference query can reach it.
#[test]
fn inference_does_not_read_package_sites() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let files = read_sources(&crates, &[crates.join("oak_semantic")]);
    assert_eq!(
        render_report(&files, &PACKAGE_SITES),
        "\
== package navigation in oak_semantic ==
oak_semantic/src/name_sites.rs: definition_targets -> sites
oak_semantic/src/name_sites.rs: linked_uses -> resolve
oak_semantic/src/name_sites.rs: namespace_references -> resolve"
    );
    assert_eq!(
        render_report(&files, &NAME_QUESTIONS),
        "\
== questions about a name ==
oak_semantic/src/semantic_model.rs: SemanticModel::definition_targets_at -> definition_targets
oak_semantic/src/semantic_model.rs: SemanticModel::pipe_operator -> pipe_operator
oak_semantic/src/semantic_model.rs: SemanticModel::references_at -> references
oak_semantic/src/semantic_model.rs: SemanticModel::rename_cursor_at -> rename_cursor"
    );
    assert_eq!(
        render_report(&outside_resolver(files), &RAW_NAVIGATION),
        "\
== raw navigation ==
oak_semantic/src/name_sites.rs: definition_targets -> resolve_at
oak_semantic/src/name_sites.rs: linked_uses -> resolve_uses_of
oak_semantic/src/name_sites.rs: reaching_uses -> resolve_uses_of
oak_semantic/src/name_sites.rs: references -> resolve_at
oak_semantic/src/name_sites.rs: rename_cursor -> resolve_variable_at
oak_semantic/src/pipe_operator.rs: pipe_operator -> suppliers_at"
    );
}

/// The resolver defines the raw navigation methods and calls some of them.
fn outside_resolver(mut files: Vec<(String, String)>) -> Vec<(String, String)> {
    files.retain(|(path, _)| path != "oak_semantic/src/resolver.rs");
    files
}

/// Editor features ask `SemanticModel` for definition targets, references
/// or a rename cursor. At a bare argument, navigation can select the function
/// lookup alone while references and rename need both lookups.
/// Help and signatures use `Resolver::resolve_name()` because they start
/// from an exact expression. Tests may compare the raw answers.
#[test]
fn ide_features_do_not_read_raw_navigation() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let files = read_sources(&crates, &[crates.join("oak_ide")]);
    assert_eq!(
        render_report(&files, &RAW_NAVIGATION),
        "== raw navigation =="
    );
}

#[test]
fn lists_package_sites_read_by_any_oak_semantic_module() {
    let source = "\
fn infer(db: &dyn Db, package: Package, name: Name) {
    let sites = resolution.sites(db);
    let definitions = package.resolve(db, name, NamespaceVisibility::Internal);
    let answer = resolver.resolve(&lookup);
}
";
    let expected = "\
== package navigation in oak_semantic ==
oak_semantic/src/infer.rs: infer -> resolve
oak_semantic/src/infer.rs: infer -> sites
oak_semantic/src/name_sites.rs: infer -> resolve
oak_semantic/src/name_sites.rs: infer -> sites
oak_semantic/src/new_module.rs: infer -> resolve
oak_semantic/src/new_module.rs: infer -> sites";
    let files = [
        ("oak_semantic/src/infer.rs", source),
        ("oak_semantic/src/name_sites.rs", source),
        ("oak_semantic/src/new_module.rs", source),
    ];
    assert_eq!(report_of(&files, &PACKAGE_SITES), expected);
}

#[test]
fn lists_questions_about_a_name_asked_by_inference() {
    let source = "\
fn infer(db: &dyn Db, file: File, offset: TextSize) {
    let references = name_sites::references(db, file, offset);
    let targets = SemanticModel::new(db, file).definition_targets_at(offset);
}
";
    let expected = "\
== questions about a name ==
oak_semantic/src/infer.rs: infer -> definition_targets_at
oak_semantic/src/infer.rs: infer -> references";
    assert_eq!(
        report_of(&[("oak_semantic/src/infer.rs", source)], &NAME_QUESTIONS),
        expected
    );
}

#[test]
fn lists_raw_navigation_in_any_module_but_the_resolver() {
    let source = "\
fn feature(db: &dyn Db, file: File, offset: TextSize) {
    let resolver = Resolver::new(db);
    let cursor = resolver.resolve_at(file, offset);
    let variable = resolver.resolve_variable_at(file, offset);
    let uses = files.iter().flat_map(|&file| resolver.resolve_uses_of(file, name, None));
    let suppliers = Resolver::suppliers_at(&resolver, file, offset);
    let name = resolver.resolve_name(file, range);
}
";
    let files = [
        "oak_ide/src/goto_definition.rs",
        "oak_ide/src/new_feature.rs",
        "oak_semantic/src/name_sites.rs",
        "oak_semantic/src/new_module.rs",
        "oak_semantic/src/resolver.rs",
    ]
    .map(|path| (path.to_string(), source.to_string()));
    let expected = "\
== raw navigation ==
oak_ide/src/goto_definition.rs: feature -> resolve_at
oak_ide/src/goto_definition.rs: feature -> resolve_uses_of
oak_ide/src/goto_definition.rs: feature -> resolve_variable_at
oak_ide/src/goto_definition.rs: feature -> suppliers_at
oak_ide/src/new_feature.rs: feature -> resolve_at
oak_ide/src/new_feature.rs: feature -> resolve_uses_of
oak_ide/src/new_feature.rs: feature -> resolve_variable_at
oak_ide/src/new_feature.rs: feature -> suppliers_at
oak_semantic/src/name_sites.rs: feature -> resolve_at
oak_semantic/src/name_sites.rs: feature -> resolve_uses_of
oak_semantic/src/name_sites.rs: feature -> resolve_variable_at
oak_semantic/src/name_sites.rs: feature -> suppliers_at
oak_semantic/src/new_module.rs: feature -> resolve_at
oak_semantic/src/new_module.rs: feature -> resolve_uses_of
oak_semantic/src/new_module.rs: feature -> resolve_variable_at
oak_semantic/src/new_module.rs: feature -> suppliers_at";
    assert_eq!(
        render_report(&outside_resolver(files.to_vec()), &RAW_NAVIGATION),
        expected
    );
}

/// Only the resolver supplies a classifier. Inference prepares value walks.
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
oak_semantic/src/place_load.rs: fold_lookup -> walk_values
oak_semantic/src/place_load.rs: place_load -> use_lookup
oak_semantic/src/resolver.rs: Resolver::resolve -> resolve_with
oak_semantic/src/resolver.rs: Resolver::resolve_at -> cursor_lookup
oak_semantic/src/resolver.rs: Resolver::skipped_writes -> resolve_with
oak_semantic/src/resolver.rs: Resolver::suppliers -> suppliers_with
oak_semantic/src/resolver.rs: Resolver::suppliers_at -> cursor_lookup
oak_semantic/src/resolver.rs: Resolver::suppliers_at -> suppliers_with
oak_semantic/src/resolver.rs: ScopeLookupCache::lookup -> use_lookup
oak_semantic/src/resolver.rs: assert_lookup_paths -> suppliers_with
oak_semantic/src/resolver.rs: assert_lookup_paths -> use_lookup"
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
fn lists_index_callers_outside_oak_db_and_oak_index() {
    let source = "\
fn place_load(db: &dyn Db, scope: Scope, use_id: UseId) {
    let bindings = scope.use_def_map(db).bindings_at_use(use_id);
    let symbols = scope.symbol_table(db);
    let root = scope.file(db).syntax_tree(db);
}
";
    let expected = "\
== semantic index callers ==
oak_semantic/src/place_load.rs: place_load -> symbol_table
oak_semantic/src/place_load.rs: place_load -> use_def_map";
    assert_eq!(
        report_of(
            &[
                ("oak_semantic/src/place_load.rs", source),
                ("oak_db/src/scope_queries.rs", source),
                ("oak_index/src/semantic_index.rs", source),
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
oak_semantic/src/printer.rs: print_types -> definitions";
    assert_eq!(
        report_of(&[("oak_semantic/src/printer.rs", source)], &INDEX_ACCESSORS),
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
