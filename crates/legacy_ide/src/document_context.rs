//
// document_context.rs
//
// Copyright (C) 2023 Posit Software, PBC. All rights reserved.
//
//

use aether_lsp_utils::proto::PositionEncoding;
#[cfg(test)]
use oak_db::File;
#[cfg(test)]
use oak_db::OakDatabase;
use tree_sitter::Node;
use tree_sitter::Point;

#[cfg(test)]
use crate::db::test_file;
#[cfg(test)]
use crate::db::FileLegacyExt;
use crate::traits::node::NodeExt;
use crate::treesitter::NodeType;
use crate::treesitter::NodeTypeExt;

#[derive(Debug)]
pub struct DocumentContext<'a> {
    /// We store extracted components of a `File` + `&dyn LegacyDb` here because
    /// the latter can't be sent to the R thread via `r_task()` or `try_r_task()`.
    pub tree: &'a tree_sitter::Tree,
    pub contents: &'a str,
    pub line_index: &'a biome_line_index::LineIndex,
    pub encoding: PositionEncoding,
    /// The smallest node spanning `point`. [`DocumentContext::new()`]
    /// substitutes `closest_node` when that node is the whole argument list
    /// and the cursor follows an argument's `=`.
    pub node: Node<'a>,
    /// The node closest to `point`, which can lie beside it rather than span
    /// it. Completions use it when the useful syntax is next to the cursor
    /// rather than around it.
    pub closest_node: Node<'a>,
    pub point: Point,
    pub trigger: Option<String>,
}

impl<'a> DocumentContext<'a> {
    /// Builds a context at `point`. Panics when no node spans `point`.
    pub fn new(
        tree: &'a tree_sitter::Tree,
        contents: &'a str,
        line_index: &'a biome_line_index::LineIndex,
        encoding: PositionEncoding,
        point: Point,
        trigger: Option<String>,
    ) -> Self {
        // `find_closest_node_to_point()` descends from the same smallest
        // spanning node, so it finds a node whenever `node` exists.
        let (Some(node), Some(closest_node)) = (
            tree.root_node().find_smallest_spanning_node(point),
            tree.root_node().find_closest_node_to_point(point),
        ) else {
            panic!(
                "Failed to find spanning node containing point: {point} with contents '{contents}'"
            );
        };

        // Fix up node selection in an edge case that arises from how cursor
        // position interacts with node span semantics.
        //
        // Tree-sitter node coordinates refer to position BETWEEN characters.
        // Node spans are inclusive on the left and exclusive on the right, in
        // terms of whether a cursor is considered to be inside the node.
        //
        //       0  1  2  3  4  5  6  7  8
        //       ┌──┬──┬──┬──┬──┬──┬──┬──┐
        //   0   │ o│ p│ t│ i│ o│ n│ s│ (│
        //       └──┴──┴──┴──┴──┴──┴──┴──┘
        //
        //       0  1  2  3  4  5  6    program [0, 0] - [3, 0]
        //       ┌──┬──┬──┬──┬──┬──┐      call [0, 0] - [2, 1]
        //   1   │  │  │ a│  │ =│  │        function: identifier [0, 0] - [0, 7]
        //       └──┴──┴──┴──┴──┴──┘        arguments: arguments [0, 7] - [2, 1]
        //                                    open: ( [0, 7] - [0, 8]
        //       0  1                         argument: argument [1, 2] - [1, 5]
        //       ┌──┐                           name: identifier [1, 2] - [1, 3]
        //   2   │ )│                           = [1, 4] - [1, 5]
        //       └──┘                         close: ) [2, 0] - [2, 1]
        //
        // Imagine the cursor is at [1, 6], i.e. the end of the second line.
        // The smallest spanning node is, counterintuitively, the 'Arguments'
        // node.
        // It is more favorable for completions to start in (or in a child of)
        // the 'Argument' node (with text "a = ").
        // In this case, `closest_node` is the anonymous "=" node and is a
        // better candidate for completions.
        let node = if node.node_type() == NodeType::Arguments &&
            closest_node.node_type() == NodeType::Anonymous(String::from("="))
        {
            closest_node
        } else {
            node
        };

        DocumentContext {
            tree,
            contents,
            line_index,
            encoding,
            node,
            closest_node,
            point,
            trigger,
        }
    }
}

/// A standalone test document for code that takes a [`DocumentContext`].
/// Its context borrows the database's cached tree and line
/// index, as request handlers do.
#[cfg(test)]
pub(crate) struct DocumentFixture {
    db: OakDatabase,
    file: File,
}

#[cfg(test)]
impl DocumentFixture {
    /// Holds `contents` as the file `file:///test.R`, built by
    /// [`test_file()`].
    pub(crate) fn new(contents: &str) -> Self {
        let (db, file) = test_file(contents);
        Self { db, file }
    }

    /// Builds a context using UTF-16 position encoding.
    pub(crate) fn context(&self, point: Point) -> DocumentContext<'_> {
        DocumentContext::new(
            self.file.tree_sitter(&self.db),
            self.file.source_text(&self.db).as_str(),
            self.file.line_index(&self.db),
            PositionEncoding::Wide(biome_line_index::WideEncoding::Utf16),
            point,
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::point_from_cursor;
    use crate::treesitter::NodeType;
    use crate::treesitter::NodeTypeExt;

    #[test]
    fn test_document_context_start_of_document() {
        // Empty document
        let (text, point) = point_from_cursor("@");
        let doc = DocumentFixture::new(&text);
        let context = doc.context(point);
        assert_eq!(context.node.node_as_str(context.contents).unwrap(), "");

        // Start of document with text
        let (text, point) = point_from_cursor("@1 + 1");
        let doc = DocumentFixture::new(&text);
        let context = doc.context(point);
        assert_eq!(context.node.node_as_str(context.contents).unwrap(), "1");
    }

    #[test]
    fn test_document_context_end_of_identifier() {
        // Cursor at end of identifier "lib" at position (0, 3)
        // This reproduced a panic where find_smallest_spanning_node returned None
        let (text, point) = point_from_cursor("lib@");
        let doc = DocumentFixture::new(&text);
        let context = doc.context(point);
        // The node should be the identifier "lib"
        assert_eq!(context.node.node_as_str(context.contents).unwrap(), "lib");
    }

    #[test]
    fn test_document_context_cursor_on_empty_line() {
        // as if we're about to type on the second line
        let (text, point) = point_from_cursor("toupper(letters)\n@");
        let doc = DocumentFixture::new(&text);
        let context = doc.context(point);

        assert_eq!(context.node.node_type(), NodeType::Program);
        assert_eq!(
            context.node.node_as_str(context.contents).unwrap(),
            "toupper(letters)\n"
        );

        assert_eq!(
            context.closest_node.node_type(),
            NodeType::Anonymous(String::from(")"))
        );
        assert_eq!(
            context.closest_node.node_as_str(context.contents).unwrap(),
            ")"
        );
    }
}
