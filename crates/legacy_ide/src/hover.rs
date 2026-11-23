//
// hover.rs
//
// Copyright (C) 2022-2026 Posit Software, PBC. All rights reserved.
//
//

use aether_lsp_utils::proto::PositionEncoding;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use tower_lsp_server::ls_types::Position;
use tree_sitter::Node;

use crate::db::LegacyDb;
use crate::document_context::DocumentContext;
use crate::traits::node::NodeExt;
use crate::treesitter::NodeTypeExt;

/// A help topic recognized under the cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct HoverTopic {
    /// Topic text, `f` in `pkg::f`.
    pub topic: String,
    /// Package of `pkg::f`, `None` for a bare name.
    pub package: Option<String>,
    /// Range of the topic's name in the file, `f` in `pkg::f`. The cursor can
    /// be beside the name, as in `f  (x)` with the cursor before `(`, so this
    /// rather than the cursor identifies the name for static lookups.
    pub range: TextRange,
}

/// Recognizes the topic at `position` in `pkg::name` or the function of a
/// call. Returns `None` elsewhere, since a bare identifier may not name a
/// help topic.
pub fn hover_topic(
    db: &dyn LegacyDb,
    file: File,
    position: Position,
    encoding: PositionEncoding,
) -> anyhow::Result<Option<HoverTopic>> {
    let Some(context) = DocumentContext::from_position(db, file, position, encoding, None)? else {
        return Ok(None);
    };
    let node = context.closest_node;

    if !node.is_identifier_or_string() && !node.is_keyword() {
        return Ok(None);
    }

    hover_context(node, &context)
}

fn hover_context(node: Node, context: &DocumentContext) -> anyhow::Result<Option<HoverTopic>> {
    // if the parent node is a namespace call, use that node instead
    // TODO: What if the user hovers the cursor over 'dplyr' in e.g. 'dplyr::mutate'?
    let mut node = node;
    if let Some(parent) = node.parent() {
        if parent.is_namespace_operator() {
            node = parent;
        }
    }

    // if we have a namespace call, use that to provide a qualified topic
    if node.is_namespace_operator() {
        // An operand is missing while the user is typing, as in `utils::`
        let (Some(lhs), Some(rhs)) = (
            node.child_by_field_name("lhs"),
            node.child_by_field_name("rhs"),
        ) else {
            return Ok(None);
        };

        let ok = lhs.is_identifier_or_string() && rhs.is_identifier_or_string();

        if !ok {
            return Ok(None);
        }

        let package = lhs.node_to_string(context.contents)?;
        let topic = rhs.node_to_string(context.contents)?;
        return Ok(Some(HoverTopic {
            topic,
            package: Some(package),
            range: node_range(&rhs)?,
        }));
    }

    // otherwise, check for an identifier or a string
    if node.is_identifier_or_string() || node.is_keyword() {
        // only provide documentation for function calls for now,
        // since bare identifiers might not match the topic we expect
        if let Some(parent) = node.parent() {
            if !parent.is_call() {
                return Ok(None);
            }
        }

        // otherwise, use it
        let topic = node.node_to_string(context.contents)?;
        return Ok(Some(HoverTopic {
            topic,
            package: None,
            range: node_range(&node)?,
        }));
    }

    Ok(None)
}

fn node_range(node: &Node) -> anyhow::Result<TextRange> {
    let start = TextSize::from(u32::try_from(node.start_byte())?);
    let end = TextSize::from(u32::try_from(node.end_byte())?);
    Ok(TextRange::new(start, end))
}

#[cfg(test)]
mod tests {
    use aether_lsp_utils::proto::PositionEncoding;
    use biome_rowan::TextRange;
    use biome_rowan::TextSize;
    use tower_lsp_server::ls_types::Position;

    use crate::document_context::DocumentFixture;
    use crate::fixtures::point_from_cursor;
    use crate::hover::hover_topic;
    use crate::hover::HoverTopic;

    fn hover_topic_at_cursor(code: &str) -> anyhow::Result<Option<HoverTopic>> {
        let (text, point) = point_from_cursor(code);
        let doc = DocumentFixture::new(&text);
        let position = Position::new(point.row as u32, point.column as u32);
        hover_topic(doc.db(), doc.file(), position, PositionEncoding::Utf8)
    }

    fn range(start: u32, end: u32) -> TextRange {
        TextRange::new(TextSize::from(start), TextSize::from(end))
    }

    #[test]
    fn test_hover_topic_call() {
        assert_eq!(
            hover_topic_at_cursor("x <- 1\nhe@ad(x)").unwrap(),
            Some(HoverTopic {
                topic: String::from("head"),
                package: None,
                range: range(7, 11),
            })
        );
    }

    #[test]
    fn test_hover_topic_namespace() {
        assert_eq!(
            hover_topic_at_cursor("utils::he@ad(x)").unwrap(),
            Some(HoverTopic {
                topic: String::from("head"),
                package: Some(String::from("utils")),
                range: range(7, 11),
            })
        );
    }

    #[test]
    fn test_hover_topic_range_is_the_name_not_the_cursor() {
        // The cursor before `(` still recognizes `mean`
        let topic = hover_topic_at_cursor("mean @ (1)").unwrap().unwrap();
        assert_eq!(topic.topic, "mean");
        assert_eq!(topic.range, range(0, 4));
    }

    #[test]
    fn test_hover_topic_bare_identifier_is_none() {
        assert_eq!(hover_topic_at_cursor("he@ad").unwrap(), None);
    }

    #[test]
    fn test_hover_topic_past_end_of_document_is_none() {
        // A stale position from before the buffer shrank to one line
        let doc = DocumentFixture::new("f()");
        let topic = hover_topic(
            doc.db(),
            doc.file(),
            Position::new(1, 0),
            PositionEncoding::Utf8,
        );
        assert_eq!(topic.unwrap(), None);
    }

    #[test]
    fn test_hover_topic_incomplete_namespace_is_none() {
        assert_eq!(hover_topic_at_cursor("ut@ils::").unwrap(), None);
        assert_eq!(hover_topic_at_cursor("utils::@").unwrap(), None);
    }
}
