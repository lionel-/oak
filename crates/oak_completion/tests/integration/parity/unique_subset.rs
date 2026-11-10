//! Port of `test_string_subset_object()` in
//! `crates/ark/src/lsp/completions/sources/unique/subset.rs`.

use oak_completion::ContextKind;
use oak_completion::StringSite;

use super::kind_at;

/// The object of the subset string at the cursor, `None` for another string.
fn subset_object_at(code: &str) -> Option<String> {
    match kind_at(code) {
        Some(ContextKind::String(string)) => match string.site {
            StringSite::Subset { object } => Some(object),
            StringSite::Other { .. } => None,
        },
        kind => panic!("not a string: {kind:?}"),
    }
}

#[test]
fn test_string_subset_object() {
    let foo = Some(String::from("foo"));

    assert_eq!(subset_object_at(r#"foo["<|>"]"#), foo);

    assert_eq!(subset_object_at(r#"foo[["<|>"]]"#), foo);

    assert_eq!(subset_object_at(r#"foo[, "<|>"]"#), foo);

    assert_eq!(subset_object_at(r#"foo[c("<|>")]"#), foo);

    assert_eq!(subset_object_at(r#"foo[c("a", "<|>")]"#), foo);

    // Unlike `c()`, an arbitrary call can use its string for another purpose.
    assert_eq!(subset_object_at(r#"foo[fn("<|>")]"#), None);

    // Recognition does not require the object to exist.
    assert_eq!(
        subset_object_at(r#"not_real["<|>"]"#),
        Some(String::from("not_real"))
    );
}
