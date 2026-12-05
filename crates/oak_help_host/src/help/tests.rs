use serde_json::json;
use tower_lsp_server::ls_types::CompletionItem;

use super::ResolveItems;

fn item(label: &str, id: u64) -> CompletionItem {
    CompletionItem {
        label: label.to_owned(),
        data: Some(json!({ "oakHelp": id })),
        ..Default::default()
    }
}

/// Each connection has its own table, and a client can send an item from
/// another connection. Its id must not name an entry of this table, even for
/// an item with the same label.
#[test]
fn test_resolve_items_treat_an_id_from_another_table_as_unknown() {
    let mut first = ResolveItems::default();
    let mut second = ResolveItems::default();
    let first_id = first.insert("first");
    let second_id = second.insert("second");

    assert_eq!(first.get(&item("na.rm = ", first_id)), Some(&"first"));
    assert_eq!(second.get(&item("na.rm = ", second_id)), Some(&"second"));
    assert_eq!(second.get(&item("na.rm = ", first_id)), None);
}
