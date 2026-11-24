//! Port of `test_resolve_target()` in
//! `crates/ark/src/lsp/completions/resolve.rs`.

use oak_completion::CompletionData;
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

// Ark serializes the package name. Oak keeps package identity in the
// candidate's documentation target instead. Oak has no `Package` target
// because only Ark's session sources (the search path and custom callbacks)
// build package-name items.
#[test]
fn test_resolve_target() {
    let keyword = item_for(CompletionData::Keyword {
        name: "for".to_string(),
    });
    assert_eq!(resolve_target(&keyword).unwrap(), None);

    let function = item_for(CompletionData::Function {
        name: "paste".to_string(),
    });
    assert_eq!(
        resolve_target(&function).unwrap(),
        Some(ResolveTarget::Function {
            name: String::from("paste"),
        })
    );

    let parameter = item_for(CompletionData::Parameter {
        name: "sep".to_string(),
        function: "paste".to_string(),
    });
    assert_eq!(
        resolve_target(&parameter).unwrap(),
        Some(ResolveTarget::Parameter {
            name: String::from("sep"),
            function: String::from("paste"),
        })
    );

    let namespace_object = item_for(CompletionData::NamespaceObject {
        name: "osVersion".to_string(),
    });
    assert_eq!(
        resolve_target(&namespace_object).unwrap(),
        Some(ResolveTarget::Topic {
            name: String::from("osVersion"),
        })
    );

    assert!(resolve_target(&item_with_data(None)).is_err());
    assert!(resolve_target(&item_with_data(Some(json!({ "Bogus": {} })))).is_err());
}
