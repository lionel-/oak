//! The names a lazy body can ask the scan about (see
//! [`InheritedBindings`](super::scan::InheritedBindings)).

use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use oak_core::string::decode_string;
use rustc_hash::FxHashSet;

/// The names for which a lazy body inherits precise boundness: identifiers,
/// decoded string heads and binding operators (`%op%` and `:=`). Include
/// descendants because each nested body takes its seed from its parent.
///
/// Ordinary string arguments are not collected. A writer probe such as
/// `do.call("assign", args)` can still consult such a name. Outside the
/// seed the name is possibly bound, and even a known local binding cannot
/// rule out an imported writer. Neither case authorizes an exact value.
pub(super) struct BodyNames {
    names: FxHashSet<String>,
}

impl BodyNames {
    pub(super) fn collect(body: &RSyntaxNode) -> BodyNames {
        let mut names = FxHashSet::default();

        // Borrowed tokens allocate no cursor per token, unlike a preorder
        // walk, which matters because this visits every token of the body.
        let mut tokens = body.borrowed_tokens().peekable();
        while let Some(token) = tokens.next() {
            let kind = token.kind();
            match kind {
                RSyntaxKind::IDENT | RSyntaxKind::SPECIAL | RSyntaxKind::WALRUS => {},
                RSyntaxKind::R_SINGLE_QUOTED_STRING_LITERAL |
                RSyntaxKind::R_DOUBLE_QUOTED_STRING_LITERAL |
                RSyntaxKind::R_RAW_STRING_LITERAL
                    if tokens
                        .peek()
                        .is_some_and(|next| next.kind() == RSyntaxKind::L_PAREN) =>
                {
                    let trimmed = token.text_trimmed_range() - token.text_range().start();
                    if let Some(name) = decode_string(&token.text()[trimmed]) {
                        names.insert(name);
                    }
                    continue;
                },
                _ => continue,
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
    pub(in crate::semantic_index::builder) fn first_function(source: &str) -> RSyntaxNode {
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
    fn test_body_names_decode_string_heads_only() {
        let function = first_function(r#"function(x = '\x71uote'(1)) function() "f"('data')"#);
        let names = BodyNames::collect(&function);
        let mut names: Vec<_> = names.iter().collect();
        names.sort();
        assert_eq!(names, ["f", "quote", "x"]);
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
