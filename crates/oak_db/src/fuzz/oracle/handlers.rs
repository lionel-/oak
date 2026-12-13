//! The cycle handlers the fuzz campaign must fire.
//!
//! The set of handlers comes from the cycle recovery section of
//! `oak_tidy::salsa_inventory()`, which lists every `cycle_result` query in
//! this crate's source, so a handler added without a [`Recovery`] variant is
//! still required. Each handler is either fired by the campaign or listed in
//! [`unreachable()`] with the reason the fuzz world cannot fire it.

use std::collections::BTreeSet;
use std::path::Path;

use crate::file_imports::CollationView;
use crate::fuzz::oracle::campaign::Firings;
use crate::recovery::ingredient;
use crate::recovery::render;
use crate::recovery::Recovery;
use crate::test_path::file_path;
use crate::File;
use crate::FileRevision;
use crate::Name;
use crate::NamespaceVisibility;
use crate::OakDatabase;
use crate::Package;
use crate::PackageFiles;
use crate::PackageProjection;

/// Every cycle handler, named as the inventory names its query.
pub(crate) struct Handlers {
    /// The queries of the inventory's cycle recovery section, such as
    /// `File::semantic_index` and `base_binds`.
    inventory: BTreeSet<String>,
    handlers: Vec<Handler>,
}

struct Handler {
    /// `recovery::ingredient()` without the `_` Salsa appends to a tracked
    /// method's name, which matches the inventory's name.
    query: String,
    /// The handler's name in [`Firings`], such as `semantic_index`.
    firing: String,
    unreachable: Option<&'static str>,
}

/// What separates a campaign's firings from the required set: fired plus
/// unreachable equals the inventory, and the two are disjoint, exactly when
/// every list is empty.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Gaps {
    /// Reachable handlers that never fired.
    pub(crate) unfired: Vec<String>,
    /// Handlers listed in [`unreachable()`] that fired, whose entry must go.
    pub(crate) fired_unreachable: Vec<String>,
    /// Firings no [`Recovery`] variant renders.
    pub(crate) unknown: Vec<String>,
}

impl Handlers {
    pub(crate) fn load() -> Handlers {
        let source_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let inventory = cycle_recovery_queries(&oak_tidy::salsa_inventory(&source_dir));

        let db = OakDatabase::new();
        let file = File::new(
            &db,
            file_path("handlers/a.R"),
            FileRevision::zero(),
            None,
            None,
        );
        let package = Package::new(
            &db,
            file_path("handlers/pkg/DESCRIPTION"),
            "pkg".to_string(),
            FileRevision::zero(),
            FileRevision::zero(),
            None,
            None,
            PackageFiles::default(),
            Vec::new(),
        );
        let name = Name::new(&db, "x");
        let view = CollationView::Eager;
        let package_resolve = |projection| {
            Recovery::PackageResolve(package, name, NamespaceVisibility::Exported, projection)
        };
        let recoveries = [
            Recovery::SemanticIndex(file),
            Recovery::Exports(file),
            Recovery::ExportWrites(file),
            Recovery::ExportValues(file),
            Recovery::AttachedPackages(file),
            Recovery::AttachedPackagesAnywhere(file),
            Recovery::InheritedLayers(file, view),
            Recovery::CrossFileLayers(file, view),
            package_resolve(PackageProjection::All),
            package_resolve(PackageProjection::Analysis),
            package_resolve(PackageProjection::Sources),
            Recovery::BaseBinds(package, name),
        ];

        let handlers = recoveries
            .into_iter()
            .map(|recovery| {
                let ingredient = ingredient(&recovery);
                let query = ingredient.strip_suffix('_').unwrap_or(ingredient);
                let unreachable = unreachable(&recovery);
                let rendered = render(&db, recovery);
                let firing = match rendered.split_once('(') {
                    Some((firing, _)) => firing.to_string(),
                    None => panic!("a rendered firing lacks its key: {rendered}"),
                };
                Handler {
                    query: query.to_string(),
                    firing,
                    unreachable,
                }
            })
            .collect();

        Handlers {
            inventory,
            handlers,
        }
    }

