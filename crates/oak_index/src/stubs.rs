//! Oak's stubs: R files, one per package, that declare what the package's
//! functions do. Each top-level statement binds a function with its complete
//! signature and a `declare(oak(...))` body:
//!
//! ```r
//! with <- function(data, expr, ...) {
//!   declare(oak({
//!     Returns(Eval(.(substitute(expr)), envir = .(data), enclos = .(parent.frame())))
//!   }))
//! }
//! ```
//!
//! The text is embedded in the binary, and [`text()`] is the only access to
//! it. [`parse_stub()`] reads a stub's parse tree into declarations by
//! function name, with no database, so a host can memoize it per file and
//! tests can call it directly.
//!
//! The scan reads declarations only through its resolver's
//! [`DeclarationTable`](crate::effects::DeclarationTable). A host builds that table from stub files it parses
//! itself. `bundled_declarations()`, available with the `testing` feature,
//! parses the embedded text directly for tests that index files without a
//! host.

use std::collections::BTreeMap;
use std::sync::Arc;
#[cfg(feature = "testing")]
use std::sync::LazyLock;

#[cfg(feature = "testing")]
use aether_parser::parse;
#[cfg(feature = "testing")]
use aether_parser::RParserOptions;
use aether_syntax::AnyRExpression;
use aether_syntax::AnyRStatement;
use aether_syntax::RBinaryExpression;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RRoot;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::TextRange;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RIdentifierExt;

use crate::declaration::parse_declaration;
use crate::declaration::Declaration;
#[cfg(feature = "testing")]
use crate::effects::DeclarationTable;

#[cfg(test)]
mod tests;

/// Each package with a stub and its stub's text, by package name.
const STUBS: &[(&str, &str)] = &[
    ("base", include_str!("effects/contrib/base.ty.R")),
    ("magrittr", include_str!("effects/contrib/magrittr.ty.R")),
    ("rlang", include_str!("effects/contrib/rlang.ty.R")),
    ("S7", include_str!("effects/contrib/S7.ty.R")),
    ("shiny", include_str!("effects/contrib/shiny.ty.R")),
    ("targets", include_str!("effects/contrib/targets.ty.R")),
    ("testthat", include_str!("effects/contrib/testthat.ty.R")),
    ("utils", include_str!("effects/contrib/utils.ty.R")),
    ("withr", include_str!("effects/contrib/withr.ty.R")),
];

/// The packages that have a stub.
pub fn packages() -> impl Iterator<Item = &'static str> {
    STUBS.iter().map(|(package, _)| *package)
}

/// The text of `package`'s stub, if Oak has one. The package doesn't need to
/// be installed.
pub fn text(package: &str) -> Option<&'static str> {
    STUBS
        .iter()
        .find(|(name, _)| *name == package)
        .map(|(_, text)| *text)
}

/// The declarations of every bundled stub, parsed from the embedded text
/// once per process. Production hosts build their table from their own
/// parses of the stub files instead.
#[cfg(feature = "testing")]
pub fn bundled_declarations() -> &'static DeclarationTable {
    static BUNDLED: LazyLock<DeclarationTable> = LazyLock::new(|| {
        let stubs: Vec<(&str, ParsedStub)> = packages()
            .filter_map(|package| {
                let text = text(package)?;
                let parsed = parse(text, RParserOptions::default());
                Some((package, parse_stub(&parsed.tree())))
            })
            .collect();
        DeclarationTable::new(stubs.iter().map(|(package, stub)| (*package, stub)))
    });
    &BUNDLED
}

/// The declarations of a stub, by function name, and the problems found
/// while reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStub {
    declarations: BTreeMap<String, StubBinding>,
    diagnostics: Vec<StubDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StubBinding {
    // The top-level statement that supplied the declaration. Its position
    // in the list distinguishes duplicates without tracking byte offsets.
    statement: usize,
    declaration: Arc<Declaration>,
}

