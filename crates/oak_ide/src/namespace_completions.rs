use std::iter;

use oak_db::BindingKind;
use oak_db::Db;
use oak_db::File;
use oak_db::NamespaceVisibility;
use oak_db::Package;

/// The names that complete after `package::` or `package:::`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceCompletions {
    pub package: Package,
    /// Whether the completed package or one of its re-export sources
    /// ([`oak_db::PackageNames::reexport_sources`]) is unsettled
    /// ([`oak_db::Package::is_pending()`]). Pending sources can change item
    /// kinds or add internal bindings and `exportPattern()` matches, and
    /// sidecar facts can add lazy data names.
    pub incomplete: bool,
    /// Sorted by name, without duplicates.
    pub items: Vec<NamespaceItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceItem {
    pub name: String,
    pub kind: BindingKind,
}

/// List the names of `package` visible through `::` (`Exported`) or `:::`
/// (`Internal`), as enumerated by [`oak_db::Package::names()`]. `package`
/// resolves in the environment of `file`, the file being completed
/// ([`File::environment()`]), as `::` does at runtime. `None` when that
/// environment knows no package of that name.
pub fn namespace_completions(
    db: &dyn Db,
    file: File,
    package: &str,
    visibility: NamespaceVisibility,
) -> Option<NamespaceCompletions> {
    let package = file.package_by_name(db, package)?;
    let names = package.names(db, visibility);

    let items = names
        .bindings
        .iter()
        .map(|(name, kind)| NamespaceItem {
            name: name.to_string(),
            kind,
        })
        .collect();

    let incomplete = iter::once(package)
        .chain(names.reexport_sources.iter().copied())
        .any(|package| package.is_pending(db));

    Some(NamespaceCompletions {
        package,
        incomplete,
        items,
    })
}
