//! The names a lazy body can ask the scan about (see
//! [`InheritedBindings`](super::scan::InheritedBindings)).

use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use rustc_hash::FxHashSet;

/// The names a lazy body's scan can look up in the boundness it inherits:
/// each identifier in the body, including the bodies nested in it, and each
/// `%op%` or `:=` operator, which callee resolution looks up by its text.
///
/// Every inherited-boundness query of the scan takes its name from the
/// syntax it scans: a bare callee, a binding operator, or an identifier
/// read by static evaluation. A nested body is scanned with a seed captured
/// from the enclosing body's state, so the enclosing body must carry the
/// nested body's names too.
pub(super) struct BodyNames {
    names: FxHashSet<String>,
}

impl BodyNames {
    pub(super) fn collect(body: &RSyntaxNode) -> BodyNames {
        let mut names = FxHashSet::default();

        // Borrowed tokens allocate no cursor per token, unlike a preorder
        // walk, which matters because this visits every token of the body.
        for token in body.borrowed_tokens() {
            let kind = token.kind();
            if !matches!(
                kind,
                RSyntaxKind::IDENT | RSyntaxKind::SPECIAL | RSyntaxKind::WALRUS
            ) {
                continue;
            }

            let range = token.text_range();
            let trimmed = token.text_trimmed_range() - range.start();
            let text = &token.text()[trimmed];

            // An identifier contributes its text without backticks, as
            // `RIdentifierExt::name_text()` reports it.
            let name = match kind {
                RSyntaxKind::IDENT => text
                    .strip_prefix('`')
                    .and_then(|text| text.strip_suffix('`'))
                    .unwrap_or(text),
                _ => text,
            };
            if !names.contains(name) {
                names.insert(name.to_string());
            }
        }

        BodyNames { names }
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &str> {
        self.names.iter().map(String::as_str)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RSyntaxKind;
    use aether_syntax::RSyntaxNode;
    use biome_rowan::AstNode;

    use super::BodyNames;

    /// The first function definition in `source`.
    pub(in crate::builder) fn first_function(source: &str) -> RSyntaxNode {
        let root = parse(source, RParserOptions::default()).tree();
        let function = root
            .syntax()
            .descendants()
            .find(|node| node.kind() == RSyntaxKind::R_FUNCTION_DEFINITION);
        match function {
            Some(function) => function,
            None => panic!("no function definition in {source:?}"),
        }
    }

    #[test]
    fn test_body_names_include_nested_bodies_and_operators() {
        let function = first_function(
            "function(a = b) {\n  x %<>% f(\"s\")\n  function() `z` := w\n  x + 1 # c\n}\n",
        );
        let names = BodyNames::collect(&function);
        let mut names: Vec<&str> = names.iter().collect();
        names.sort();
        assert_eq!(names, ["%<>%", ":=", "a", "b", "f", "w", "x", "z"]);
    }
}
