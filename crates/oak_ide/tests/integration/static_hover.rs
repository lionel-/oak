use biome_rowan::TextRange;
use oak_db::OakDatabase;
use oak_ide::static_hover;
use oak_ide::DocumentingPackage;
use oak_ide::HelpTopic;
use oak_ide::StaticHover;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::support::default_package;
use crate::support::install_library_package;
use crate::support::install_library_package_files;
use crate::support::install_workspace_package;
use crate::support::offset;
use crate::support::offset_of;
use crate::support::range;
use crate::support::upsert;
use crate::support::upsert_at_cursor;

fn static_hover_at_cursor(code: &str) -> Option<StaticHover> {
    let mut db = OakDatabase::new();
    let (file, cursor) = upsert_at_cursor(&mut db, code);
    static_hover(&db, file, cursor)
}

fn recognized_at_cursor(code: &str) -> Option<(HelpTopic, TextRange)> {
    static_hover_at_cursor(code).map(|hover| (hover.topic, hover.range))
}

fn topic(name: &str, written_package: Option<&str>, resolved_packages: &[&str]) -> HelpTopic {
    HelpTopic {
        name: name.to_string(),
        written_package: written_package.map(str::to_string),
        resolved_packages: resolved_packages
            .iter()
            .map(|package| package.to_string())
            .collect(),
    }
}

#[test]
fn test_call() {
    assert_eq!(
        recognized_at_cursor("x <- 1\nhe<|>ad(x)"),
        Some((topic("head", None, &[]), range(7, 11)))
    );
}

#[test]
fn test_namespace() {
    assert_eq!(
        recognized_at_cursor("utils::he<|>ad(x)"),
        Some((topic("head", Some("utils"), &[]), range(7, 11)))
    );
}

#[test]
fn test_namespace_anywhere_on_it() {
    let expected = Some((topic("head", Some("utils"), &[]), range(7, 11)));
    for code in [
        "<|>utils::head",
        "ut<|>ils::head",
        "utils<|>::head",
        "utils:<|>:head",
        "utils::<|>head",
        "utils::he<|>ad",
        "utils::head<|>",
    ] {
        assert_eq!((code, recognized_at_cursor(code)), (code, expected.clone()));
    }
}

#[test]
fn test_namespace_operator_snaps_only_within_its_expression() {
    assert_eq!(static_hover_at_cursor("utils:: # no<|>te\nhead()"), None);
    assert_eq!(static_hover_at_cursor("utils::<|>\nhead()"), None);
    assert_eq!(
        recognized_at_cursor("utils::\n<|>head()"),
        Some((topic("head", None, &[]), range(8, 12)))
    );
}

#[test]
fn test_keyword_callee() {
    assert_eq!(
        recognized_at_cursor("ne<|>xt()"),
        Some((topic("next", None, &[]), range(0, 4)))
    );
}

#[test]
fn test_offset_inside_a_character_is_none() {
    // The emoji takes bytes 4 to 8, so offset 6 is inside it, in the
    // trivia after `f`.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "f # \u{1F600}\n(1)");
    assert_eq!(static_hover(&db, file, offset(6)), None);
}

#[test]
fn test_range_is_the_name_not_the_cursor() {
    let hover = static_hover_at_cursor("mean <|> (1)").unwrap();
    assert_eq!(hover.topic.name, "mean");
    assert_eq!(hover.range, range(0, 4));
}

#[test]
fn test_bare_identifier_is_none() {
    assert_eq!(static_hover_at_cursor("he<|>ad"), None);
    assert_eq!(static_hover_at_cursor("f(x<|>)"), None);
    assert_eq!(static_hover_at_cursor("head <|>"), None);
}

#[test]
fn test_member_call_is_none() {
    assert_eq!(static_hover_at_cursor("obj$f<|>()"), None);
}

#[test]
fn test_backquoted_and_string_callee() {
    let hover = static_hover_at_cursor("`my f`<|>(1)").unwrap();
    assert_eq!(hover.topic, topic("my f", None, &[]));
    assert_eq!(hover.range, range(0, 6));

    let hover = static_hover_at_cursor("\"f\"<|>(1)").unwrap();
    assert_eq!(hover.topic, topic("f", None, &[]));
    assert_eq!(hover.range, range(0, 3));
}

#[test]
fn test_past_end_of_document_is_none() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "f()");
    assert_eq!(static_hover(&db, file, offset(10)), None);
}

#[test]
fn test_incomplete_namespace_is_none() {
    assert_eq!(static_hover_at_cursor("ut<|>ils::"), None);
    assert_eq!(static_hover_at_cursor("utils::<|>"), None);
}

#[test]
fn test_call_resolves_package() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["foo"],
        "foo.R",
        "foo <- function(x) NULL\n",
    );
    let (file, cursor) = upsert_at_cursor(&mut db, "library(pkg)\nfo<|>o()\n");

    let hover = static_hover(&db, file, cursor).unwrap();
    assert_eq!(hover.topic, topic("foo", None, &["pkg"]));
    assert_eq!(hover.topic.packages().collect::<Vec<_>>(), vec!["pkg"]);
}

