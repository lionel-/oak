use oak_db::OakDatabase;
use oak_ide::signature_label;
use oak_ide::static_signature_help;
use oak_ide::ActiveFormal;
use oak_ide::BindingOwner;
use oak_ide::CalleeTopic;
use oak_ide::SignatureLabel;
use oak_ide::SignatureParameter;
use oak_ide::StaticSignatureHelp;
use oak_semantic::signature::Signature;

use crate::support::default_package;
use crate::support::install_library_package;
use crate::support::install_library_package_files;
use crate::support::install_workspace_package;
use crate::support::offset;
use crate::support::range;
use crate::support::upsert;
use crate::support::upsert_at_cursor;

fn signature_help_at_cursor(code: &str) -> Option<StaticSignatureHelp> {
    let mut db = OakDatabase::new();
    let (file, cursor) = upsert_at_cursor(&mut db, code);
    static_signature_help(&db, file, cursor)
}

fn static_label(help: &StaticSignatureHelp) -> SignatureLabel {
    let parameters = help.parameters.as_ref().unwrap();
    signature_label(
        &help.call.callee,
        parameters.iter().map(|parameter| parameter.label.as_str()),
    )
}

fn names(help: &StaticSignatureHelp) -> Vec<&str> {
    let parameters = help.parameters.as_ref().unwrap();
    parameters
        .iter()
        .map(|parameter| parameter.name.as_str())
        .collect()
}

fn signature(help: &StaticSignatureHelp) -> Signature {
    Signature::from_names(names(help))
}

fn parameter(name: &str, label: &str) -> SignatureParameter {
    SignatureParameter {
        name: name.to_string(),
        label: label.to_string(),
    }
}

#[test]
fn test_no_signature_help_outside_parentheses() {
    assert_eq!(signature_help_at_cursor("library<|>()"), None);
    assert_eq!(signature_help_at_cursor("library()<|>"), None);
}

#[test]
fn test_no_signature_help_past_end_of_document() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "f(");
    assert_eq!(static_signature_help(&db, file, offset(10)), None);
}

#[test]
fn test_argument_defaults() {
    let code = r#"
fn <- function(
  x,
  ...,
  by = NULL,
  value = 2.5,
  string = "foo",
  keep = c("yes", "no", "maybe"),
  length = c(2L, 3L),
  call = identity(x),
  lst = list(1, 2)
) { }
fn(<|>)
"#;
    let help = signature_help_at_cursor(code).unwrap();
    assert_eq!(
        static_label(&help).text,
        r#"fn(x, ..., by = NULL, value = 2.5, string = "foo", keep = c("yes", "no", "maybe"), length = c(2L, 3L), call = identity(x), lst = list(1, 2))"#
    );
}

#[test]
fn test_defaults_are_source_text() {
    // Session labels normalize quotes and numbers. Static labels retain
    // their source spelling.
    let code = "fn <- function(chr = 'a', num = 1e3, f = function(x) {\n  x\n}) NULL\nfn(<|>)";
    let help = signature_help_at_cursor(code).unwrap();
    assert_eq!(
        help.parameters,
        Some(vec![
            parameter("chr", "chr = 'a'"),
            parameter("num", "num = 1e3"),
            parameter("f", "f = function(x) { x }"),
        ])
    );
    assert_eq!(
        static_label(&help).text,
        "fn(chr = 'a', num = 1e3, f = function(x) { x })"
    );
}

#[test]
fn test_active_parameter() {
    // The LSP handler maps `None` to an out-of-range index (5 for four
    // formals) so the frontend does not highlight its default parameter.
    let cases = [
        ("ark_sig(<|>)", Some(0)),
        ("ark_sig(1, <|>)", Some(1)),
        ("ark_sig(c = 1, <|>)", Some(0)),
        ("ark_sig(b = 1, 2, <|>)", Some(2)),
        ("ark_sig(1, c = <|>)", Some(2)),
        ("ark_sig(1, 2, 3, 4, <|>)", None),
        // `a` is supplied by name, so the positional `11` and `22` match `b`
        // and `c`.
        ("ark_sig(11, 2<|>2, a = 33)", Some(2)),
    ];
    for (code, expected) in cases {
        let code = format!("ark_sig <- function(a, b, c, d) NULL\n{code}");
        let help = signature_help_at_cursor(&code).unwrap();

        assert_eq!(static_label(&help).text, "ark_sig(a, b, c, d)");
        assert_eq!(
            (
                code.as_str(),
                help.call
                    .active_formal(&signature(&help))
                    .map(ActiveFormal::index)
            ),
            (code.as_str(), expected)
        );
    }
}

