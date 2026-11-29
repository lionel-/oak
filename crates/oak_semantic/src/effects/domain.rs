use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RArgumentList;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use oak_core::string::decode_string;
use oak_core::syntax_ext::RCallExt;
use oak_core::syntax_ext::RIdentifierExt;

use crate::effects::argument_name;
use crate::effects::BoundArguments;
use crate::effects::Formals;

/// Value categories accepted by selected function arguments, used for
/// completion candidates and package fetch hints. Domains describe accepted
/// inputs, not effects or computed results, and don't drive semantic analysis.
/// The `formals` of `library()` and `require()` are shared with the attach
/// handler, which binds arguments with them.
#[derive(Debug, Clone, Copy)]
pub struct ArgumentDomains {
    /// All formal parameter names in declaration order. Argument matching needs
    /// the full list to skip parameters supplied by name when binding positional
    /// arguments.
    pub formals: Formals,
    pub arguments: &'static [ArgumentDomain],
}

#[derive(Debug)]
pub struct ArgumentDomain {
    pub name: &'static str,
    pub domain: Domain,
    /// A formal that makes a bare name evaluated, such as `character.only` in
    /// `library()`. Unless the flag is missing or the literal `FALSE`, a bare
    /// name is a variable rather than a domain value. A string still names a
    /// value, as the attach handler reads `library("dplyr", character.only =
    /// TRUE)`.
    pub disabled_by: Option<&'static str>,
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

impl ArgumentDomains {
    /// The domain declared for `formal`.
    pub fn get(&self, formal: &str) -> Option<&ArgumentDomain> {
        self.arguments
            .iter()
            .find(|argument| argument.name == formal)
    }

    /// Literal package names in this call. Do not evaluate expressions or
    /// look up variable bindings.
    pub fn package_hints(&self, call: &RCall) -> Vec<String> {
        if call.is_piped() {
            return Vec::new();
        }
        let Ok(args) = call.arguments() else {
            return Vec::new();
        };
        let args = args.items();
        let Some(exact_strings_only) = self.exact_strings_only(&args) else {
            return Vec::new();
        };
        let Some(bound) = BoundArguments::new(call, self.formals) else {
            return Vec::new();
        };

        self.arguments
            .iter()
            .filter_map(|argument| {
                let Domain::Package { .. } = argument.domain;
                match bound.get(argument.name)? {
                    AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => {
                        // Partial matching and forwarding cannot replace an
                        // exact named binding in a successful call.
                        if exact_strings_only &&
                            !args.iter().flatten().any(|item| {
                                argument_name(&item).as_deref() == Some(argument.name) &&
                                    item.value()
                                        .is_some_and(|value| value.syntax() == string.syntax())
                            })
                        {
                            return None;
                        }
                        decode_string(&string.syntax().text_trimmed().to_string())
                    },
                    AnyRExpression::RIdentifier(identifier)
                        if !exact_strings_only && argument.accepts_name(&bound) =>
                    {
                        Some(identifier.name_text())
                    },
                    _ => None,
                }
            })
            .collect()
    }

    /// Whether to skip positional and bare-name hints because the exact binder
    /// cannot account for all arguments. `None` means the syntax is malformed.
    fn exact_strings_only(&self, args: &RArgumentList) -> Option<bool> {
        let dots = self.formals.iter().position(|formal| *formal == "...");
        let mut exact_only = false;
        for item in args.iter() {
            let argument = item.ok()?;
            if matches!(argument.value(), Some(AnyRExpression::RDots(_))) {
                exact_only = true;
            }
            if argument.name_clause().is_some() {
                let name = argument_name(&argument)?;
                // The binder does not decode escaped argument names.
                if name == "..." ||
                    name.contains('\\') ||
                    (!self.formals.contains(&name.as_str()) &&
                        dots.is_none_or(|dots| {
                            self.formals[..dots]
                                .iter()
                                .any(|formal| formal.starts_with(&name))
                        }))
                {
                    exact_only = true;
                }
            }
        }
        Some(exact_only)
    }
}

impl ArgumentDomain {
    /// Whether a bare name is a literal value rather than a variable.
    fn accepts_name(&self, bound: &BoundArguments) -> bool {
        let Domain::Package { quoted } = self.domain;
        quoted &&
            self.disabled_by
                .and_then(|flag| bound.get(flag))
                .is_none_or(|value| matches!(value, AnyRExpression::RFalseExpression(_)))
    }
}
