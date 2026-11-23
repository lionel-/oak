//
// document_context.rs
//
// Copyright (C) 2023 Posit Software, PBC. All rights reserved.
//
//

use aether_lsp_utils::proto::PositionEncoding;
#[cfg(test)]
use aether_path::FilePath;
use oak_db::File;
#[cfg(test)]
use oak_db::OakDatabase;
#[cfg(test)]
use oak_scan::DbScan;
use tower_lsp_server::ls_types::Position;
use tree_sitter::Node;
use tree_sitter::Point;
#[cfg(test)]
use url::Url;

use crate::coordinates::tree_sitter_point_from_lsp_position;
use crate::db::FileLegacyExt;
use crate::db::LegacyDb;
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
    pub node: Node<'a>,
    /// Formerly known just as "node". This renaming unblocks completion
    /// improvements, where we really do want to focus on the smallest node
    /// that **actually contains** the point. Future cleanup elsewhere in the
    /// language server might allow us to standardize on just "node" again,
    /// although I suspect hover might always require a notion of closest node.
    pub closest_node: Node<'a>,
    pub point: Point,
    pub trigger: Option<String>,
}

impl<'a> DocumentContext<'a> {
    /// Builds a context at an LSP `position` in `file`, borrowing the
    /// database's cached tree and line index.
    ///
    /// Returns `None` when no node spans `position`, such as a position past
    /// the end of the document. A request can carry such a position when the
    /// editor sent it against a buffer that has since shrunk.
    pub fn from_position(
        db: &'a dyn LegacyDb,
        file: File,
        position: Position,
        encoding: PositionEncoding,
        trigger: Option<String>,
    ) -> anyhow::Result<Option<Self>> {
        let line_index = file.line_index(db);
        let point = tree_sitter_point_from_lsp_position(position, line_index, encoding)?;
        Ok(Self::try_new(
            file.tree_sitter(db),
            file.source_text(db).as_str(),
            line_index,
            encoding,
            point,
            trigger,
        ))
    }

    /// Like [`DocumentContext::try_new()`], but panics when no node spans
    /// `point`.
    pub fn new(
        tree: &'a tree_sitter::Tree,
        contents: &'a str,
        line_index: &'a biome_line_index::LineIndex,
        encoding: PositionEncoding,
        point: Point,
        trigger: Option<String>,
    ) -> Self {
        let Some(context) = Self::try_new(tree, contents, line_index, encoding, point, trigger)
        else {
            panic!(
                "Failed to find spanning node containing point: {point} with contents '{contents}'"
            );
        };
        context
    }

    /// Builds a context at `point`. Returns `None` when no node spans `point`.
    pub fn try_new(
        tree: &'a tree_sitter::Tree,
        contents: &'a str,
        line_index: &'a biome_line_index::LineIndex,
        encoding: PositionEncoding,
        point: Point,
        trigger: Option<String>,
    ) -> Option<Self> {
        let node = tree.root_node().find_smallest_spanning_node(point)?;

        // `find_closest_node_to_point()` descends from the same smallest
        // spanning node, so it finds a node whenever `node` exists.
        let closest_node = tree.root_node().find_closest_node_to_point(point)?;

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

        Some(DocumentContext {
            tree,
            contents,
            line_index,
            encoding,
            node,
            closest_node,
            point,
            trigger,
        })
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
    /// Opens `contents` as the editor buffer `file:///test.R`.
    pub(crate) fn new(contents: &str) -> Self {
        let mut db = OakDatabase::new();
        let path = FilePath::from_url(&Url::parse("file:///test.R").unwrap());
        let file = db.upsert_editor(path, contents.to_string());
        Self { db, file }
    }

    pub(crate) fn db(&self) -> &OakDatabase {
        &self.db
    }

    pub(crate) fn file(&self) -> File {
        self.file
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
