use rustc_hash::FxHashSet;

use crate::file_imports::CollationView;
use crate::load_context::load_context;
use crate::workspace_files;
use crate::Db;
use crate::Environment;
use crate::Package;
use crate::RootKind;

/// Packages that any workspace root depends on
///
/// Resolve each name in the requesting file's, loader's or package's
/// environment. Keep distinct installed copies even if they share a name.
///
/// Sort unique packages by name, then `DESCRIPTION` path, so a change in
/// request order alone leaves the query result unchanged.
///
/// Unknown packages (not installed) are dropped, along with those that resolve to a
/// workspace package (which is currently being worked on).
#[salsa::tracked(returns(ref))]
pub fn all_package_dependencies(db: &dyn Db) -> Vec<Package> {
    // Split into several queries to maximize backdating (changing a workspace file
    // shouldn't require re-querying `DESCRIPTION` dependencies)
    let from_files = all_workspace_file_dependencies(db);
    let from_loaders = all_workspace_loader_dependencies(db);
    let from_packages = all_workspace_package_dependencies(db);
    let from_search = default_search_path_packages(db);

    let mut packages: Vec<Package> = Vec::with_capacity(
        from_files.len() + from_loaders.len() + from_packages.len() + from_search.len(),
    );
    packages.extend(from_files);
    packages.extend(from_loaders);
    packages.extend(from_packages);
    packages.extend(from_search);

    sort_packages(db, &mut packages);
    packages
}

/// Installed packages whose sources the host should fetch, including
/// [`all_package_dependencies()`] and their transitive re-export sources.
///
/// A package counts as a re-export source when the importing package's
/// `NAMESPACE` lists the same name in `export()` and `importFrom()`.
/// [`crate::PackageNames::reexport_sources`] records the sources that can
/// affect an answer's binding kinds. Fetch demand includes every re-export
/// source of each demanded package, regardless of which names a caller reads.
/// Following re-exports reads only `NAMESPACE` files, never the R sources of
/// installed packages. Each re-export source resolves in the environment of
/// the package that imports it.
///
/// Kept separate from [`all_package_dependencies()`] so
/// [`crate::all_used_files()`] does not include files solely because their
/// package supplies a re-export.
///
/// A visited set stops `NAMESPACE` re-export cycles. Following a re-export
/// does not call this query recursively, so these cycles need no Salsa cycle
/// handler.
///
/// Returns unique packages sorted by name, then `DESCRIPTION` path. Two
/// installed copies of one package are both kept, so each is fetched and each
/// waits for its sources ([`Package::is_pending()`]).
#[salsa::tracked(returns(ref))]
pub fn package_fetch_demand(db: &dyn Db) -> Vec<Package> {
    let mut packages: Vec<Package> = all_package_dependencies(db).clone();
    let mut seen: FxHashSet<Package> = packages.iter().copied().collect();

    let mut next = 0;
    while let Some(&package) = packages.get(next) {
        next += 1;
        let environment = package.environment(db);
        let requests = reexport_source_names(db, package).map(|name| (environment, name));
        for source in installed_packages(db, requests) {
            if seen.insert(source) {
                packages.push(source);
            }
        }
    }

    sort_packages(db, &mut packages);
    packages
}

/// Names of the packages that `package`'s `NAMESPACE` re-exports from, with
/// one entry per re-exported name.
fn reexport_source_names(db: &dyn Db, package: Package) -> impl Iterator<Item = &str> {
    let imported_from = package.imported_from(db);
    package
        .namespace(db)
        .exports
        .iter()
        .filter_map(|name| imported_from.get(name))
        .map(String::as_str)
}

/// Packages explicitly used by workspace files, resolved in each file's
/// environment.
///
/// i.e. `library()` / `require()` / `::` / `:::`
///
/// For result ordering, see [`all_package_dependencies()`].
#[salsa::tracked(returns(ref))]
pub(crate) fn all_workspace_file_dependencies(db: &dyn Db) -> Vec<Package> {
    // It's likely that we will have a lot of duplicated package use across workspace
    // files, so resolve each name only once per environment.
    let mut requests: FxHashSet<(Environment, &str)> = FxHashSet::default();

    for &file in workspace_files(db) {
        let environment = file.environment(db);
        requests.extend(
            file.used_packages(db)
                .iter()
                .map(|name| (environment, name.text(db).as_str())),
        );
    }

    installed_packages(db, requests)
}

