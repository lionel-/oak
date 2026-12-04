use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::File;
use oak_db::OutlineSymbolKind;

/// A document outline entry with its children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentSymbol {
    /// The display name. See [`oak_db::OutlineSymbol::name`].
    pub name: String,
    pub kind: DocumentSymbolKind,
    /// `function(a, b)` for a function, `function()` for a method.
    pub detail: Option<String>,
    /// The byte range of the whole entry.
    pub range: TextRange,
    /// The byte range of the name within `range`. A section's name is its
    /// heading comment.
    pub name_range: TextRange,
    /// Nested entries in source order.
    pub children: Vec<DocumentSymbol>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentSymbolKind {
    /// A function literal bound by an assignment or `assign()`.
    Function,
    /// Any other value bound by an assignment or `assign()`.
    Variable,
    /// A named argument whose value is a function literal, such as an R6
    /// method.
    Method,
    /// A `test_that()` call with a literal description.
    Test,
    /// A comment heading such as `# Section ----`.
    Section,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DocumentSymbolOptions {
    /// Also list non-function bindings inside calls and function bodies.
    /// Function definitions and top-level bindings are listed regardless.
    pub include_assignments_in_blocks: bool,
}

/// The outline of `file` as a tree, from [`File::outline()`].
///
/// When [`DocumentSymbolOptions::include_assignments_in_blocks`] is off,
/// bindings inside calls and function bodies are left out and the entries
/// nested in them move up to the nearest listed ancestor.
pub fn document_symbols(
    db: &dyn Db,
    file: File,
    options: DocumentSymbolOptions,
) -> Vec<DocumentSymbol> {
    let outline = file.outline(db);

    let mut nodes: Vec<Option<DocumentSymbol>> = Vec::with_capacity(outline.len());
    // Maps each entry to itself if retained, or to its nearest retained
    // ancestor so children of filtered entries keep their nesting.
    let mut listed_as: Vec<Option<usize>> = Vec::with_capacity(outline.len());

    for (index, symbol) in outline.iter().enumerate() {
        let kind = match symbol.kind {
            OutlineSymbolKind::Function => DocumentSymbolKind::Function,
            OutlineSymbolKind::Variable { in_block } => {
                if in_block && !options.include_assignments_in_blocks {
                    nodes.push(None);
                    listed_as.push(symbol.parent.and_then(|parent| listed_as[parent]));
                    continue;
                }
                DocumentSymbolKind::Variable
            },
            OutlineSymbolKind::Method => DocumentSymbolKind::Method,
            OutlineSymbolKind::Test => DocumentSymbolKind::Test,
            OutlineSymbolKind::Section => DocumentSymbolKind::Section,
        };

        nodes.push(Some(DocumentSymbol {
            name: symbol.name.clone(),
            kind,
            detail: symbol.detail.clone(),
            range: symbol.range,
            name_range: symbol.name_range,
            children: Vec::new(),
        }));
        listed_as.push(Some(index));
    }

    // Parents precede children in the flat outline. Walking backwards builds
    // each subtree before attaching it to its parent, with siblings reversed.
    let mut roots = Vec::new();
    for index in (0..outline.len()).rev() {
        let Some(mut node) = nodes[index].take() else {
            continue;
        };
        node.children.reverse();

        let parent = outline[index].parent.and_then(|parent| listed_as[parent]);
        match parent.and_then(|parent| nodes[parent].as_mut()) {
            Some(parent) => parent.children.push(node),
            None => roots.push(node),
        }
    }
    roots.reverse();

    roots
}
