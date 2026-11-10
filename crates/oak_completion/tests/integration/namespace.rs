use oak_completion::ArgumentsStatus;
use oak_completion::ContextKind;
use oak_completion::Reference;
use oak_db::NamespaceVisibility;

use crate::support::context;
use crate::support::context_at;
use crate::support::general;
use crate::support::name;
use crate::support::no_name;
use crate::support::quoted_name;
use crate::support::quoted_typed;
use crate::support::typed;

fn namespace(package: &str, visibility: NamespaceVisibility) -> ContextKind {
    ContextKind::Namespace {
        package: package.to_string(),
        visibility,
    }
}

#[test]
fn test_after_namespace_operator() {
    assert_eq!(
        context_at("utils::<|>"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            7,
            None,
            no_name(7, Reference::Call)
        )
    );

    assert_eq!(
        context_at("utils:::<|>"),
        context(
            namespace("utils", NamespaceVisibility::Internal),
            8,
            None,
            no_name(8, Reference::Call)
        )
    );
}

#[test]
fn test_quoted_package_name() {
    assert_eq!(
        context_at("`utils`::<|>"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            9,
            None,
            no_name(9, Reference::Call)
        )
    );

    assert_eq!(
        context_at("\"utils\"::<|>"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            9,
            None,
            no_name(9, Reference::Call)
        )
    );
}

#[test]
fn test_namespace_before_another_line() {
    // Air ends `utils::` at the newline, so `foo` is its own statement
    assert_eq!(
        context_at("utils::<|>\nfoo"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            7,
            None,
            no_name(7, Reference::Call)
        )
    );

    assert_eq!(
        context_at("utils::\n<|>"),
        context(
            general(None, None, None, true),
            8,
            None,
            no_name(8, Reference::Call)
        )
    );
}

#[test]
fn test_typed_name_after_namespace() {
    assert_eq!(
        context_at("utils::hea<|>"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            10,
            typed(7, "hea"),
            name("hea", 7, Reference::Call, ArgumentsStatus::Absent, true)
        )
    );
}

#[test]
fn test_cursor_in_the_middle_of_a_namespaced_name() {
    assert_eq!(
        context_at("utils::hea<|>d"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            10,
            typed(7, "hea"),
            name("head", 7, Reference::Call, ArgumentsStatus::Absent, false)
        )
    );
}

#[test]
fn test_unclosed_backquoted_name_after_namespace() {
    assert_eq!(
        context_at("utils::`hea<|>"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            11,
            quoted_typed(7, "`hea", "hea"),
            quoted_name("hea", 7, 11, Reference::Call, true)
        )
    );

    assert_eq!(
        context_at("utils:::`hea<|>"),
        context(
            namespace("utils", NamespaceVisibility::Internal),
            12,
            quoted_typed(8, "`hea", "hea"),
            quoted_name("hea", 8, 12, Reference::Call, true)
        )
    );

    // Air ends `utils::` at the newline, as for a name
    assert_eq!(
        context_at("utils::\n`hea<|>"),
        context(
            general(None, None, None, true),
            12,
            quoted_typed(8, "`hea", "hea"),
            quoted_name("hea", 8, 12, Reference::Call, true)
        )
    );
}

#[test]
fn test_closed_backquoted_name_after_namespace() {
    assert_eq!(
        context_at("utils::`hea<|>`"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            11,
            quoted_typed(7, "`hea", "hea"),
            quoted_name("hea", 7, 12, Reference::Call, false)
        )
    );
}

#[test]
fn test_backquoted_name_after_namespace_in_call() {
    assert_eq!(
        context_at("f(utils::`hea<|>"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            13,
            quoted_typed(9, "`hea", "hea"),
            quoted_name("hea", 9, 13, Reference::Call, true)
        )
    );

    // The rest of the file after the cursor isn't part of the name
    assert_eq!(
        context_at("f(utils::`hea<|>)"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            13,
            quoted_typed(9, "`hea", "hea"),
            quoted_name("hea", 9, 13, Reference::Call, true)
        )
    );

    assert_eq!(
        context_at("debug(utils::`hea<|>)"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            17,
            quoted_typed(13, "`hea", "hea"),
            quoted_name("hea", 13, 17, Reference::Value, true)
        )
    );

    assert_eq!(
        context_at("f(utils::`hea<|>`)"),
        context(
            namespace("utils", NamespaceVisibility::Exported),
            13,
            quoted_typed(9, "`hea", "hea"),
            quoted_name("hea", 9, 14, Reference::Call, false)
        )
    );
}

#[test]
fn test_cursor_in_package_name_completes_nothing() {
    assert_eq!(context_at("uti<|>ls::head"), None);
    assert_eq!(context_at("utils<|>::head"), None);
}

#[test]
fn test_whitespace_after_namespace_operator_completes_nothing() {
    assert_eq!(context_at("utils:: <|>"), None);
}

#[test]
fn test_single_colon_completes_nothing() {
    assert_eq!(context_at("utils:<|>"), None);
    assert_eq!(context_at("1:<|>"), None);
}