#[test]
fn test_active_parameter_of_supplied_parameters() {
    let help = signature_help_at_cursor("g(1, y = 2, <|>)").unwrap();
    assert_eq!(help.parameters, None);
    assert_eq!(
        help.call
            .active_formal(&Signature::from_names(["x", "y", "z"])),
        Some(ActiveFormal::Matched(2))
    );
}

#[test]
fn test_topic_of_local_function() {
    let help = signature_help_at_cursor("f <- function(a, b) NULL\nf(<|>)").unwrap();
    assert_eq!(help.call.callee, "f");
    assert_eq!(
        help.call.topic,
        Some(CalleeTopic {
            name: String::from("f"),
            written_package: None,
        })
    );
    assert_eq!(help.documentation.owner(), &BindingOwner::UserCode);
    assert_eq!(names(&help), vec!["a", "b"]);
}

#[test]
fn test_replacement_reaching_the_call_hides_parameters() {
    // Oak does not infer parameters across any replacement write, since a
    // write such as `formals(f) <- v` can change them.
    let help =
        signature_help_at_cursor("f <- function(a, b) NULL\nenvironment(f) <- e\nf(<|>)").unwrap();
    assert_eq!(help.call.callee, "f");
    assert_eq!(help.parameters, None);
}

#[test]
fn test_undescribed_callee_has_topic_without_parameters() {
    let help = signature_help_at_cursor("g(<|>)").unwrap();
    assert_eq!(help.parameters, None);
    assert_eq!(help.call.topic.unwrap().name, "g");
}

#[test]
fn test_member_callee_has_no_topic() {
    let help = signature_help_at_cursor("obj$f(<|>)").unwrap();
    assert_eq!(help.call.callee, "obj$f");
    assert_eq!(help.call.topic, None);
    assert_eq!(help.parameters, None);
}

#[test]
fn test_bare_call_after_library_resolves_package() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["foo"],
        "foo.R",
        "foo <- function(x, y = 1) NULL\n",
    );
    let (file, cursor) = upsert_at_cursor(&mut db, "library(pkg)\nfoo(<|>)\n");

    let help = static_signature_help(&db, file, cursor).unwrap();
    assert_eq!(
        help.call.topic,
        Some(CalleeTopic {
            name: String::from("foo"),
            written_package: None,
        })
    );
    assert_eq!(
        help.documentation.owner(),
        &BindingOwner::Packages(vec![String::from("pkg")])
    );
    assert_eq!(
        help.parameters,
        Some(vec![parameter("x", "x"), parameter("y", "y = 1"),])
    );
}

#[test]
fn test_namespace_call_falls_back_to_written_package() {
    let help = signature_help_at_cursor("pkg::foo(<|>)").unwrap();
    assert_eq!(
        help.call.topic,
        Some(CalleeTopic {
            name: String::from("foo"),
            written_package: Some(String::from("pkg")),
        })
    );
    assert_eq!(help.documentation.owner(), &BindingOwner::Unknown);
}

#[test]
fn test_non_ascii_label_ranges_are_byte_ranges() {
    let help =
        signature_help_at_cursor("résumé <- function(é, ü = \"ß\") NULL\nrésumé(<|>)").unwrap();
    let label = static_label(&help);
    assert_eq!(label.text, "résumé(é, ü = \"ß\")");
    assert_eq!(label.parameters, vec![range(9, 11), range(13, 22)]);

    let slices: Vec<&str> = label
        .parameters
        .iter()
        .map(|range| &label.text[usize::from(range.start())..usize::from(range.end())])
        .collect();
    assert_eq!(slices, vec!["é", "ü = \"ß\""]);
}

