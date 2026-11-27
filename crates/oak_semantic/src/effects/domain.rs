use crate::effects::Formals;

/// Value categories accepted by selected function arguments, used by
/// completions to offer candidates at a call site. Domains describe accepted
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
}
