//! Tests how the flat `File::outline()` becomes a tree and how
//! `include_assignments_in_blocks` filters it. The walk itself is covered by
//! `oak_db`'s `File::outline()` tests.

use oak_db::OakDatabase;
use oak_ide::document_symbols;
use oak_ide::DocumentSymbol;
use oak_ide::DocumentSymbolKind;
use oak_ide::DocumentSymbolKind::Function;
use oak_ide::DocumentSymbolKind::Method;
use oak_ide::DocumentSymbolKind::Section;
use oak_ide::DocumentSymbolKind::Variable;
use oak_ide::DocumentSymbolOptions;

use crate::support::range;
use crate::support::upsert;

const SOURCE: &str = "\
f <- function() {
  x <- list(
    m = function() 1
  )
  # Inner ----
  y <- 2
}
z <- 3
";

/// One `(depth, name, kind)` per symbol, depth first in source order.
fn tree(
    contents: &str,
    include_assignments_in_blocks: bool,
) -> Vec<(usize, String, DocumentSymbolKind)> {
    fn walk(
        symbols: &[DocumentSymbol],
        depth: usize,
        out: &mut Vec<(usize, String, DocumentSymbolKind)>,
    ) {
        for symbol in symbols {
            out.push((depth, symbol.name.clone(), symbol.kind));
            walk(&symbol.children, depth + 1, out);
        }
    }

    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", contents);
    let options = DocumentSymbolOptions {
        include_assignments_in_blocks,
    };

    let mut out = Vec::new();
    walk(&document_symbols(&db, file, options), 0, &mut out);
    out
}

fn entry(
    depth: usize,
    name: &str,
    kind: DocumentSymbolKind,
) -> (usize, String, DocumentSymbolKind) {
    (depth, name.to_string(), kind)
}

#[test]
fn test_document_symbols_include_assignments_in_blocks() {
    assert_eq!(tree(SOURCE, true), vec![
        entry(0, "f", Function),
        entry(1, "x", Variable),
        entry(2, "m", Method),
        entry(1, "Inner", Section),
        entry(2, "y", Variable),
        entry(0, "z", Variable),
    ]);
}

/// The method inside the hidden `x` moves up to `x`'s parent, keeping its
/// place before the section.
#[test]
fn test_document_symbols_hide_assignments_in_blocks() {
    assert_eq!(tree(SOURCE, false), vec![
        entry(0, "f", Function),
        entry(1, "m", Method),
        entry(1, "Inner", Section),
        entry(0, "z", Variable),
    ]);
}

#[test]
fn test_document_symbols_ranges() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", "g <- function(a, b) 1\n");
    let symbols = document_symbols(&db, file, DocumentSymbolOptions::default());

    assert_eq!(symbols, vec![DocumentSymbol {
        name: String::from("g"),
        kind: Function,
        detail: Some(String::from("function(a, b)")),
        range: range(0, 21),
        name_range: range(0, 1),
        children: vec![],
    }]);
}
