use std::collections::BTreeMap;

use crate::lookup_counts::count_work;
use crate::BindingKind;
use crate::Bindings;
use crate::Db;
use crate::ExportStatus;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;

/// The names a package's namespace reaches, from [`Package::names()`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PackageNames {
    /// The names with their kinds, sorted by name.
    pub bindings: Bindings,
    /// Packages that re-export classification can read, in first-encounter
    /// order, excluding this package. Includes `importFrom()` sources and
    /// their re-export chains. Pending sources or NAMESPACE changes in these
    /// packages can change the kinds in `bindings`.
    pub reexport_sources: Vec<Package>,
    /// The names in `bindings` that only lazy data provides, sorted. An
    /// attached package makes them visible, while a NAMESPACE `import()`
    /// brings in exports only.
    pub lazy_data_only: Vec<String>,
}

#[salsa::tracked]
impl Package {
    /// The names `pkg::name` (`Exported`) or `pkg:::name` (`Internal`) can
    /// reach in this package, with their kinds. The enumerating counterpart of
    /// [`Package::resolve()`], which answers one name at a time.
    ///
    /// - `Exported` lists explicit `NAMESPACE` exports, the package's own
    ///   bindings matching `exportPattern()`, and its lazy data objects
    ///   ([`Package::lazy_data()`]). Patterns do not apply to imports.
    ///   `Package::resolve()` does not consider lazy data, which has no
    ///   definition to resolve to.
    /// - `Internal` lists internal bindings and explicit exports, but not lazy
    ///   data or the imports environment. Explicit exports remain available
    ///   without fetched sources, except for `importFrom()` re-exports.
    ///   Exports provided only by a bulk `import()` are still listed, although
    ///   R's `pkg:::name` cannot reach them. The index cannot distinguish them
    ///   from bindings assigned at load time.
    /// - `base` has no `NAMESPACE`, so every indexed binding is exported.
    /// - Known export names ([`Package::export_names()`]) replace pattern
    ///   matching and `base`'s indexed bindings for `Exported`, override
    ///   conflicting explicit directives for `Exported`, and both
    ///   visibilities list them, with unknown kind when no binding is indexed.
    ///
    /// Kinds come from [`Package::bindings()`]. An export with no local
    /// binding takes the merged kind of its `importFrom()` source's
    /// definitions, or unknown when none resolve. Lazy data names have unknown
    /// kind unless an export of the same name is listed, which takes
    /// precedence as it does for `pkg::name` lookup. The packages read along
    /// the way are listed in [`PackageNames::reexport_sources`], so callers
    /// can tell when the kinds may still change without following
    /// `importFrom()` chains themselves.
    ///
    /// Cached because completion requests enumerate every attached package.
    /// This query cannot be a cycle's repeated key because resolution and
    /// semantic indexing do not call it. Re-export lookups use
    /// [`Package::resolve()`], which handles re-export cycles, and
    /// [`Package::bindings()`], which does not follow re-exports.
    #[salsa::tracked(returns(ref))]
    pub fn names(self, db: &dyn Db, visibility: NamespaceVisibility) -> PackageNames {
        let bindings = self.bindings(db);
        let is_base = self.is_base(db);
        let export_names = self.export_names(db);

        let mut names: BTreeMap<String, BindingKind> = BTreeMap::new();
        let mut reexport_sources = Vec::new();

        // Known export names replace `base`'s unrestricted exports and
        // pattern matching, as in `Package::export_status()`.
        let all_bindings =
            visibility == NamespaceVisibility::Internal || (is_base && export_names.is_none());
        if all_bindings {
            names.extend(bindings.iter().map(|(name, kind)| (name.to_string(), kind)));
        }

        if !is_base {
            if export_names.is_none() {
                let patterns = self.export_patterns(db);
                let matched = bindings.iter().filter(|(name, _)| patterns.is_match(name));
                names.extend(matched.map(|(name, kind)| (name.to_string(), kind)));
            }

            for name in self.namespace(db).exports.iter() {
                if visibility == NamespaceVisibility::Exported &&
                    self.export_status(db, name) == ExportStatus::NotExported
                {
                    continue;
                }
                let kind = match bindings.get(name) {
                    Some(kind) => kind,
                    // `pkg:::name` does not search the imports environment. A
                    // name re-exported from a bulk `import()` can't be told
                    // apart from one assigned at load time (`utils::osVersion`),
                    // so it stays.
                    None if visibility == NamespaceVisibility::Internal &&
                        self.imported_from(db).contains_key(name) =>
                    {
                        continue;
                    },
                    None => reexport_kind(db, self, name, &mut reexport_sources),
                };
                names.insert(name.to_string(), kind);
            }
        }

        // The loop above already handled the names listed in `export()`,
        // including re-exports that `pkg:::name` can't reach. The other known
        // names are the namespace's own bindings, as pattern exports are, so
        // one without an indexed binding has unknown kind.
        if let Some(export_names) = export_names {
            let explicit = &self.namespace(db).exports;
            for name in export_names {
                if !names.contains_key(name) && !explicit.contains_str(name) {
                    let kind = bindings.get(name).unwrap_or(BindingKind::Unknown);
                    names.insert(name.clone(), kind);
                }
            }
        }

        let mut lazy_data_only = Vec::new();
        if visibility == NamespaceVisibility::Exported {
            for name in self.lazy_data(db) {
                if !names.contains_key(name) {
                    names.insert(name.clone(), BindingKind::Unknown);
                    lazy_data_only.push(name.clone());
                }
            }
        }
        lazy_data_only.sort_unstable();

        // Re-export cycles can include this package in its own dependency list.
        reexport_sources.retain(|source| *source != self);

        PackageNames {
            bindings: Bindings::from_entries(names),
            reexport_sources,
            lazy_data_only,
        }
    }
}

