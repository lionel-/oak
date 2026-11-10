//! Port of `test_resolve_target()` in
//! `crates/ark/src/lsp/completions/resolve.rs`.

use oak_completion::CompletionData;
use oak_completion::PackageBuild;
use oak_completion::ResolveTarget;
use oak_completion::resolve_target;
use serde_json::json;
use tower_lsp_server::ls_types::CompletionItem;

fn item_with_data(data: Option<serde_json::Value>) -> CompletionItem {
    CompletionItem {
        label: "item".to_string(),
        data,
        ..Default::default()
    }
}

fn item_for(data: CompletionData) -> CompletionItem {
    item_with_data(Some(serde_json::to_value(data).unwrap()))
}

fn base() -> PackageBuild {
    PackageBuild::Installed {
        directory: "/library/base".to_string(),
        name: "base".to_string(),
        version: Some("4.5.0".to_string()),
        built: None,
    }
}

// Unlisted difference: items name their package by `PackageBuild`, the
// identity the help cache keys on, where Ark names it by its name, and a
// parameter's target gains the callee's package. Ark's `Package` target has
// no counterpart: only Ark's session sources (the search path and custom
// callbacks) build package name items.
#[test]
fn test_resolve_target() {
    let keyword = item_for(CompletionData::Keyword {
        name: "for".to_string(),
    });
    assert_eq!(resolve_target(&keyword).unwrap(), None);

    let function = item_for(CompletionData::Function {
        name: "paste".to_string(),
        package: Some(base()),
    });
    assert_eq!(
        resolve_target(&function).unwrap(),
        Some(ResolveTarget::Function {
            name: String::from("paste"),
            package: Some(base()),
        })
    );

    let parameter = item_for(CompletionData::Parameter {
        name: "sep".to_string(),
        function: "paste".to_string(),
        package: Some(base()),
    });
    assert_eq!(
        resolve_target(&parameter).unwrap(),
        Some(ResolveTarget::Parameter {
            name: String::from("sep"),
            function: String::from("paste"),
            package: Some(base()),
        })
    );

    let namespace_object = item_for(CompletionData::NamespaceObject {
        name: "osVersion".to_string(),
        package: Some(base()),
    });
    assert_eq!(
        resolve_target(&namespace_object).unwrap(),
        Some(ResolveTarget::Topic {
            name: String::from("osVersion"),
            package: base(),
        })
    );

    assert!(resolve_target(&item_with_data(None)).is_err());
    assert!(resolve_target(&item_with_data(Some(json!({ "Bogus": {} })))).is_err());
}
