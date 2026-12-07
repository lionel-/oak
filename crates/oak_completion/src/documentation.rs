//! Package-help targets of candidates, with the route that finds them again.

use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;

use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::File;
use oak_db::NamespaceVisibility;
use oak_db::Package;
use oak_db::RootKind;
use oak_db::VisibleName;
use oak_ide::BindingOwner;
use oak_ide::DocumentationLookup;
use oak_ide::DocumentationTarget;
use oak_ide::VisibleNameDocumentation;
use oak_ide::documentation_target;
use oak_ide::namespace_documentation_target;
use oak_ide::package_documentation_target;
use oak_ide::visible_name_documentation;

use crate::answer::ItemDocumentation;

/// A candidate's target for package-help lookup during resolve, with the
/// route that found it.
///
/// A host that keeps the target until resolve can follow the route again in
/// the current document and environment, and compare the targets. A changed
/// target means the candidate's documentation may now come from other
/// packages, as when a re-exporting package's `NAMESPACE` switches donors.
#[derive(Clone, Debug, PartialEq)]
pub struct PackageDocumentation {
    pub target: DocumentationTarget,
    pub route: DocumentationRoute,
}

/// The documentation of a visible name's candidate under
/// [`visible_name_documentation()`], with the route matching its supplier.
pub(crate) fn visible_name_item_documentation(
    db: &dyn Db,
    file: File,
    name: &VisibleName,
) -> ItemDocumentation {
    let text = name.name.text(db).to_string();
    let Some(documentation) = visible_name_documentation(db, file, name) else {
        return ItemDocumentation::Unknown;
    };
    match documentation {
        VisibleNameDocumentation::Package {
            package,
            visibility,
            target,
        } => ItemDocumentation::Documented(PackageDocumentation {
            target,
            route: DocumentationRoute::Visible {
                package,
                name: text,
                visibility,
            },
        }),
        VisibleNameDocumentation::UserCode => ItemDocumentation::Undocumented,
    }
}

/// The documentation of a package-name candidate: the overview page of the
/// package `file`'s environment selects for `name`. Unknown when it selects
/// none, so a host may still document the name.
pub(crate) fn package_name_documentation(db: &dyn Db, file: File, name: &str) -> ItemDocumentation {
    let Some(package) = file.package_by_name(db, name) else {
        return ItemDocumentation::Unknown;
    };
    ItemDocumentation::Documented(PackageDocumentation {
        target: package_documentation_target(db, file, package),
        route: DocumentationRoute::Package {
            name: name.to_string(),
        },
    })
}

/// Use the callee's package-help target to document its formals. If the
/// source text cannot be read to build a [`DocumentationRoute::Callee`],
/// leave the items undocumented rather than use another function's page.
/// User-code bindings also stay undocumented. Unknown owners allow fallback
/// documentation.
pub(crate) fn callee_formal_documentation(
    db: &dyn Db,
    file: File,
    callee: TextRange,
    lookup: &DocumentationLookup,
) -> ItemDocumentation {
    match lookup.owner() {
        BindingOwner::Unknown => ItemDocumentation::Unknown,
        BindingOwner::UserCode => ItemDocumentation::Undocumented,
        BindingOwner::Packages(_) => {
            let route = DocumentationRoute::callee(db, file, callee);
            match lookup.package_target().cloned().zip(route) {
                Some((target, route)) => {
                    ItemDocumentation::Documented(PackageDocumentation { target, route })
                },
                None => ItemDocumentation::Undocumented,
            }
        },
    }
}

/// How a completion source found a [`DocumentationTarget`].
#[derive(Clone, Debug, PartialEq)]
pub enum DocumentationRoute {
    /// `package::name` or `package:::name`. The package is found by name
    /// through [`File::package_by_name()`], like the completed expression.
    Qualified {
        package: String,
        name: String,
        visibility: NamespaceVisibility,
    },
    /// A visible name that `package` supplies, through an export
    /// ([`NamespaceVisibility::Exported`], documented like `package::name`)
    /// or definitions in its namespace files
    /// ([`NamespaceVisibility::Internal`], documented like
    /// `package:::name`). The route holds only while `package` is live: a
    /// workspace package still in a workspace root, or the installed package
    /// that the request file's environment still selects for its name.
    Visible {
        package: Package,
        name: String,
        visibility: NamespaceVisibility,
    },
    /// The callee spanning `range` in the request file. The route holds only
    /// while the text up to the callee's end is unchanged, so that `range`
    /// still spans the same callee. `prefix` is a hash of that text.
    Callee { range: TextRange, prefix: u64 },
    /// The package named `name`, whose overview page documents a package-name
    /// candidate. Found by name through [`File::package_by_name()`], like the
    /// package `library(name)` loads.
    Package { name: String },
}

impl DocumentationRoute {
    pub(crate) fn callee(db: &dyn Db, file: File, range: TextRange) -> Option<Self> {
        let prefix = prefix_hash(db, file, range)?;
        Some(Self::Callee { range, prefix })
    }

    /// Resolve the route in the current `file`. Returns `None` if the
    /// qualified or named package is unknown, the exporter is no longer live, the
    /// text through the callee's end has changed, or the callee has no
    /// package target ([`oak_ide::DocumentationLookup::package_target()`]).
    /// A guessed `base` target is not enough to document parameters.
    ///
    /// Packages are resolved again, so a re-export's donor is the one the
    /// re-exporting package imports in its current environment.
    ///
    /// This doesn't recheck conditions on the completion position, such as
    /// whether the export is still the only visible binding of the name.
    pub fn target(&self, db: &dyn Db, file: File) -> Option<DocumentationTarget> {
        match self {
            Self::Qualified {
                package,
                name,
                visibility,
            } => {
                let package = file.package_by_name(db, package)?;
                Some(namespace_documentation_target(
                    db,
                    file,
                    package,
                    name,
                    *visibility,
                ))
            },
            Self::Visible {
                package,
                name,
                visibility,
            } => {
                if !is_live_exporter(db, file, *package) {
                    return None;
                }
                Some(namespace_documentation_target(
                    db,
                    file,
                    *package,
                    name,
                    *visibility,
                ))
            },
            Self::Callee { range, prefix } => {
                if prefix_hash(db, file, *range) != Some(*prefix) {
                    return None;
                }
                documentation_target(db, file, *range)
                    .package_target()
                    .cloned()
            },
            Self::Package { name } => {
                let package = file.package_by_name(db, name)?;
                Some(package_documentation_target(db, file, package))
            },
        }
    }
}

/// Whether `package` is live, as [`DocumentationRoute::Visible`] requires.
/// A workspace package isn't looked up by name, because another live
/// checkout of the package can shadow it by name.
fn is_live_exporter(db: &dyn Db, file: File, package: Package) -> bool {
    let Some(root) = db.root_by_package(package) else {
        return false;
    };
    match root.kind(db) {
        RootKind::Workspace => true,
        RootKind::Library => file.package_by_name(db, package.name(db)) == Some(package),
    }
}

fn prefix_hash(db: &dyn Db, file: File, range: TextRange) -> Option<u64> {
    let prefix = file.source_text(db).get(..usize::from(range.end()))?;
    let mut hasher = DefaultHasher::new();
    prefix.hash(&mut hasher);
    Some(hasher.finish())
}