fn reexport_kind(
    db: &dyn Db,
    package: Package,
    name: &str,
    sources: &mut Vec<Package>,
) -> BindingKind {
    let Some(source) = package.import_source(db, name) else {
        return BindingKind::Unknown;
    };
    for package in source.reexport_chain(db, name, NamespaceVisibility::Exported) {
        if !sources.contains(&package) {
            sources.push(package);
        }
    }

    source
        .resolve(db, Name::new(db, name), NamespaceVisibility::Exported)
        .into_iter()
        .map(|definition| {
            let file = definition.file(db);
            let name = definition.name(db).text(db);
            file.bindings(db)
                .get(name.as_str())
                .unwrap_or(BindingKind::Unknown)
        })
        .reduce(BindingKind::merge)
        .unwrap_or(BindingKind::Unknown)
}

impl Package {
    /// The packages [`Package::resolve()`] may read for `name`, in resolution
    /// lookup order. The chain starts with this package and follows
    /// `importFrom()` until a package would repeat. Each
    /// [`Package::import_source()`] lookup uses the current importer's
    /// environment, which can change from one hop to the next.
    ///
    /// With `Exported` visibility, each importing package must explicitly
    /// export `name` in its `NAMESPACE`. With `Internal` visibility, the chain
    /// contains only this package because `pkg:::name` does not search imports.
    /// `exportPattern()` does not apply to imports, so it cannot extend the
    /// chain. The chain depends only on `NAMESPACE` metadata, so pending
    /// sources cannot extend it either.
    ///
    /// This is a dependency list, not a record of the packages resolution
    /// actually reads. It includes hops beyond a package that binds `name`
    /// itself, where resolution would stop. Checking for those bindings would
    /// read [`Package::bindings()`] and parse every file in each package on
    /// the chain. A lookup that misses would pay that cost for every attached
    /// package.
    ///
    /// Callers tracking incomplete answers must include every hop because
    /// pending sources can change where resolution stops. Extra dependencies
    /// can delay a settled answer, but missing one can leave a changed answer
    /// marked as settled.
    pub fn reexport_chain(
        self,
        db: &dyn Db,
        name: &str,
        visibility: NamespaceVisibility,
    ) -> Vec<Package> {
        count_work!(ReexportChain);
        let mut chain = vec![self];
        if visibility == NamespaceVisibility::Internal {
            return chain;
        }
        let mut current = self;
        loop {
            if !current.export_status(db, name).follows_imports() {
                break;
            }
            let Some(next) = current.import_source(db, name) else {
                break;
            };
            if chain.contains(&next) {
                break;
            }
            count_work!(ReexportHop);
            chain.push(next);
            current = next;
        }
        chain
    }
}
