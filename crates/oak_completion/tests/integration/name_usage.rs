//! How a completed function name is used, from the cases of Ark's function
//! completion tests.

use oak_completion::ArgumentsStatus;
use oak_completion::NameUsage;
use oak_completion::Reference;

use crate::support::context_at;
use crate::support::name;
use crate::support::no_name;
use crate::support::quoted_name;
use crate::support::range;

fn usage_at(code: &str) -> NameUsage {
    match context_at(code) {
        Some(context) => context.cursor.name,
        None => panic!("no context for {code:?}"),
    }
}

#[test]
fn test_call() {
    assert_eq!(
        usage_at("a<|>"),
        name("a", 0, Reference::Call, ArgumentsStatus::Absent, true)
    );
    assert_eq!(
        usage_at("rev(tou<|>"),
        name("tou", 4, Reference::Call, ArgumentsStatus::Absent, true)
    );
    assert_eq!(
        usage_at("pkg::a<|>"),
        name("a", 5, Reference::Call, ArgumentsStatus::Absent, true)
    );
}

#[test]
fn test_parentheses_after_an_empty_name_are_its_arguments() {
    let with_arguments = |at, arguments| NameUsage {
        arguments,
        ..no_name(at, Reference::Call)
    };

    assert_eq!(usage_at("<|>()"), with_arguments(0, ArgumentsStatus::Empty));
    assert_eq!(
        usage_at("x <- <|>()"),
        with_arguments(5, ArgumentsStatus::Empty)
    );
    assert_eq!(
        usage_at("<|>( )"),
        with_arguments(0, ArgumentsStatus::Nonempty)
    );
    assert_eq!(
        usage_at("<|>(x)"),
        with_arguments(0, ArgumentsStatus::Nonempty)
    );
    assert_eq!(usage_at("<|>("), with_arguments(0, ArgumentsStatus::Absent));

    // Only parentheses right after the cursor
    assert_eq!(usage_at("<|> ()"), no_name(0, Reference::Call));

    // A value takes no arguments
    assert_eq!(usage_at("debug(<|>())"), no_name(6, Reference::Value));
}

#[test]
fn test_help_operand_is_a_value() {
    assert_eq!(
        usage_at("?a<|>"),
        name("a", 1, Reference::Value, ArgumentsStatus::Absent, true)
    );
    assert_eq!(
        usage_at("method?a<|>"),
        name("a", 7, Reference::Value, ArgumentsStatus::Absent, true)
    );
    assert_eq!(usage_at("?<|>"), no_name(1, Reference::Value));
}

#[test]
fn test_argument_of_function_taking_a_function_is_a_value() {
    assert_eq!(
        usage_at("debug(a<|>)"),
        name("a", 6, Reference::Value, ArgumentsStatus::Absent, true)
    );
    assert_eq!(
        usage_at("debug(any<|>)"),
        name("any", 6, Reference::Value, ArgumentsStatus::Absent, true)
    );
    assert_eq!(
        usage_at("debug(pkg::a<|>)"),
        name("a", 11, Reference::Value, ArgumentsStatus::Absent, true)
    );
    assert_eq!(usage_at("debug(<|>)"), no_name(6, Reference::Value));
    assert_eq!(usage_at("trace(f, <|>)"), no_name(9, Reference::Value));
    assert_eq!(usage_at("debug(fun = <|>)"), no_name(12, Reference::Value));
}

#[test]
fn test_parentheses_pass_a_function_argument_through() {
    assert_eq!(
        usage_at("debug((fo<|>))"),
        name("fo", 7, Reference::Value, ArgumentsStatus::Absent, true)
    );
    assert_eq!(
        usage_at("debug(((fo<|>)))"),
        name("fo", 8, Reference::Value, ArgumentsStatus::Absent, true)
    );
    assert_eq!(usage_at("debug((<|>))"), no_name(7, Reference::Value));
}

#[test]
fn test_argument_of_a_nested_call_is_not_a_function_argument() {
    assert_eq!(
        usage_at("debug(g(fo<|>))"),
        name("fo", 8, Reference::Call, ArgumentsStatus::Absent, true)
    );
    assert_eq!(usage_at("debug(g(<|>))"), no_name(8, Reference::Call));
    assert_eq!(usage_at("g((<|>))"), no_name(3, Reference::Call));
}

#[test]
fn test_namespace_added_in_front_of_an_existing_name() {
    let usage = usage_at("pkg::<|>adist");
    assert_eq!(
        usage,
        name("adist", 5, Reference::Call, ArgumentsStatus::Absent, false)
    );
    assert!(usage.completes_existing_name("adist"));
    assert!(!usage.completes_existing_name("aspell"));

    assert_eq!(
        usage_at("pkg::<|>adist()"),
        name("adist", 5, Reference::Call, ArgumentsStatus::Empty, false)
    );
    assert_eq!(
        usage_at("pkg::<|>adist(x)"),
        name(
            "adist",
            5,
            Reference::Call,
            ArgumentsStatus::Nonempty,
            false
        )
    );
    assert_eq!(
        usage_at("debug(pkg::<|>adist)"),
        name(
            "adist",
            11,
            Reference::Value,
            ArgumentsStatus::Absent,
            false
        )
    );
}

#[test]
fn test_backquoted_name_is_compared_without_backquotes() {
    let usage = usage_at("pkg::<|>`%op%`");
    assert_eq!(usage, NameUsage {
        text: String::from("%op%"),
        range: range(5, 11),
        reference: Reference::Call,
        arguments: ArgumentsStatus::Absent,
        cursor_at_end: false,
    });
    assert!(usage.completes_existing_name("%op%"));

    assert_eq!(usage_at("`my va<|>r`(1)"), NameUsage {
        text: String::from("my var"),
        range: range(0, 8),
        reference: Reference::Call,
        arguments: ArgumentsStatus::Nonempty,
        cursor_at_end: false,
    });
}

#[test]
fn test_unclosed_backquoted_name_ends_at_the_cursor() {
    assert_eq!(
        usage_at("`my va<|>"),
        quoted_name("my va", 0, 6, Reference::Call, true)
    );
    assert_eq!(
        usage_at("f(`my va<|>)\ny"),
        quoted_name("my va", 2, 8, Reference::Call, true)
    );
}

#[test]
fn test_namespace_without_name() {
    assert_eq!(usage_at("pkg::<|>"), NameUsage {
        text: String::new(),
        range: range(5, 5),
        reference: Reference::Call,
        arguments: ArgumentsStatus::Absent,
        cursor_at_end: true,
    });
}

#[test]
fn test_backspacing_inside_an_existing_call() {
    // `some_thing()` backspaced to `some_|()`
    let usage = usage_at("some_<|>()");
    assert_eq!(
        usage,
        name("some_", 0, Reference::Call, ArgumentsStatus::Empty, true)
    );
    assert!(!usage.completes_existing_name("some_other_thing"));

    assert_eq!(
        usage_at("a<|>(\"hello\", width=10)"),
        name("a", 0, Reference::Call, ArgumentsStatus::Nonempty, true)
    );
    assert_eq!(
        usage_at("pkg::a<|>(\"hi\", \"bye\")"),
        name("a", 5, Reference::Call, ArgumentsStatus::Nonempty, true)
    );
    assert_eq!(
        usage_at("a<|>(\n  \n)"),
        name("a", 0, Reference::Call, ArgumentsStatus::Nonempty, true)
    );
}

#[test]
fn test_unclosed_arguments_are_absent() {
    assert_eq!(
        usage_at("a<|>("),
        name("a", 0, Reference::Call, ArgumentsStatus::Absent, true)
    );
}