/// Packages implicitly attached by loaders, including `shiny` for apps and
/// `testthat` for test files.
///
/// These packages resolve through [`File::imports`](crate::File::imports) even
/// when no source file explicitly mentions them.
///
/// Loader detection reads paths, directory listings, and `source_text()` rather
/// than semantic indexes, so it cannot cycle through index construction.
///
/// Resolve these packages in the same loader environment as
/// [`File::imports()`](crate::File::imports()). For result ordering, see
/// [`all_package_dependencies()`].
#[salsa::tracked(returns(ref))]
pub(crate) fn all_workspace_loader_dependencies(db: &dyn Db) -> Vec<Package> {
    let mut requests: FxHashSet<(Environment, &'static str)> = FxHashSet::default();

    for &file in workspace_files(db) {
        let context = load_context(db, file, CollationView::Deferred);
        if context.implicit_attaches.is_empty() {
            continue;
        }
        let environment = context.kind.environment(db, file);
        requests.extend(
            context
                .implicit_attaches
                .into_iter()
                .map(|name| (environment, name)),
        );
    }

    installed_packages(db, requests)
}

/// Packages used by any workspace package's `DESCRIPTION` file
///
/// We take `Depends` and `Imports`, but not `Suggests`, as `Suggests` will
/// instead be referenced by `::` elsewhere as required. Each name resolves in
/// the package's environment ([`Package::environment()`]).
///
/// For result ordering, see [`all_package_dependencies()`].
#[salsa::tracked(returns(ref))]
pub(crate) fn all_workspace_package_dependencies(db: &dyn Db) -> Vec<Package> {
    // We aren't expecting there to be many duplicates here (probably none for single
    // package workspaces), so a simple Vec is fine
    let mut requests: Vec<(Environment, &str)> = Vec::new();

    for root in db.workspace_roots().roots(db).iter() {
        for &package in root.packages(db) {
            let Some(description) = package.description(db) else {
                continue;
            };
            let environment = package.environment(db);
            let names = description.depends.iter().chain(&description.imports);
            requests.extend(names.map(|name| (environment, name.as_str())));
        }
    }

    installed_packages(db, requests)
}

/// Packages implicitly used by a workspace via R's default search path
///
/// - Workspace scripts always implicitly use these packages, even if they aren't
///   mentioned via a `library()` / `::` call.
///
/// - Workspace package files technically only depend on {base}, but if your package has
///   any arbitrary scripts in it then we are going need the rest of the base packages
///   anyways, and returning them all here just ensures that their sources are available,
///   it doesn't affect package diagnostics, so it's okay to over approximate for
///   simplicity.
///
/// Resolve these names in the default environment and every live workspace
/// environment because any of them can run a workspace script.
///
/// For result ordering, see [`all_package_dependencies()`].
#[salsa::tracked(returns(ref))]
pub(crate) fn default_search_path_packages(db: &dyn Db) -> Vec<Package> {
    let mut environments = vec![db.default_environment()];
    environments.extend(db.workspace_environments().environments(db));

    let requests = environments.into_iter().flat_map(|environment| {
        crate::search::DEFAULT_SEARCH_PATH_PACKAGES
            .into_iter()
            .map(move |name| (environment, name))
    });
    installed_packages(db, requests)
}

/// Resolves each `(environment, name)` request to its `Package`, throwing out:
/// - Non-installed packages (untracked by the db)
/// - Workspace packages (actively being worked on by the user, so `R/` is present
///   already)
///
/// Returned unique and sorted, see [`sort_packages()`].
fn installed_packages<'a>(
    db: &dyn Db,
    requests: impl IntoIterator<Item = (Environment, &'a str)>,
) -> Vec<Package> {
    let mut packages = Vec::new();

    for (environment, name) in requests {
        let Some(package) = environment.package_by_name(db, name) else {
            continue;
        };
        let Some(root) = db.root_by_package(package) else {
            continue;
        };
        if root.kind(db) != RootKind::Library {
            continue;
        }
        packages.push(package);
    }

    sort_packages(db, &mut packages);
    packages
}

/// Break ties between copies of the same package by `DESCRIPTION` path
/// so the result does not depend on which environment requested them first.
fn sort_packages(db: &dyn Db, packages: &mut Vec<Package>) {
    packages.sort_by_cached_key(|package| {
        (
            package.name(db).as_str(),
            package.description_path(db).to_string(),
        )
    });
    packages.dedup();
}