    pub(crate) fn gaps(&self, firings: &Firings) -> Gaps {
        let mut gaps = Gaps::default();
        for firing in firings.handlers() {
            match self
                .handlers
                .iter()
                .find(|handler| handler.firing == firing)
            {
                Some(handler) if handler.unreachable.is_some() => {
                    gaps.fired_unreachable.push(handler.query.clone())
                },
                Some(_) => {},
                None => gaps.unknown.push(firing.to_string()),
            }
        }
        for query in &self.inventory {
            // Each projection of package resolution must fire independently.
            let mut handlers = self
                .handlers
                .iter()
                .filter(|handler| &handler.query == query)
                .peekable();
            if handlers.peek().is_none() {
                gaps.unfired.push(query.clone());
            }
            for handler in handlers {
                if handler.unreachable.is_none() && firings.count(&handler.firing) == 0 {
                    gaps.unfired.push(handler.firing.clone());
                }
            }
        }
        gaps
    }
}

/// The queries of the `== cycle recovery ==` section, whose lines read
/// `file.rs: File::semantic_index -> semantic_index_cycle_result`.
fn cycle_recovery_queries(inventory: &str) -> BTreeSet<String> {
    let Some((_, section)) = inventory.split_once("== cycle recovery ==\n") else {
        panic!("the inventory has no cycle recovery section:\n{inventory}");
    };
    section
        .lines()
        .take_while(|line| !line.starts_with("== "))
        .map(|line| {
            let query = line
                .split_once(": ")
                .and_then(|(_, entry)| entry.split_once(" -> "))
                .map(|(query, _)| query);
            match query {
                Some(query) => query.to_string(),
                None => panic!("unexpected cycle recovery line: {line}"),
            }
        })
        .collect()
}

/// Why the fuzz world cannot fire a handler, or `None` when the campaign must
/// fire it. A listed handler that fires fails the campaign, so its entry must
/// be removed once some shape reaches it.
fn unreachable(recovery: &Recovery<'_>) -> Option<&'static str> {
    match recovery {
        Recovery::InheritedLayers(..) => Some(
            "never the repeated key: a `sourced_by()` edge exists only after the resolver reads \
             `exports(target)`, so a source cycle re-enters `exports()` or `semantic_index()` \
             first. `tests/recovery.rs` pins that it does not fire on three cycle shapes.",
        ),
        Recovery::AttachedPackagesAnywhere(_) => Some(
            "dead in production too: its tracked readers are `used_packages()` and \
             `all_workspace_file_dependencies()`, read only by `all_package_dependencies()`, \
             which only `all_used_files()` and `package_fetch_demand()` read. Their readers \
             (`Package::is_pending()`, `visible_names_at()`, `unknown_names_complete()`, the \
             IDE and LSP) are untracked or outside every query that `semantic_index()` reaches, \
             so no cycle can pass through it.",
        ),
        Recovery::BaseBinds(..) => Some(
            "needs a base file that `source()`s a non-base file doing `<<-` on the same name, \
             and the fuzz world gives installed packages, base included, no files and its \
             programs no `<<-`.",
        ),
        Recovery::SemanticIndex(_) |
        Recovery::Exports(_) |
        Recovery::ExportWrites(_) |
        Recovery::ExportValues(_) |
        Recovery::AttachedPackages(_) |
        Recovery::CrossFileLayers(..) |
        Recovery::PackageResolve(..) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each inventory query has a recovery variant. Several projections
    /// can share a query but must have distinct firing names.
    #[test]
    fn test_every_cycle_result_query_has_one_recovery_variant() {
        let handlers = Handlers::load();
        let queries: BTreeSet<String> = handlers
            .handlers
            .iter()
            .map(|handler| handler.query.clone())
            .collect();

        assert_eq!(queries, handlers.inventory);
    }

    #[test]
    fn test_firing_names_are_distinct() {
        let handlers = Handlers::load();
        let firings: BTreeSet<&str> = handlers
            .handlers
            .iter()
            .map(|handler| handler.firing.as_str())
            .collect();

        assert_eq!(firings.len(), handlers.handlers.len());
    }
}
