use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_semantic::effects::CalleeDomains;
use oak_semantic::signature::match_arguments;
use rustc_hash::FxHashSet;

use crate::file_resolve::defining_route;
use crate::stub_declaration_table;
use crate::Db;
use crate::File;
use crate::Name;
use crate::NamespaceVisibility;

#[salsa::tracked]
impl File {
    /// Package names supplied as literal values to resolved argument domains.
    /// These are fetch hints, not attachments or namespace references.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn package_argument_hints(self, db: &dyn Db) -> Vec<String> {
        // Unlike bare callees, qualified callees can resolve from stub
        // declarations alone. Require an indexed namespace access so that a
        // qualified call in an inert expression such as `quote()` is skipped.
        let namespaces: FxHashSet<_> = self
            .semantic_index(db)
            .namespace_accesses()
            .iter()
            .map(|access| access.offset())
            .collect();
        let mut names = Vec::new();
        for call in self.syntax_tree(db).descendants().filter_map(RCall::cast) {
            if let Ok(AnyRExpression::RNamespaceExpression(namespace)) = call.function() {
                let offset = namespace.syntax().text_trimmed_range().start();
                if !namespaces.contains(&offset) {
                    continue;
                }
            }
            let Some(callee) = self.callee_domains(db, &call) else {
                continue;
            };
            let matched = match_arguments(callee.signature(), &call);
            names.extend(callee.package_hints(&call, &matched));
        }
        names.sort_unstable();
        names.dedup();
        names
    }
}

impl File {
    /// Resolve the registered domains of a call in this file's current syntax
    /// tree. Fetch demand uses this lookup, which may read semantic indexes
    /// and package definitions. Neither those queries nor this lookup may
    /// check pending sources: that would call back into fetch demand.
    pub fn callee_domains(self, db: &dyn Db, call: &RCall) -> Option<CalleeDomains> {
        let declarations = stub_declaration_table(db);
        match call.function().ok()? {
            AnyRExpression::RIdentifier(identifier) => {
                let name = identifier.name_text();
                if !declarations.has_domains(&name) {
                    return None;
                }
                let start = identifier.syntax().text_trimmed_range().start();
                let report = self.suppliers_at(db, start)?;
                declarations.lookup_domains(report.supplying_package(db)?, &name)
            },
            AnyRExpression::RNamespaceExpression(namespace) => {
                let name = namespace.right().ok()?.identifier_text()?;
                if !declarations.has_domains(&name) {
                    return None;
                }
                let qualifier = namespace.left().ok()?.identifier_text()?;
                // A qualified stub declaration applies even if the package is
                // absent. Otherwise, look for a declaration on its re-export chain.
                if let Some(domains) = declarations.lookup_domains(&qualifier, &name) {
                    return Some(domains);
                }
                let visibility = match namespace.operator().ok()?.text_trimmed() {
                    ":::" => NamespaceVisibility::Internal,
                    _ => NamespaceVisibility::Exported,
                };
                let package = self.package_by_name(db, &qualifier)?;
                let route = package.reexport_chain(db, &name, visibility);
                if route.len() == 1 {
                    return None;
                }
                // Metadata gives the fallback route when no sources are
                // available. A known definition stops lookup at its package.
                let definitions = package.resolve(db, Name::new(db, name.as_str()), visibility);
                defining_route(db, route, &definitions)
                    .into_iter()
                    .skip(1)
                    .find_map(|package| declarations.lookup_domains(package.name(db), &name))
            },
            _ => None,
        }
    }
}
