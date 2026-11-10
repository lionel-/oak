use oak_completion::ContextKind;
use oak_completion::Reference;

use crate::support::context;
use crate::support::context_at;
use crate::support::general;
use crate::support::no_name;
use crate::support::typed;

fn roxygen(typed_tag: Option<&str>) -> ContextKind {
    ContextKind::Roxygen {
        typed_tag: typed_tag.map(str::to_string),
    }
}

#[test]
fn test_plain_comment_completes_nothing() {
    assert_eq!(context_at("#<|> mean"), None);
    assert_eq!(context_at("# mea<|>n"), None);
    assert_eq!(context_at("x <- 1\n# comm<|>ent\ny"), None);
}

#[test]
fn test_comment_after_code_comes_before_the_last_token() {
    // The last token before the cursor is the `1`, so the comment must be
    // found first
    assert_eq!(context_at("f <- 1 # comm<|>ent"), None);
    assert_eq!(context_at("f <- 1 # comment<|>"), None);
}

#[test]
fn test_cursor_before_a_comment_is_outside_it() {
    assert_eq!(
        context_at("<|># comment"),
        context(
            general(None, None, None, true),
            0,
            None,
            no_name(0, Reference::Call)
        )
    );
}

#[test]
fn test_roxygen_tag_mid_file() {
    assert_eq!(
        context_at("#' @par<|>\nx"),
        context(
            roxygen(Some("par")),
            7,
            typed(4, "par"),
            no_name(7, Reference::Call)
        )
    );

    assert_eq!(
        context_at("x <- 1\n#' @par<|>\ny"),
        context(
            roxygen(Some("par")),
            14,
            typed(11, "par"),
            no_name(14, Reference::Call)
        )
    );
}

#[test]
fn test_roxygen_tag_at_end_of_file() {
    // The comment is leading trivia of EOF
    assert_eq!(
        context_at("#' @par<|>"),
        context(
            roxygen(Some("par")),
            7,
            typed(4, "par"),
            no_name(7, Reference::Call)
        )
    );
}

#[test]
fn test_roxygen_empty_tag() {
    assert_eq!(
        context_at("#' @<|>"),
        context(
            roxygen(Some("")),
            4,
            typed(4, ""),
            no_name(4, Reference::Call)
        )
    );
}

#[test]
fn test_roxygen_tag_ignores_text_after_cursor() {
    assert_eq!(
        context_at("#' @par<|>am x"),
        context(
            roxygen(Some("par")),
            7,
            typed(4, "par"),
            no_name(7, Reference::Call)
        )
    );
}

#[test]
fn test_roxygen_outside_a_tag() {
    assert_eq!(
        context_at("#' @param x<|>"),
        context(roxygen(None), 11, None, no_name(11, Reference::Call))
    );

    assert_eq!(
        context_at("#' Title<|>\nf <- function() NULL"),
        context(roxygen(None), 8, None, no_name(8, Reference::Call))
    );
}
