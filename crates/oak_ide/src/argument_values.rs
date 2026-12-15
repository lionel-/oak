//! Completion candidates from a function's registered argument domains
//! ([`oak_semantic::effects::CalleeDomains`]).

use std::sync::Arc;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use aether_syntax::RStringValue;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextSize;
use oak_core::syntax_ext::last_token_before;
use oak_core::syntax_ext::RCallExt;
use oak_db::Db;
use oak_db::File;
use oak_semantic::effects::CalleeDomains;
use oak_semantic::effects::Domain;
use oak_semantic::signature::match_arguments;
use oak_semantic::signature::Formal;
use oak_semantic::signature::MatchedArguments;

use crate::call_site;
use crate::enclosing_call;
use crate::help_topic::syntax_tree_containing;
use crate::ActiveFormal;
use crate::ResolvedCall;

/// Completion candidates and insertion syntax from [`argument_values()`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentValues {
    pub domain: Domain,
    /// How the value at the cursor is written, so a host can quote what it
    /// inserts.
    pub syntax: ValueSyntax,
    /// Sorted by name, without duplicates.
    pub values: Vec<String>,
    /// Whether a pending library resolution in the file's environment can
    /// change the package list ([`oak_db::Environment::libraries_pending()`]).
    pub incomplete: bool,
}

/// How the argument value at the cursor is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueSyntax {
    /// An empty value or a bare name, as in `library(dp|)`, `library(|)` or
    /// `library(package = |)`.
    Name,
    /// The inside of a string, as in `library("dp|")`.
    String,
}

/// List completion candidates for the argument at `offset`, using the
/// [`Domain`] registered for the callee and formal parameter.
///
/// - The head type must identify a single function with a declaration.
///   Aliases can identify it too. Unknown adds no competing function.
/// - [`CallSite::active_formal()`](crate::CallSite::active_formal()) matches
///   the argument against the formals of the declaration's signature, with
///   partial names and `...` as R matches them. An argument R would reject
///   ([`ActiveFormal::Recovered`]) gets no candidates.
/// - A call on the right of `|>` or `%>%` gets no candidates, because the pipe
///   inserts its left side as the first argument.
/// - The cursor must be at an empty value, within a bare name, or inside a
///   string. A bare name such as `library(pack|)` also gets candidates even
///   though it could be completed to an argument name.
/// - Bare names get candidates only for unevaluated domains
///   ([`Domain::Package`]'s `quoted` flag) whose
///   [`disabled_by`](oak_semantic::effects::ArgumentDomain::disabled_by)
///   formal is missing or the literal `FALSE`.
///
/// For [`Domain::Package`], the values are the packages the file's
/// environment can load ([`oak_db::Environment::loadable_packages()`]).
pub fn argument_values(db: &dyn Db, file: File, offset: TextSize) -> Option<ArgumentValues> {
    let call = call_at(db, file, offset)?;
    let site = call_site(&call, offset)?;
    let resolved = site.resolve(db, file);
    resolved.values_for(&call, offset, resolved.domains()?)
}

fn call_at(db: &dyn Db, file: File, offset: TextSize) -> Option<RCall> {
    let root = syntax_tree_containing(db, file, offset)?;
    let last = last_token_before(&root, offset)?;
    enclosing_call(&last, offset)
}

impl ResolvedCall<'_, '_> {
    /// Reuse the recognized site and its resolution. Only a function with
    /// registered domains needs the argument syntax for matching flags.
    pub fn argument_values(&self, offset: TextSize) -> Option<ArgumentValues> {
        let domains = self.domains()?;
        let call = call_at(self.db, self.file, offset)?;
        self.values_for(&call, offset, domains)
    }

    fn domains(&self) -> Option<CalleeDomains> {
        let [function] = self.resolved.as_ref()?.functions.as_slice() else {
            return None;
        };
        CalleeDomains::new(Arc::clone(function.declaration(self.db).as_ref()?))
    }

    fn values_for(
        &self,
        call: &RCall,
        offset: TextSize,
        callee: CalleeDomains,
    ) -> Option<ArgumentValues> {
        let site = self.site;
        let syntax = value_syntax(call, site.active, offset)?;
        if call.is_piped() {
            return None;
        }
        let signature = callee.signature();
        let formals: Vec<&str> = signature.formals().iter().map(Formal::name).collect();
        let ActiveFormal::Matched(index) = site.active_formal(signature)? else {
            return None;
        };
        let formal = formals.get(index)?;
        let argument = callee.get(formal)?;
        let evaluated = argument
            .disabled_by
            .is_some_and(|flag| !flag_is_false(&match_arguments(signature, call), flag));
        if !accepts(argument.domain, syntax, evaluated) {
            return None;
        }

        let (values, incomplete) = expand(self.db, self.file, argument.domain);
        Some(ArgumentValues {
            domain: argument.domain,
            syntax,
            values,
            incomplete,
        })
    }
}

/// Returns `None` for argument names, whitespace past a bare name, or
/// expressions other than a bare name or string.
fn value_syntax(call: &RCall, active: usize, offset: TextSize) -> Option<ValueSyntax> {
    let Some(argument) = call.arguments().ok()?.items().iter().nth(active) else {
        return Some(ValueSyntax::Name);
    };
    let argument = argument.ok()?;

    if let Some(clause) = argument.name_clause() {
        let equal = clause.eq_token().ok()?;
        if equal.text_trimmed_range().end() > offset {
            return None;
        }
    }

    let Some(value) = argument.value() else {
        return Some(ValueSyntax::Name);
    };
    match value {
        AnyRExpression::RIdentifier(identifier)
            if identifier
                .syntax()
                .text_trimmed_range()
                .contains_inclusive(offset) =>
        {
            Some(ValueSyntax::Name)
        },
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string))
            if in_string(&string, offset) =>
        {
            Some(ValueSyntax::String)
        },
        _ => None,
    }
}

fn in_string(string: &RStringValue, offset: TextSize) -> bool {
    let range = string.syntax().text_trimmed_range();
    range.start() < offset && offset < range.end()
}

/// Whether `flag` is missing or the literal `FALSE`, read with the attach
/// handler's argument binding. A duplicate match counts as set.
fn flag_is_false(bound: &MatchedArguments, flag: &str) -> bool {
    if bound.is_rejected() {
        return false;
    }
    match bound.get(flag) {
        Some(value) => matches!(value, AnyRExpression::RFalseExpression(_)),
        None => true,
    }
}

/// Evaluated bare names refer to variables rather than domain values.
fn accepts(domain: Domain, syntax: ValueSyntax, evaluated: bool) -> bool {
    match (domain, syntax) {
        (Domain::Package { .. }, ValueSyntax::String) => true,
        (Domain::Package { quoted }, ValueSyntax::Name) => quoted && !evaluated,
    }
}

fn expand(db: &dyn Db, file: File, domain: Domain) -> (Vec<String>, bool) {
    match domain {
        Domain::Package { .. } => {
            // Completeness follows this environment, not every environment in
            // the workspace, because the values come only from its package list.
            let environment = file.environment(db);
            let values = environment
                .loadable_packages(db)
                .into_iter()
                .map(|package| package.name(db).to_string())
                .collect();
            (values, environment.libraries_pending(db))
        },
    }
}