#[test]
fn test_namespace_call_resolves_package() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["foo"],
        "foo.R",
        "foo <- function(x) NULL\n",
    );
    let (file, cursor) = upsert_at_cursor(&mut db, "p<|>kg::foo()\n");

    let hover = static_hover(&db, file, cursor).unwrap();
    assert_eq!(hover.topic, topic("foo", Some("pkg"), &["pkg"]));
}

#[test]
fn test_namespace_outside_call_resolves_package() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["foo"],
        "foo.R",
        "foo <- function(x) NULL\n",
    );
    let (file, cursor) = upsert_at_cursor(&mut db, "pkg::fo<|>o\n");

    let hover = static_hover(&db, file, cursor).unwrap();
    assert_eq!(hover.topic, topic("foo", Some("pkg"), &["pkg"]));
    assert_eq!(hover.topic.packages().collect::<Vec<_>>(), vec!["pkg"]);
}

#[test]
fn test_packages_lists_written_then_resolved() {
    let packages = |written: Option<&str>, resolved: &[&str]| {
        let topic = topic("f", written, resolved);
        topic.packages().map(String::from).collect::<Vec<_>>()
    };
    assert_eq!(packages(None, &[]), Vec::<String>::new());
    assert_eq!(packages(Some("dplyr"), &[]), vec!["dplyr"]);
    assert_eq!(packages(None, &["tibble"]), vec!["tibble"]);
    assert_eq!(packages(Some("dplyr"), &["tibble"]), vec![
        "dplyr", "tibble"
    ]);
    assert_eq!(packages(Some("pkg"), &["pkg"]), vec!["pkg"]);
    assert_eq!(
        packages(Some("wrapper"), &["donor", "relay", "wrapper"]),
        vec!["wrapper", "donor", "relay"]
    );
}

#[test]
fn test_call_without_sources_resolves_package() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "pkg", &["foo"], &[]);
    let (file, cursor) = upsert_at_cursor(&mut db, "library(pkg)\nfo<|>o()\n");

    let hover = static_hover(&db, file, cursor).unwrap();
    assert_eq!(hover.topic, topic("foo", None, &["pkg"]));
}

#[test]
fn test_reexport_resolves_defining_package() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "source",
        &["foo"],
        "foo.R",
        "foo <- function(x) NULL\n",
    );
    install_library_package_files(&mut db, "reexport", &[], &[]);
    let namespace = Namespace::parse("importFrom(source, foo)\nexport(foo)\n").unwrap();
    let reexport = default_package(&db, "reexport").unwrap();
    reexport.set_namespace_override(&mut db).to(Some(namespace));
    let (file, cursor) = upsert_at_cursor(&mut db, "reexport::fo<|>o\n");

    let hover = static_hover(&db, file, cursor).unwrap();
    assert_eq!(
        hover.topic,
        topic("foo", Some("reexport"), &["source", "reexport"])
    );
    assert_eq!(hover.topic.packages().collect::<Vec<_>>(), vec![
        "reexport", "source"
    ]);
}

#[test]
fn test_call_to_masked_name_resolves_attached_package() {
    // `dplyr` has no sources, so resolution reaches `stats::filter()`, but R
    // calls `dplyr::filter()`.
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "stats",
        &["filter"],
        "filter.R",
        "filter <- function(x) NULL\n",
    );
    install_library_package_files(&mut db, "dplyr", &["filter"], &[]);
    let (file, cursor) = upsert_at_cursor(&mut db, "library(dplyr)\nfil<|>ter()\n");

    let hover = static_hover(&db, file, cursor).unwrap();
    assert_eq!(hover.topic, topic("filter", None, &["dplyr"]));
}

fn parameter_labels(hover: &StaticHover) -> Option<Vec<&str>> {
    let parameters = hover.parameters.as_ref()?;
    Some(
        parameters
            .iter()
            .map(|parameter| parameter.label.as_str())
            .collect(),
    )
}

#[test]
fn test_script_function_is_described() {
    let hover = static_hover_at_cursor("f <- function(a, b = 1) NULL\nf<|>()").unwrap();
    assert_eq!(hover.callee, "f");
    assert_eq!(parameter_labels(&hover), Some(vec!["a", "b = 1"]));
    assert_eq!(hover.documentation.target, None);
}

