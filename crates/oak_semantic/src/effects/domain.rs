use std::sync::Arc;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RArgumentList;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use oak_core::string::decode_string;
use oak_core::syntax_ext::RCallExt;
use oak_core::syntax_ext::RIdentifierExt;

use crate::declaration::Declaration;
use crate::signature::argument_name;
use crate::signature::MatchKind;
use crate::signature::MatchedArguments;
use crate::signature::Signature;

/// The argument domains of a callee, declared by its `PackageName` entries:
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

    /// Literal package names in this call, whose arguments `bound` matches.
    /// Do not evaluate expressions or look up variable bindings.
    pub fn package_hints(&self, call: &RCall, bound: &MatchedArguments) -> Vec<String> {
        if call.is_piped() {
            return Vec::new();
        }
        let Ok(args) = call.arguments() else {
            return Vec::new();
        };
        let args = args.items();
        let Some(exact_strings_only) = exact_strings_only(bound.signature(), &args) else {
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
fn exact_strings_only(signature: &Signature, args: &RArgumentList) -> Option<bool> {
    let formals = signature.formals();
    let dots = signature.dots();
    let mut exact_only = false;
    for item in args.iter() {
        let argument = item.ok()?;
        if matches!(argument.value(), Some(AnyRExpression::RDots(_))) {
            exact_only = true;
        }
        if argument.name_clause().is_some() {
            let name = argument_name(&argument)?;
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