#[test]
fn test_signature_label_of_supplied_parameters() {
    let label = signature_label("pkg::f", ["x", "y = 1"]);
    assert_eq!(label.text, "pkg::f(x, y = 1)");
    assert_eq!(label.parameters, vec![range(7, 8), range(10, 15)]);

    let label = signature_label("f", []);
    assert_eq!(label.text, "f()");
    assert_eq!(label.parameters, vec![]);
}

#[test]
fn test_signature_label_truncates_long_labels() {
    let long = format!("x = {}", "é".repeat(300));
    let label = signature_label("f", [long.as_str(), "y"]);

    let expected = format!("x = {}...", "é".repeat(196));
    assert_eq!(label.text, format!("f({expected}, y)"));
    let end = 2 + expected.len() as u32;
    assert_eq!(label.parameters, vec![
        range(2, end),
        range(end + 2, end + 3)
    ]);
}

#[test]
fn test_enclosing_call() {
    // Inside braces, the cursor is in a statement rather than an argument
    // of the enclosing call.
    assert_eq!(signature_help_at_cursor("f({ <|> })"), None);

    for code in [
        "f(g(x)<|>)",
        "f(g<|>(x))",
        "f(function() <|>)",
        "f(x, <|>",
        "f(1, <|>\n",
    ] {
        let help = signature_help_at_cursor(code);
        assert_eq!(
            (code, help.map(|help| help.call.callee)),
            (code, Some(String::from("f")))
        );
    }
}

#[test]
fn test_cursor_before_argument_name_is_in_that_argument() {
    let code = "ark_sig <- function(a, b, c, d) NULL\nark_sig(<|>b = 1)";
    let help = signature_help_at_cursor(code).unwrap();
    assert_eq!(
        help.call.active_formal(&signature(&help)),
        Some(ActiveFormal::Matched(1))
    );
}

#[test]
fn test_undescribed_callee_resolves_package() {
    // `foo` has no sources and `bar` is an alias without known formals.
    // Help lookup still identifies their respective packages.
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "pkg", &["foo"], &[]);
    install_library_package(
        &mut db,
        "other",
        &["bar"],
        "bar.R",
        "baz <- function(x) NULL\nbar <- baz\n",
    );
    for (code, package) in [
        ("library(pkg)\nfoo(<|>)\n", "pkg"),
        ("library(other)\nbar(<|>)\n", "other"),
    ] {
        let (file, cursor) = upsert_at_cursor(&mut db, code);
        let help = static_signature_help(&db, file, cursor).unwrap();
        assert_eq!(help.parameters, None);
        assert_eq!(
            help.documentation.owner(),
            &BindingOwner::Packages(vec![String::from(package)])
        );
    }
}

#[test]
fn test_function_local_to_package_function_is_user_code() {
    let mut db = OakDatabase::new();
    install_workspace_package(
        &mut db,
        "pkg",
        &[],
        "a.R",
        "f <- function() {\n  helper <- function(x) 1\n  helper()\n}\n",
    );
    let file = default_package(&db, "pkg").unwrap().files(&db)[0];
    let cursor = file.source_text(&db).rfind("helper()").unwrap() as u32 + 7;

    let help = static_signature_help(&db, file, offset(cursor)).unwrap();
    assert_eq!(names(&help), vec!["x"]);
    assert_eq!(help.documentation.owner(), &BindingOwner::UserCode);
}

#[test]
fn test_masked_name_has_attached_package_and_no_parameters() {
    // `dplyr` has no sources, so `stats::filter()`'s formals would describe
    // the wrong function.
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "stats",
        &["filter"],
        "filter.R",
        "filter <- function(x) NULL\n",
    );
    install_library_package_files(&mut db, "dplyr", &["filter"], &[]);
    let (file, cursor) = upsert_at_cursor(&mut db, "library(dplyr)\nfilter(<|>)\n");

    let help = static_signature_help(&db, file, cursor).unwrap();
    assert_eq!(
        help.call.topic,
        Some(CalleeTopic {
            name: String::from("filter"),
            written_package: None,
        })
    );
    assert_eq!(
        help.documentation.owner(),
        &BindingOwner::Packages(vec![String::from("dplyr")])
    );
    assert_eq!(help.parameters, None);
}
