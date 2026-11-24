use biome_rowan::TextSize;
use oak_db::OakDatabase;
use oak_ide::help_topic_range;

use crate::support::upsert;
use crate::support::upsert_at_cursor;

fn topic_at_cursor(code: &str) -> Option<String> {
    let mut db = OakDatabase::new();
    let (file, cursor) = upsert_at_cursor(&mut db, code);
    let range = help_topic_range(&db, file, cursor)?;
    Some(code.replacen("<|>", "", 1)[range].to_string())
}

fn assert_topics(cases: &[(&str, Option<&str>)]) {
    for &(code, expected) in cases {
        assert_eq!((code, topic_at_cursor(code).as_deref()), (code, expected));
    }
}

#[test]
fn test_identifier() {
    assert_topics(&[
        ("<|>foo", Some("foo")),
        ("fo<|>o", Some("foo")),
        ("foo<|>", Some("foo")),
        ("x <- fo<|>o", Some("foo")),
        ("x<|> <- foo", Some("x")),
        ("`my f<|>`(1)", Some("`my f`")),
        ("fée<|>(1)", Some("fée")),
    ]);
}

#[test]
fn test_namespace() {
    assert_topics(&[
        // Help on the package name still targets the function's page.
        ("dplyr::ac<|>ross(x:y, sum)", Some("dplyr::across")),
        ("dpl<|>yr::across(x:y, sum)", Some("dplyr::across")),
        ("dplyr:<|>:across(x:y, sum)", Some("dplyr::across")),
        ("dplyr::<|>across(x:y, sum)", Some("dplyr::across")),
        ("dplyr:::ac<|>ross(x:y, sum)", Some("dplyr:::across")),
        // Unlike hover, an incomplete namespace still supplies a help topic.
        ("utils::<|>", Some("utils::")),
        ("utils::<|>\nhead()", Some("utils::")),
        // A name starting at the cursor wins over the operator on the
        // previous line.
        ("utils::\n<|>head()", Some("head")),
    ]);
}

#[test]
fn test_extract() {
    assert_topics(&[
        // R6 methods and reticulate accessors use extraction expressions.
        ("tf$a<|>bs(x)", Some("tf$abs")),
        ("t<|>f$abs(x)", Some("tf$abs")),
        ("tf$<|>abs(x)", Some("tf$abs")),
        ("x@sl<|>ot", Some("x@slot")),
        ("x<|>@slot", Some("x@slot")),
        // Nested expressions stop at the identifier's immediate parent.
        ("tensorflow::tf$ab<|>s(x)", Some("tensorflow::tf$abs")),
        ("tensorflow::t<|>f$abs(x)", Some("tensorflow::tf")),
        ("a<|>$b$c", Some("a$b")),
        // After a trailing operator, the walk back finds the whole preceding
        // expression, which is not lifted to the incomplete parent.
        ("x$y$<|>", Some("x$y")),
        ("a::b$c$<|>", Some("a::b$c")),
        ("pkg::obj$<|>", Some("pkg::obj")),
        ("x@y$<|>", Some("x@y")),
    ]);
}

#[test]
fn test_walks_back_to_preceding_identifier() {
    assert_topics(&[
        ("foo  <|>(x)", Some("foo")),
        ("foo(<|>)", Some("foo")),
        ("foo(x)<|>", Some("foo")),
        ("foo(x)\n<|>", Some("foo")),
        ("foo(1, 2<|>)", Some("foo")),
        // A preceding argument does not supply the help topic for a literal.
        ("foo(x, 2<|>)", Some("foo")),
        ("foo(\"ab<|>c\")", Some("foo")),
        ("foo(x, # com<|>ment\n  y)", Some("foo")),
        ("foo(1, bar(2)<|>)", Some("bar")),
        ("pkg::foo(1, 2<|>)", Some("pkg::foo")),
        ("pkg::foo(x)<|>", Some("pkg::foo")),
        ("obj$m(1<|>)", Some("obj$m")),
        ("tensorflow::tf$abs(1<|>)", Some("tensorflow::tf$abs")),
        ("x <- 1<|>", Some("x")),
        ("x # com<|>ment", Some("x")),
        ("x[1<|>]", Some("x")),
        ("f({ 1<|> })", Some("f")),
        ("{\n  foo(x)\n  <|>\n}", Some("foo")),
    ]);
}

#[test]
fn test_skips_argument_names() {
    assert_topics(&[
        ("foo(x<|> = 1)", Some("x")),
        ("foo(x = 1<|>)", Some("foo")),
        ("foo(x = <|>)", Some("foo")),
        ("foo(x = <|>1)", Some("foo")),
    ]);
}

#[test]
fn test_skips_parameter_names() {
    assert_topics(&[
        ("function(x<|> = 1) x", Some("x")),
        ("function(x = 1<|>) x", None),
        ("function(x = <|>) x", None),
        ("function(x, y = 1<|>) x", None),
        ("f <- function(x = 1<|>) x", Some("f")),
    ]);
}

#[test]
fn test_stops_at_previous_statement() {
    assert_topics(&[
        ("x\n(1<|>)", None),
        ("x\n1<|>", None),
        ("x; 1<|>", None),
        ("{ x; 1<|> }", None),
        // The walk starts on the token at the cursor, not on `)` in the
        // previous statement.
        ("mean(1)\n<|>42", None),
        // Without whitespace, the walk still starts on `42` rather than on
        // `;`, which belongs to the previous statement.
        ("mean;<|>42", None),
        ("mean; <|>42", None),
        ("mean(1);<|>42", None),
    ]);
}

#[test]
fn test_trailing_semicolon() {
    assert_topics(&[
        ("mean(1);<|>", Some("mean")),
        ("mean(1);\n<|>", Some("mean")),
        ("mean(1); <|>", Some("mean")),
        ("mean(1) <|>;", Some("mean")),
        ("{ mean(1);<|> }", Some("mean")),
        ("outer({ inner(1);<|> })", Some("inner")),
        ("{ x; ;<|> }", Some("x")),
        ("x <- 1;<|>", Some("x")),
    ]);
}

#[test]
fn test_comments() {
    assert_topics(&[
        // A comment trailing code is like blank space after it.
        ("head(2) # com<|>ment", Some("head")),
        ("head(2) # comment<|>", Some("head")),
        ("mean(1, # com<|>ment\n  trim = 0)", Some("mean")),
        // A comment alone on its line is not about the code before it.
        ("mean(1)\n# TODO: use me<|>dian here\nmedian(1)", None),
        ("mean(1)\n  # TODO<|>", None),
        ("mean(1)\n# TODO<|>\n", None),
        ("mean(1,\n  # com<|>ment\n  trim = 0)", None),
    ]);
}

#[test]
fn test_no_identifier() {
    assert_topics(&[
        ("<|>", None),
        ("<|> foo", None),
        ("123<|>", None),
        ("\"fo<|>o\"", None),
        ("# com<|>ment", None),
        ("TR<|>UE", None),
        ("i<|>f (x) y", None),
        ("fun<|>ction(x) x", None),
    ]);
}

#[test]
fn test_past_end_of_file() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "foo");
    assert_eq!(help_topic_range(&db, file, TextSize::from(4)), None);
}
