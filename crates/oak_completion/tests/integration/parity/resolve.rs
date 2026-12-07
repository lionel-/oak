//! Port of `test_resolve_target()` in
//! `crates/ark/src/lsp/completions/resolve.rs`.

use oak_completion::CalleeTopic;
use oak_completion::CompletionData;
use oak_completion::ResolveRequest;
use serde_json::json;

// Ark serializes the package name. Oak keeps package identity in the
// candidate's documentation target instead, and a package item's request
// takes the package name from the item's label. Oak builds package-name items
// for `library(|)`, which are `Unknown` and can get a host fallback request,
// like the ones Ark's session sources build.
#[test]
fn test_resolve_target() {
    let keyword = CompletionData::Keyword {
        name: "for".to_string(),
    };
    assert_eq!(keyword.resolve_request("for"), None);

    let function = CompletionData::Function {
        name: "paste".to_string(),
    };
    assert_eq!(
        function.resolve_request("paste"),
        Some(ResolveRequest::Function {
            name: String::from("paste"),
        })
    );

    let topic = CalleeTopic {
        name: "paste".to_string(),
        written_package: Some("base".to_string()),
    };
    let parameter = CompletionData::Parameter {
        name: "sep".to_string(),
        callee: "base::paste".to_string(),
        topic: Some(topic.clone()),
    };
    assert_eq!(
        parameter.resolve_request("sep = "),
        Some(ResolveRequest::Parameter {
            name: String::from("sep"),
            callee: String::from("base::paste"),
            topic: Some(topic),
        })
    );

    // A callee naming no topic, as `obj$f`, keeps only its source text.
    let member_parameter = CompletionData::Parameter {
        name: "x".to_string(),
        callee: "obj$f".to_string(),
        topic: None,
    };
    assert_eq!(
        member_parameter.resolve_request("x = "),
        Some(ResolveRequest::Parameter {
            name: String::from("x"),
            callee: String::from("obj$f"),
            topic: None,
        })
    );

    let namespace_object = CompletionData::NamespaceObject {
        name: "osVersion".to_string(),
    };
    assert_eq!(
        namespace_object.resolve_request("osVersion"),
        Some(ResolveRequest::Topic {
            name: String::from("osVersion"),
        })
    );

    assert_eq!(
        CompletionData::Package.resolve_request("pkg"),
        Some(ResolveRequest::Package {
            name: String::from("pkg"),
        })
    );

    assert!(serde_json::from_value::<CompletionData>(json!({ "Bogus": {} })).is_err());
}