/// A problem in a stub, at a range of the stub file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubDiagnostic {
    pub range: TextRange,
    pub message: String,
}

impl ParsedStub {
    /// The declaration of the function `name`.
    pub fn declaration(&self, name: &str) -> Option<&Arc<Declaration>> {
        Some(&self.declarations.get(name)?.declaration)
    }

    /// The declaration of a literal from this stub's syntax tree. Only the
    /// literal retained by [`parse_stub()`] owns the declaration, not a
    /// duplicate binding or a function nested in its defaults or body.
    pub fn declaration_for(&self, function: &RFunctionDefinition) -> Option<&Arc<Declaration>> {
        let statement = function
            .syntax()
            .ancestors()
            .filter_map(AnyRStatement::cast)
            .last()?;
        let (name, literal) = function_binding(&statement.expression()?)?;
        let binding = self.declarations.get(&name)?;
        if literal != *function || binding.statement != statement.syntax().index() {
            return None;
        }
        Some(&binding.declaration)
    }

    /// Every declaration, ordered by function name.
    pub fn declarations(&self) -> impl Iterator<Item = (&str, &Arc<Declaration>)> {
        self.declarations
            .iter()
            .map(|(name, binding)| (name.as_str(), &binding.declaration))
    }

    pub fn diagnostics(&self) -> &[StubDiagnostic] {
        &self.diagnostics
    }
}

/// Read every `name <- function(...) { declare(oak(...)) }` statement of a
/// stub. A statement of another shape, a function without a declaration and
/// a second binding of a name are diagnostics and are left out. A
/// declaration's own diagnostics are reported and its accepted entries kept,
/// as [`parse_declaration()`] does.
pub fn parse_stub(root: &RRoot) -> ParsedStub {
    let mut declarations = BTreeMap::new();
    let mut diagnostics = Vec::new();

    for statement in root.statements().iter() {
        let range = statement.syntax().text_trimmed_range();
        let Some((name, function)) = statement
            .expression()
            .and_then(|expr| function_binding(&expr))
        else {
            diagnostics.push(StubDiagnostic {
                range,
                message: String::from(
                    "A stub statement binds a name to a function literal, as in `f <- function(x) { declare(oak(...)) }`.",
                ),
            });
            continue;
        };
        if declarations.contains_key(&name) {
            diagnostics.push(StubDiagnostic {
                range,
                message: format!("`{name}` is bound more than once."),
            });
            continue;
        }
        let Some(parsed) = parse_declaration(&function) else {
            diagnostics.push(StubDiagnostic {
                range,
                message: format!(
                    "`{name}` has no `declare(oak(...))` as the first statement of its body."
                ),
            });
            continue;
        };
        diagnostics.extend(
            parsed
                .diagnostics
                .into_iter()
                .map(|diagnostic| StubDiagnostic {
                    range: diagnostic.range,
                    message: format!("In `{name}`: {}", diagnostic.message),
                }),
        );
        declarations.insert(name, StubBinding {
            statement: statement.syntax().index(),
            declaration: Arc::new(parsed.declaration),
        });
    }

    ParsedStub {
        declarations,
        diagnostics,
    }
}

/// The name and function literal of `name <- function(...) ...`.
fn function_binding(expr: &AnyRExpression) -> Option<(String, RFunctionDefinition)> {
    let AnyRExpression::RBinaryExpression(binary) = expr else {
        return None;
    };
    if !is_left_assignment(binary) {
        return None;
    }
    let AnyRExpression::RIdentifier(identifier) = binary.left().ok()? else {
        return None;
    };
    let AnyRExpression::RFunctionDefinition(function) = binary.right().ok()? else {
        return None;
    };
    Some((identifier.name_text(), function))
}

fn is_left_assignment(binary: &RBinaryExpression) -> bool {
    binary
        .operator()
        .is_ok_and(|operator| operator.kind() == RSyntaxKind::ASSIGN)
}
