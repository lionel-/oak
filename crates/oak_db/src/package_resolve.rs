use crate::recovery::record;
use crate::recovery::Recovery;
use crate::Db;
use crate::Definition;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::SourceDb;

#[salsa::tracked]
impl<'db> Package {
    /// Resolve `name` against this package's top-level bindings.
    ///
    /// - `Exported` (R's `pkg::name`) gates on the package's NAMESPACE `export()`
    ///   and `exportPattern()` directives: an internal binding is invisible even
    ///   if it exists.
    /// - `Internal` (R's `pkg:::name`) returns any top-level binding regardless
    ///   of NAMESPACE.
    ///
    /// Iterates [`Package::files`] and aggregates each file's
    /// [`File::resolve_export`] for `name`.
    ///
    /// Returns a `Vec` because a package's namespace can carry more than one
    /// binding per name. A common pattern is a top-level stub overridden from
    /// an `.onLoad` hook via `<<-`:
    ///
    /// ```r
    /// # R/foo.R
    /// foo <- function() stop("not loaded yet")
    ///
    /// # R/zzz.R
    /// .onLoad <- function(libname, pkgname) {
    ///   foo <<- function() "real implementation"
    /// }
    /// ```
    ///
    /// Both bindings live in the package namespace; both come back as
    /// candidates. Conditional fan-out within a single file (e.g.
    /// `if cond x <- 1 else x <- 2`) surfaces here the same way.
    ///
    /// Returns an empty Vec when the name isn't bound anywhere in the package,
    /// or when `Exported` is requested for a name that is neither in
    /// `namespace.exports` nor matched by an export pattern.
    #[salsa::tracked(returns(clone), cycle_result = resolve_cycle_result)]
    pub fn resolve(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> Vec<Definition<'db>> {
        let name_str = name.text(db).as_str();

        let follows_imports = match visibility {
            NamespaceVisibility::Internal => true,
            NamespaceVisibility::Exported => match self.export_status(db, name_str) {
                ExportStatus::NotExported => return Vec::new(),
                status => status.follows_imports(),
            },
        };

        let mut results = Vec::new();
        for &file in self.files(db) {
            results.extend(file.resolve_export(db, name));
        }

        // Re-exports. A name brought in by `importFrom()` and surfaced again by
        // `export()` has no binding in this package's own files, so the loop
        // above returns empty. Follow the import to the source package and
        // resolve the name among its exports instead.
        if results.is_empty() && follows_imports {
            if let Some(source_name) = self.imported_from(db).get(name_str) {
                if let Some(source) = db.package_by_name(source_name) {
                    results = source.resolve(db, name, NamespaceVisibility::Exported);
                }
            }
        }

        results
    }
}

/// Return no candidates when re-export resolution revisits the same query key.
/// This matches the result for a re-export whose source package is not loaded.
fn resolve_cycle_result<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    package: Package,
    name: Name<'db>,
    visibility: NamespaceVisibility,
) -> Vec<Definition<'db>> {
    record(db, Recovery::PackageResolve(package, name, visibility));
    log::warn!(
        "Cyclic NAMESPACE re-export of `{}` detected at `{}`. Resolving to no candidates.",
        name.text(db).as_str(),
        package.name(db),
    );
    Vec::new()
}

/// How a package's `NAMESPACE` exports a name, from
/// [`Package::export_status()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportStatus {
    /// Listed in `export()`. The name may be a re-export that the package
    /// brings in with `importFrom()`.
    Explicit,
    /// Matched by `exportPattern()` but not listed in `export()`. Patterns
    /// apply only to the namespace's own bindings, not to its imports.
    Pattern,
    /// The package has no `NAMESPACE` (`base`), so every top-level binding
    /// is exported.
    Unrestricted,
    NotExported,
}

impl ExportStatus {
    /// Whether `pkg::name` may follow `importFrom()` when the package has
    /// no definition of its own. Pattern matches alone do not allow this.
    pub fn follows_imports(self) -> bool {
        match self {
            ExportStatus::Explicit | ExportStatus::Unrestricted => true,
            ExportStatus::Pattern | ExportStatus::NotExported => false,
        }
    }
}

impl Package {
    /// Classify how the package exports `name` using metadata alone, without
    /// fetched sources. [`ExportStatus::Pattern`] is not proof of a binding.
    /// It permits export only if the package defines the name itself.
    pub fn export_status(self, db: &dyn SourceDb, name: &str) -> ExportStatus {
        if self.name(db) == "base" {
            return ExportStatus::Unrestricted;
        }
        if self.namespace(db).exports.contains_str(name) {
            return ExportStatus::Explicit;
        }
        if self.export_patterns(db).is_match(name) {
            return ExportStatus::Pattern;
        }
        ExportStatus::NotExported
    }
}
