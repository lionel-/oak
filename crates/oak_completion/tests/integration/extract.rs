use oak_completion::ArgumentsStatus;
use oak_completion::ContextKind;
use oak_completion::ExtractOperator;
use oak_completion::NameUsage;
use oak_completion::Reference;
use oak_ide::ArgumentPosition;
use oak_ide::CallSite;
use oak_ide::PipePlacement;

use crate::support::argument;
use crate::support::bare_topic;
use crate::support::context;
use crate::support::context_at;
use crate::support::general;
use crate::support::name;
use crate::support::no_name;
use crate::support::quoted_name;
use crate::support::quoted_typed;
use crate::support::range;
use crate::support::typed;

fn extract(object: &str, operator: ExtractOperator) -> ContextKind {
    ContextKind::Extract {
        object: object.to_string(),
        operator,
        call: None,
    }
}

#[test]
fn test_after_extract_operator() {
    assert_eq!(
        context_at("foo$<|>"),
        context(
            extract("foo", ExtractOperator::Dollar),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );

    // `foo@` parses as `foo$` does
    assert_eq!(
        context_at("foo@<|>"),
        context(
            extract("foo", ExtractOperator::At),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );

    assert_eq!(
        context_at("x$y$<|>"),
        context(
            extract("x$y", ExtractOperator::Dollar),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );
}

#[test]
fn test_extract_before_another_line() {
    // Air parses `foo$y <- 1`, but `y` starts after the cursor, so it isn't
    // typed text
    assert_eq!(
        context_at("foo$<|>\ny <- 1"),
        context(
            extract("foo", ExtractOperator::Dollar),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );

    assert_eq!(
        context_at("foo@<|>\ny <- 1"),
        context(
            extract("foo", ExtractOperator::At),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );
}

#[test]
fn test_typed_member() {
    assert_eq!(
        context_at("foo$ba<|>r"),
        context(
            extract("foo", ExtractOperator::Dollar),
            6,
            typed(4, "ba"),
            name("bar", 4, Reference::Call, ArgumentsStatus::Absent, false)
        )
    );
}

#[test]
fn test_member_usage_is_the_extraction_usage() {
    let usage = |code| match context_at(code) {
        Some(context) => context.cursor.name,
        None => panic!("no context in {code:?}"),
    };

    // The callee is `foo$bar`, not `bar`
    assert_eq!(
        usage("foo$bar<|>()"),
        name("bar", 4, Reference::Call, ArgumentsStatus::Empty, true)
    );

    // The member after the cursor is the existing name
    assert_eq!(
        usage("foo$<|>bar()"),
        name("bar", 4, Reference::Call, ArgumentsStatus::Empty, false)
    );
    assert_eq!(usage("foo$<|>`bar`(x)"), NameUsage {
        arguments: ArgumentsStatus::Nonempty,
        ..quoted_name("bar", 4, 9, Reference::Call, false)
    });

    // `debug()` takes the value of `foo$bar`
    assert_eq!(
        usage("debug(foo$bar<|>)"),
        name("bar", 10, Reference::Value, ArgumentsStatus::Absent, true)
    );
    assert_eq!(
        usage("?foo$<|>bar"),
        name("bar", 5, Reference::Value, ArgumentsStatus::Absent, false)
    );

    // A member on the next line or after whitespace isn't the name being
    // completed
    assert_eq!(usage("foo$<|>\ny()"), no_name(4, Reference::Call));
    assert_eq!(usage("foo$<|> bar()"), no_name(4, Reference::Call));
    assert_eq!(usage("foo@<|> bar()"), no_name(4, Reference::Call));

    // Without a member, the extraction is what is called or passed
    assert_eq!(usage("foo$<|>()"), NameUsage {
        arguments: ArgumentsStatus::Empty,
        ..no_name(4, Reference::Call)
    });
    assert_eq!(usage("?foo$<|>"), no_name(5, Reference::Value));
    assert_eq!(usage("debug(foo$<|>)"), no_name(10, Reference::Value));
}

#[test]
fn test_unclosed_backquoted_member() {
    assert_eq!(
        context_at("foo$`ba<|>"),
        context(
            extract("foo", ExtractOperator::Dollar),
            7,
            quoted_typed(4, "`ba", "ba"),
            quoted_name("ba", 4, 7, Reference::Call, true)
        )
    );

    assert_eq!(
        context_at("foo@`ba<|>"),
        context(
            extract("foo", ExtractOperator::At),
            7,
            quoted_typed(4, "`ba", "ba"),
            quoted_name("ba", 4, 7, Reference::Call, true)
        )
    );

    // As for a name, R reads on to the next line after `$`
    assert_eq!(
        context_at("foo$\n`ba<|>"),
        context(
            extract("foo", ExtractOperator::Dollar),
            8,
            quoted_typed(5, "`ba", "ba"),
            quoted_name("ba", 5, 8, Reference::Call, true)
        )
    );
}

#[test]
fn test_closed_backquoted_member() {
    assert_eq!(
        context_at("foo$`ba<|>`"),
        context(
            extract("foo", ExtractOperator::Dollar),
            7,
            quoted_typed(4, "`ba", "ba"),
            quoted_name("ba", 4, 8, Reference::Call, false)
        )
    );
}

#[test]
fn test_backquoted_member_in_call() {
    // Air puts the unclosed name in an argument of its own after `foo$`,
    // with no comma between them, so the cursor's argument is still `foo$`
    let unclosed = |code, name_value: &str, name_end| {
        assert_eq!(
            context_at(code),
            context(
                ContextKind::Extract {
                    object: String::from("foo"),
                    operator: ExtractOperator::Dollar,
                    call: Some(CallSite {
                        callee: String::from("f"),
                        callee_range: range(0, 1),
                        topic: bare_topic("f"),
                        arguments: vec![
                            argument(None, Some("foo$"), 2, 6),
                            argument(None, Some(name_value), 6, name_end),
                        ],
                        active: 0,
                        position: ArgumentPosition::Value,
                        pipe: PipePlacement::None,
                    }),
                },
                9,
                quoted_typed(6, "`ba", "ba"),
                quoted_name("ba", 6, 9, Reference::Call, true)
            )
        );
    };
    unclosed("f(foo$`ba<|>", "`ba", 9);
    unclosed("f(foo$`ba<|>)", "`ba)", 10);

    assert_eq!(
        context_at("f(foo$`ba<|>`)"),
        context(
            ContextKind::Extract {
                object: String::from("foo"),
                operator: ExtractOperator::Dollar,
                call: Some(CallSite {
                    callee: String::from("f"),
                    callee_range: range(0, 1),
                    topic: bare_topic("f"),
                    arguments: vec![argument(None, Some("foo$`ba`"), 2, 10)],
                    active: 0,
                    position: ArgumentPosition::Value,
                    pipe: PipePlacement::None,
                }),
            },
            9,
            quoted_typed(6, "`ba", "ba"),
            quoted_name("ba", 6, 10, Reference::Call, false)
        )
    );
}

#[test]
fn test_extract_after_a_newline_has_ended() {
    // The statement ended at the newline, so this is a new one
    assert_eq!(
        context_at("foo$bar\n<|>"),
        context(
            general(None, None, None, true),
            8,
            None,
            no_name(8, Reference::Call)
        )
    );
}

#[test]
fn test_cursor_in_extract_object_is_a_name() {
    assert_eq!(
        context_at("fo<|>o$bar"),
        context(
            general(None, None, None, true),
            2,
            typed(0, "fo"),
            name("foo", 0, Reference::Call, ArgumentsStatus::Absent, false)
        )
    );
}

#[test]
fn test_extract_in_call_records_the_call() {
    // A custom callback for `Sys.getenv()` may apply instead of the members
    assert_eq!(
        context_at("Sys.getenv(foo$<|>)"),
        context(
            ContextKind::Extract {
                object: String::from("foo"),
                operator: ExtractOperator::Dollar,
                call: Some(CallSite {
                    callee: String::from("Sys.getenv"),
                    callee_range: range(0, 10),
                    topic: bare_topic("Sys.getenv"),
                    arguments: vec![argument(None, Some("foo$"), 11, 15)],
                    active: 0,
                    position: ArgumentPosition::Value,
                    pipe: PipePlacement::None,
                }),
            },
            15,
            None,
            no_name(15, Reference::Call)
        )
    );
}

#[test]
fn test_extract_without_object_completes_nothing() {
    assert_eq!(context_at("$<|>"), None);
}
