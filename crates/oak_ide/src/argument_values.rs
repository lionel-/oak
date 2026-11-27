//! Completion candidates from a function's registered argument domains
//! ([`oak_semantic::effects::ArgumentDomains`]).

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RStringValue;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextSize;
use oak_core::syntax_ext::last_token_before;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_db::Db;
use oak_db::File;
use oak_db::NamespaceVisibility;
use oak_semantic::effects;
use oak_semantic::effects::ArgumentDomains;
use oak_semantic::effects::BoundArguments;
use oak_semantic::effects::Domain;
use oak_semantic::effects::Formals;

use crate::call_site;
use crate::enclosing_call;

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
/// - A bare callee uses the registry entry of the package that effect
///   resolution would pick ([`oak_db::SupplierReport::supplying_package()`]).
///   A local binding that shadows `library()` gets no candidates, while a
///   package that may export `library()` through `exportPattern()` does not
///   hide `base`'s entry. Re-exports use the supplying function's registry
///   entry.
/// - A qualified callee such as `base::library()` uses the named package's
///   registry entry, as effect resolution does. Without one, a package in the
///   environment that re-exports the function uses the entry of a package on
///   its re-export chain ([`oak_db::Package::reexport_chain()`]).
/// - [`CallSite::active_formal()`](crate::CallSite::active_formal()) matches
///   the argument against the registry's full formal parameter list. A call
///   with an argument named other than exactly one of those formals gets no
///   candidates. R matches such a name by partial name or to `...` before
///   binding positional arguments, which `active_formal()` does not model, so
///   the cursor's argument could bind another formal.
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
    let root = file.syntax_tree(db);
    if offset > root.text_range_with_trivia().end() {
        return None;
    }
    let last = last_token_before(&root, offset)?;
    let call = enclosing_call(&last, offset)?;
    let site = call_site(&call, offset)?;
    let syntax = value_syntax(&call, site.active, offset)?;
    if is_piped(&call) {
        return None;
    }

    let domains = callee_domains(db, file, &call)?;
    let names_are_exact = site
        .arguments
        .iter()
        .filter_map(|argument| argument.name.as_deref())
        .all(|name| domains.formals.contains(&name));
    if !names_are_exact {
        return None;
    }
    let formal = domains.formals.get(site.active_formal(domains.formals)?)?;
    let argument = domains.get(formal)?;
    let evaluated = argument
        .disabled_by
        .is_some_and(|flag| !flag_is_false(&call, domains.formals, flag));
    if !accepts(argument.domain, syntax, evaluated) {
        return None;
    }

    let (values, incomplete) = expand(db, file, argument.domain);
    Some(ArgumentValues {
        domain: argument.domain,
        syntax,
        values,
        incomplete,
    })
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

/// Whether `call` is the right side of a native or magrittr pipe. Declines
/// magrittr's `.` placeholder too, although it suppresses the inserted first
/// argument.
fn is_piped(call: &RCall) -> bool {
    let Some(binary) = call.syntax().parent().and_then(RBinaryExpression::cast) else {
        return false;
    };
    let is_right = binary
        .right()
        .is_ok_and(|right| right.syntax() == call.syntax());
    let is_pipe = binary
        .operator()
        .is_ok_and(|operator| matches!(operator.text_trimmed(), "|>" | "%>%"));
    is_right && is_pipe
}

fn callee_domains(db: &dyn Db, file: File, call: &RCall) -> Option<&'static ArgumentDomains> {
    match call.function().ok()? {
        AnyRExpression::RIdentifier(identifier) => {
            let name = identifier.name_text();
            let start = identifier.syntax().text_trimmed_range().start();
            let report = file.suppliers_at(db, start)?;
            effects::lookup_domains(report.supplying_package(db)?, &name)
        },
        AnyRExpression::RNamespaceExpression(namespace) => {
            let name = namespace.right().ok()?.identifier_text()?;
            let qualifier = namespace.left().ok()?.identifier_text()?;
            // Effect resolution looks up a qualified callee by its qualifier
            // alone, which also covers a qualifier absent from the environment.
            if let Some(domains) = effects::lookup_domains(&qualifier, &name) {
                return Some(domains);
            }
            // Registry entries are keyed by the supplying package, so a
            // re-export uses the entry of a package it imports the name from.
            let visibility = match namespace.operator().ok()?.text_trimmed() {
                ":::" => NamespaceVisibility::Internal,
                _ => NamespaceVisibility::Exported,
            };
            let package = file.package_by_name(db, &qualifier)?;
            package
                .reexport_chain(db, &name, visibility)
                .into_iter()
                .skip(1)
                .find_map(|package| effects::lookup_domains(package.name(db), &name))
        },
        _ => None,
    }
}

/// Whether `flag` is missing or the literal `FALSE`, read with the attach
/// handler's argument binding. A duplicate match counts as set.
fn flag_is_false(call: &RCall, formals: Formals, flag: &str) -> bool {
    let Some(bound) = BoundArguments::new(call, formals) else {
        return false;
    };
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
