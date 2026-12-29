use oak_completion::ContextKind;
use oak_completion::Reference;
use oak_completion::StringContext;
use oak_completion::StringSite;
use oak_completion::StringToken;
use oak_ide::ArgumentPosition;
use oak_ide::CallSite;
use oak_ide::PipePlacement;

use crate::support::argument;
use crate::support::bare_topic;
use crate::support::context;
use crate::support::context_at;
use crate::support::context_triggered_at;
use crate::support::general;
use crate::support::no_name;
use crate::support::range;

fn string(start: u32, end: u32, prefix: &str, closed: bool, site: StringSite) -> ContextKind {
    ContextKind::String(StringContext {
        token: StringToken {
            range: range(start, end),
            prefix: prefix.to_string(),
            closed,
        },
        site,
        trigger: None,
    })
}

fn other() -> StringSite {
    StringSite::Other { call: None }
}

fn subset(object: &str) -> StringSite {
    StringSite::Subset {
        object: object.to_string(),
    }
}

#[test]
fn test_unclosed_string_at_end_of_file() {
    // Air lexes an unclosed string as one `ERROR_TOKEN` to the end of the file
    assert_eq!(
        context_at("\"dat<|>"),
        context(
            string(0, 4, "\"dat", false, other()),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );

    assert_eq!(
        context_at("x <- 1\n\"dat<|>"),
        context(
            string(7, 11, "\"dat", false, other()),
            11,
            None,
            no_name(11, Reference::Call)
        )
    );

    assert_eq!(
        context_at("'dat<|>"),
        context(
            string(0, 4, "'dat", false, other()),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );

    assert_eq!(
        context_at("r\"(dat<|>"),
        context(
            string(0, 6, "r\"(dat", false, other()),
            6,
            None,
            no_name(6, Reference::Call)
        )
    );
}

#[test]
fn test_unclosed_string_runs_over_later_lines() {
    assert_eq!(
        context_at("\"R/<|>\nx <- 1"),
        context(
            string(0, 10, "\"R/", false, other()),
            3,
            None,
            no_name(3, Reference::Call)
        )
    );
}

#[test]
fn test_auto_closed_string() {
    assert_eq!(
        context_at("\"dat<|>\""),
        context(
            string(0, 5, "\"dat", true, other()),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );

    // Text after the cursor isn't part of the prefix
    assert_eq!(
        context_at("'R/<|>sub/'"),
        context(
            string(0, 8, "'R/", true, other()),
            3,
            None,
            no_name(3, Reference::Call)
        )
    );
}

#[test]
fn test_cursor_outside_closed_string() {
    assert_eq!(
        context_at("<|>''"),
        context(
            general(None, None, None, true),
            0,
            None,
            no_name(0, Reference::Call)
        )
    );
    assert_eq!(
        context_at("''<|>"),
        context(
            general(None, None, None, false),
            2,
            None,
            no_name(2, Reference::Call)
        )
    );
}

#[test]
fn test_string_in_call_records_the_call() {
    // A custom callback for `Sys.getenv()` may apply
    assert_eq!(
        context_at("Sys.getenv(\"<|>\")"),
        context(
            string(11, 13, "\"", true, StringSite::Other {
                call: Some(CallSite {
                    callee: String::from("Sys.getenv"),
                    callee_range: range(0, 10),
                    topic: bare_topic("Sys.getenv"),
                    arguments: vec![argument(None, Some("\"\""), 11, 13)],
                    active: 0,
                    position: ArgumentPosition::Value,
                    pipe: PipePlacement::None,
                }),
            }),
            12,
            None,
            no_name(12, Reference::Call)
        )
    );

    assert_eq!(
        context_at("Sys.getenv(\"<|>"),
        context(
            string(11, 12, "\"", false, StringSite::Other {
                call: Some(CallSite {
                    callee: String::from("Sys.getenv"),
                    callee_range: range(0, 10),
                    topic: bare_topic("Sys.getenv"),
                    arguments: vec![argument(None, Some("\""), 11, 12)],
                    active: 0,
                    position: ArgumentPosition::Value,
                    pipe: PipePlacement::None,
                }),
            }),
            12,
            None,
            no_name(12, Reference::Call)
        )
    );
}

#[test]
fn test_subset_string() {
    // Not a file path, even though nothing static can fill it
    assert_eq!(
        context_at("x[\"<|>\"]"),
        context(
            string(2, 4, "\"", true, subset("x")),
            3,
            None,
            no_name(3, Reference::Call)
        )
    );

    assert_eq!(
        context_at("x[[\"<|>\"]]"),
        context(
            string(3, 5, "\"", true, subset("x")),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );

    assert_eq!(
        context_at("x[c(\"a\", \"<|>\")]"),
        context(
            string(9, 11, "\"", true, subset("x")),
            10,
            None,
            no_name(10, Reference::Call)
        )
    );

    assert_eq!(
        context_at("x[\"a<|>"),
        context(
            string(2, 4, "\"a", false, subset("x")),
            4,
            None,
            no_name(4, Reference::Call)
        )
    );
}

#[test]
fn test_parenthesized_subset_string() {
    let site = |code| match context_at(code).map(|context| context.kind) {
        Some(ContextKind::String(string)) => string.site,
        kind => panic!("not a string context: {kind:?}"),
    };

    assert_eq!(site("x[(\"<|>\")]"), subset("x"));
    assert_eq!(site("x[[((\"<|>\"))]]"), subset("x"));
    assert_eq!(site("x[c((\"<|>\"))]"), subset("x"));
    assert_eq!(site("x[(c(\"a\", \"<|>\"))]"), subset("x"));

    // Parentheses don't make another call's string a name
    let StringSite::Other { call: Some(call) } = site("x[(match(y, (\"<|>\")))]") else {
        panic!("not a string in a call");
    };
    assert_eq!(call.callee, "match");
}

#[test]
fn test_string_in_other_call_inside_subset_is_not_a_name() {
    assert_eq!(
        context_at("x[match(y, \"<|>\")]"),
        context(
            string(11, 13, "\"", true, StringSite::Other {
                call: Some(CallSite {
                    callee: String::from("match"),
                    callee_range: range(2, 7),
                    topic: bare_topic("match"),
                    arguments: vec![
                        argument(None, Some("y"), 8, 9),
                        argument(None, Some("\"\""), 11, 13),
                    ],
                    active: 1,
                    position: ArgumentPosition::Value,
                    pipe: PipePlacement::None,
                }),
            }),
            12,
            None,
            no_name(12, Reference::Call)
        )
    );
}

#[test]
fn test_subset_string_needs_a_plain_object() {
    assert_eq!(
        context_at("f()[\"<|>\"]"),
        context(
            string(4, 6, "\"", true, other()),
            5,
            None,
            no_name(5, Reference::Call)
        )
    );
}

#[test]
fn test_trigger_inside_string_is_recorded() {
    // Answering stays empty for a triggered request in a string
    // (posit-dev/positron#1884)
    let Some(context) = context_triggered_at("'foo$<|>'", '$') else {
        panic!("no context");
    };
    assert_eq!(
        context.kind,
        ContextKind::String(StringContext {
            token: StringToken {
                range: range(0, 6),
                prefix: String::from("'foo$"),
                closed: true,
            },
            site: other(),
            trigger: Some('$'),
        })
    );
}
