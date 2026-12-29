use std::sync::Arc;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use biome_rowan::AstNode;
use oak_core::string::decode_string;
use oak_core::syntax_ext::RIdentifierExt;

use crate::declaration::Declaration;
use crate::signature::argument_name;
use crate::signature::MatchKind;
use crate::signature::MatchedArguments;
use crate::signature::Signature;

/// The argument domains of a callee, declared by its `PackageName` tags:
/// value categories accepted by selected arguments, used for completion
/// candidates and package fetch hints. Domains describe accepted inputs, not
/// effects or computed results, and don't drive semantic analysis. Arguments
/// are matched to the formals through the declaration's signature, which
/// `library()` and `require()` share with their `Attach`.
#[derive(Debug, Clone)]
pub struct CalleeDomains {
    declaration: Arc<Declaration>,
}

/// The domain of one formal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgumentDomain<'a> {
    pub name: &'a str,
    pub domain: Domain,
    /// A formal that makes a bare name evaluated, such as `character.only` in
    /// `library()`. Unless the flag is missing or the literal `FALSE`, a bare
    /// name is a variable rather than a domain value. A string still names a
    /// value, as the attach reads `library("dplyr", character.only = TRUE)`.
    pub disabled_by: Option<&'a str>,
}

/// The kinds of value an argument can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    /// The name of a package the session can load. `quoted` arguments are
    /// read unevaluated, so a bare name (`library(dplyr)`) names the package
    /// as a string does. Otherwise only a string names one
    /// (`requireNamespace("dplyr")`).
    Package { quoted: bool },
}

impl CalleeDomains {
    /// The domains `declaration` declares, or `None` when it declares none.
    pub fn new(declaration: Arc<Declaration>) -> Option<Self> {
        declaration
            .has_domains()
            .then_some(CalleeDomains { declaration })
    }

    /// The signature the call's arguments are matched through. It lists
    /// every formal in declaration order, since matching needs the full list
    /// to skip formals supplied by name when binding positional arguments.
    pub fn signature(&self) -> &Signature {
        self.declaration.signature()
    }

    /// The domain declared for `formal`.
    pub fn get(&self, formal: &str) -> Option<ArgumentDomain<'_>> {
        self.declaration
            .package_domains()
            .find(|argument| argument.name == formal)
    }

    /// Literal package names in the matched call, without evaluating
    /// expressions or looking up variable bindings. A native pipe can supply
    /// the name, as in `"dplyr" |> loadNamespace()`.
    ///
    /// If `bound` omits the pipe input, return no hints, even for an
    /// explicitly named package argument.
    pub fn package_hints(&self, bound: &MatchedArguments) -> Vec<String> {
        if bound.has_unplaced_input() {
            return Vec::new();
        }
        let Some(exact_strings_only) = exact_strings_only(bound) else {
            return Vec::new();
        };
        if bound.is_rejected() {
            return Vec::new();
        }

        self.declaration
            .package_domains()
            .filter_map(|argument| {
                let Domain::Package { .. } = argument.domain;
                let (value, kind) = bound.get_with_kind(argument.name)?;
                match value {
                    AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => {
                        // Partial matching and forwarding cannot replace an
                        // exact named binding in a successful call.
                        if exact_strings_only && kind != MatchKind::Exact {
                            return None;
                        }
                        decode_string(&string.syntax().text_trimmed().to_string())
                    },
                    AnyRExpression::RIdentifier(identifier)
                        if !exact_strings_only && argument.accepts_name(bound) =>
                    {
                        Some(identifier.name_text())
                    },
                    _ => None,
                }
            })
            .collect()
    }
}

/// Whether to skip positional and bare-name hints because the exact binder
/// cannot account for all arguments. `None` means the syntax is malformed.
fn exact_strings_only(bound: &MatchedArguments) -> Option<bool> {
    let signature = bound.signature();
    let formals = signature.formals();
    let dots = signature.dots();
    let mut exact_only = bound.forwards_dots();
    for entry in bound.entries() {
        if entry.is_malformed() {
            return None;
        }
        // The input of `x |> f()` has no tag.
        let Some(argument) = entry.written() else {
            continue;
        };
        if argument.name_clause().is_some() {
            let name = argument_name(argument)?;
            // `argument_name()` leaves escapes undecoded, so a name with
            // escapes can't be compared with the formals here.
            if name == "..." ||
                name.contains('\\') ||
                (signature.position(&name).is_none() &&
                    dots.is_none_or(|dots| {
                        formals[..dots]
                            .iter()
                            .any(|formal| formal.name().starts_with(&name))
                    }))
            {
                exact_only = true;
            }
        }
    }
    Some(exact_only)
}

impl ArgumentDomain<'_> {
    /// Whether a bare name is a literal value rather than a variable.
    fn accepts_name(&self, bound: &MatchedArguments) -> bool {
        let Domain::Package { quoted } = self.domain;
        quoted &&
            self.disabled_by
                .and_then(|flag| bound.get(flag))
                .is_none_or(|value| matches!(value, AnyRExpression::RFalseExpression(_)))
    }
}

#[cfg(test)]
mod tests {
    use aether_parser::RParserOptions;
    use aether_syntax::RBinaryExpression;
    use aether_syntax::RCall;
    use biome_rowan::AstNode;

    use crate::signature::match_arguments;
    use crate::stubs::bundled_declarations;

    /// Both a malformed argument and a prepended pipe input lack a written
    /// argument, but only the malformed one rules out package hints. The
    /// parser creates a node even for an empty argument, so the test removes
    /// one from the tree.
    #[test]
    fn test_missing_argument_gives_no_hints() {
        let table = bundled_declarations();
        let domains = table.lookup_domains("base", "loadNamespace").unwrap();
        for code in [
            r#"loadNamespace(package = "a", NULL)"#,
            r#"NULL |> loadNamespace(package = "a", NULL)"#,
            r#""a" |> loadNamespace(package = _, NULL)"#,
        ] {
            let root = aether_parser::parse(code, RParserOptions::default()).syntax();
            let call = root.descendants().find_map(RCall::cast).unwrap();
            let matched = match_arguments(domains.signature(), &call);
            assert_eq!(
                (code, domains.package_hints(&matched)),
                (code, vec![String::from("a")])
            );

            let call = without_second_argument(call);
            let matched = match_arguments(domains.signature(), &call);
            assert!(!matched.is_rejected());
            assert_eq!((code, domains.package_hints(&matched)), (code, vec![]));
        }
    }

    fn without_second_argument(call: RCall) -> RCall {
        let arguments = call.arguments().unwrap().into_syntax();
        // Commas and arguments alternate.
        let list = arguments.first_child().unwrap().splice_slots(2..=2, [None]);
        let arguments = arguments.splice_slots(1..=1, [Some(list.into())]);
        let pipe = call.syntax().parent().and_then(RBinaryExpression::cast);
        let call = call
            .into_syntax()
            .splice_slots(1..=1, [Some(arguments.into())]);
        let node = match pipe {
            Some(pipe) => pipe.into_syntax().splice_slots(2..=2, [Some(call.into())]),
            None => call,
        };
        node.descendants().find_map(RCall::cast).unwrap()
    }
}
