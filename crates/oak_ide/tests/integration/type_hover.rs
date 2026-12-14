use oak_db::OakDatabase;
use oak_ide::type_hover;

use crate::support::upsert_at_cursor;

fn type_hover_at_cursor(code: &str) -> Option<String> {
    let mut db = OakDatabase::new();
    let (file, cursor) = upsert_at_cursor(&mut db, code);
    type_hover(&db, file, cursor)
}

#[test]
fn test_name_shows_its_type() {
    assert_eq!(
        type_hover_at_cursor("a <- \"helpers.R\"\n<|>a\n"),
        Some(String::from("\"helpers.R\""))
    );
    assert_eq!(
        type_hover_at_cursor("a <- if (k) \"x\" else NULL\n<|>a\n"),
        Some(String::from("\"x\" | NULL"))
    );
}

#[test]
fn test_bound_name_shows_the_bound_type() {
    assert_eq!(
        type_hover_at_cursor("<|>a <- c(1L, NA)\n"),
        Some(String::from("c(1L, NA)"))
    );
}

#[test]
fn test_unknown_type_shows_nothing() {
    assert_eq!(type_hover_at_cursor("a <- f()\n<|>a\n"), None);
    assert_eq!(type_hover_at_cursor("<|>a\n"), None);
}

#[test]
fn test_union_with_unknown_member_shows_its_known_members() {
    assert_eq!(
        type_hover_at_cursor("a <- if (k) \"x\" else f()\n<|>a\n"),
        Some(String::from("\"x\" | Unknown"))
    );
}

#[test]
fn test_offset_off_a_token_shows_nothing() {
    assert_eq!(type_hover_at_cursor("a <- 1\n<|>\n"), None);
}

#[test]
fn test_argument_name_shows_nothing() {
    assert_eq!(
        type_hover_at_cursor("a <- c(1, <|>recursive = TRUE)\n"),
        None
    );
}

#[test]
fn package_function_values_show_declared_headers() {
    for code in ["g <- stop; <|>g", "base::<|>stop"] {
        assert_eq!(
            type_hover_at_cursor(code),
            Some(String::from(
                "function(..., call. = TRUE, domain = NULL) -> Never"
            ))
        );
    }
}

#[test]
fn hover_on_a_string_head() {
    assert_eq!(
        type_hover_at_cursor(r#"foo <- function(x) x; "f<|>oo"(1)"#),
        Some(String::from("function(x)"))
    );
}