#[test]
fn test_namespace_outside_call_is_described() {
    let mut db = OakDatabase::new();
    let pkg_file = install_library_package(
        &mut db,
        "pkg",
        &["foo"],
        "foo.R",
        "foo <- function(x, y = 1) NULL\n",
    );
    let (file, cursor) = upsert_at_cursor(&mut db, "pkg::fo<|>o\n");

    let hover = static_hover(&db, file, cursor).unwrap();
    assert_eq!(hover.callee, "pkg::foo");
    assert_eq!(parameter_labels(&hover), Some(vec!["x", "y = 1"]));

    let target = hover.documentation.target.unwrap();
    let packages: Vec<_> = target
        .packages()
        .iter()
        .map(|package| package.package())
        .collect();
    assert_eq!(packages, vec![pkg_file.package(&db).unwrap()]);
}

#[test]
fn test_undescribed_callee_has_no_parameters() {
    let hover = static_hover_at_cursor("unde<|>fined()").unwrap();
    assert_eq!(hover.parameters, None);

    let hover = static_hover_at_cursor("g <- function(x) NULL\nf <- g\nf<|>()").unwrap();
    assert_eq!(hover.parameters, None);
}

#[test]
fn test_function_definition_in_workspace_package() {
    let mut db = OakDatabase::new();
    let file = install_workspace_package(
        &mut db,
        "pkg",
        &["foo"],
        "foo.R",
        "foo <- function(x, y = 1) NULL\n",
    );

    let hover = static_hover(&db, file, offset(1)).unwrap();
    assert_eq!(hover.topic, topic("foo", None, &["pkg"]));
    assert_eq!(hover.range, range(0, 3));
    assert_eq!(hover.callee, "foo");
    assert_eq!(parameter_labels(&hover), Some(vec!["x", "y = 1"]));
    assert_eq!(hover.documentation.target.unwrap().packages(), &[
        DocumentingPackage::Workspace(file.package(&db).unwrap())
    ]);
}

#[test]
fn test_function_definition_in_fetched_sources() {
    let mut db = OakDatabase::new();
    let file = install_library_package(
        &mut db,
        "pkg",
        &["foo"],
        "foo.R",
        "foo <- function(x) NULL\n",
    );

    let hover = static_hover(&db, file, offset(3)).unwrap();
    assert_eq!(hover.topic, topic("foo", None, &["pkg"]));
    assert_eq!(hover.documentation.target.unwrap().packages(), &[
        DocumentingPackage::Installed(file.package(&db).unwrap())
    ]);
}

#[test]
fn test_unexported_function_definition_in_package() {
    let mut db = OakDatabase::new();
    let file = install_workspace_package(
        &mut db,
        "pkg",
        &[],
        "helper.R",
        "helper <- function() NULL\n",
    );

    let hover = static_hover(&db, file, offset(0)).unwrap();
    assert_eq!(hover.topic, topic("helper", None, &["pkg"]));
}

#[test]
fn test_script_function_definition_is_described() {
    for code in [
        "f<|> <- function(a, b = 1) NULL",
        "f<|> = function(a, b = 1) NULL",
        "f<|> <- \\(a, b = 1) NULL",
    ] {
        let hover = static_hover_at_cursor(code).unwrap();
        assert_eq!((code, &hover.topic), (code, &topic("f", None, &[])));
        assert_eq!((code, hover.callee.as_str()), (code, "f"));
        assert_eq!(
            (code, parameter_labels(&hover)),
            (code, Some(vec!["a", "b = 1"]))
        );
        assert_eq!((code, hover.documentation.target), (code, None));
    }
}

#[test]
fn test_string_definition_target_is_described() {
    let hover = static_hover_at_cursor("\"f\"<|> <- function(a) NULL").unwrap();
    assert_eq!(hover.topic, topic("f", None, &[]));
    assert_eq!(hover.callee, "\"f\"");
    assert_eq!(parameter_labels(&hover), Some(vec!["a"]));
}

#[test]
fn test_redefinition_describes_the_hovered_definition() {
    let hover =
        static_hover_at_cursor("f <- function(a) NULL\nf<|> <- function(b) NULL\n").unwrap();
    assert_eq!(parameter_labels(&hover), Some(vec!["b"]));
}

#[test]
fn test_function_local_definition_in_package_has_no_target() {
    let mut db = OakDatabase::new();
    let file = install_workspace_package(
        &mut db,
        "pkg",
        &["f"],
        "f.R",
        "f <- function() {\n  helper <- function(x) 1\n  helper()\n}\n",
    );

    let hover = static_hover(&db, file, offset_of(&db, file, "helper")).unwrap();
    assert_eq!(hover.topic, topic("helper", None, &[]));
    assert_eq!(parameter_labels(&hover), Some(vec!["x"]));
    assert_eq!(hover.documentation.target, None);
}

#[test]
fn test_definition_without_function_value_is_none() {
    assert_eq!(static_hover_at_cursor("x<|> <- 1"), None);
    assert_eq!(
        static_hover_at_cursor("g <- function(x) NULL\nf<|> <- g"),
        None
    );
    assert_eq!(static_hover_at_cursor("f <- function(x<|>) x"), None);
    assert_eq!(static_hover_at_cursor("for (i<|> in 1:2) NULL"), None);
}
