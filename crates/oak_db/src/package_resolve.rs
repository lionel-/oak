use rustc_hash::FxHashSet;

use crate::recovery::record;
use crate::recovery::Recovery;
use crate::stub_declarations;
use crate::stub_file;
use crate::Db;
use crate::Definition;
use crate::File;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::SourceDb;

/// Which definitions of a package binding to return, including when a
/// re-export leads to another package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackageProjection {
    /// All definitions in the package's files, as in [`Package::resolve()`].
    All,
    /// Prefer a shipped declaration, then generated bindings, then sources.
    Analysis,
    /// Source definitions for navigation, never generated or shipped stubs.
    Sources,
}

#[salsa::tracked]
impl<'db> Package {
    /// Resolve `name` against this package's top-level bindings.
    ///
    /// - `Exported` (R's `pkg::name`) gates on [`Package::export_status()`]:
    ///   the package's NAMESPACE `export()` and `exportPattern()` directives,
    ///   or its known export names. An internal binding is invisible even if
    ///   it exists.
    /// - `Internal` (R's `pkg:::name`) returns any top-level binding regardless
    ///   of `NAMESPACE`. R looks up `pkg:::name` in the namespace environment
    ///   without searching its imports, so this lookup does not follow
    ///   `importFrom()`, even for re-exported names.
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
    /// Returns an empty `Vec` when neither the package nor an eligible
    /// re-export provides a definition. Also returns an empty `Vec` when
    /// `Exported` is requested and [`Package::export_status()`] excludes the name.
    pub fn resolve(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> Vec<Definition<'db>> {
        self.resolve_projected(db, name, visibility, PackageProjection::All)
    }

    /// Apply the visibility and re-export rules of [`Self::resolve()`] to
    /// one projection. A tier wins by binding the name. Keep every candidate,
    /// even when [`Definition::function()`] can't identify its value.
    /// Analysis and navigation return each definition once, in lookup order.
    #[salsa::tracked(returns(clone), cycle_result = resolve_cycle_result)]
    pub fn resolve_projected(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        projection: PackageProjection,
    ) -> Vec<Definition<'db>> {
        let name_str = name.text(db).as_str();

        let follows_imports = match visibility {
            NamespaceVisibility::Internal => false,
            NamespaceVisibility::Exported => match self.export_status(db, name_str) {
                ExportStatus::NotExported => return Vec::new(),
                status => status.follows_imports(),
            },
        };

        if projection == PackageProjection::Analysis {
            if let Some(definitions) = stub_function(db, self.name(db), name) {
                return definitions;
            }
            let generated = definitions_in_files(db, self.generated_files(db), name);
            if !generated.is_empty() {
                return generated;
            }
        }

        let mut results = match projection {
            PackageProjection::All => self
                .files(db)
                .iter()
                .flat_map(|file| file.resolve_export(db, name))
                .collect(),
            PackageProjection::Analysis | PackageProjection::Sources => {
                definitions_in_files(db, self.source_files(db), name)
            },
        };
        if projection == PackageProjection::Sources {
            // `source()` can forward a generated binding from another package
            // or an ordinary script outside this package's `source_files()`.
            results.retain(|definition| {
                let file = definition.file(db);
                !file
                    .package(db)
                    .is_some_and(|owner| owner.generated_files(db).contains(&file))
            });
        }
        if results.is_empty() && follows_imports {
            if let Some(source) = self.import_source(db, name_str) {
                return source.resolve_projected(
                    db,
                    name,
                    NamespaceVisibility::Exported,
                    projection,
                );
            }
        }
        results
    }
}

/// Definitions of a function declared in Oak's stub, even without an
/// installed package. Only `None` means the stub doesn't declare the name.
/// A declaration with no usable definition must still stop analysis from
/// switching to the sources when they arrive.
fn stub_function<'db>(
    db: &'db dyn Db,
    package: &str,
    name: Name<'db>,
) -> Option<Vec<Definition<'db>>> {
    let file = stub_file(db, package)?;
    stub_declarations(db, file).declaration(name.text(db))?;
    Some(file.resolve_export(db, name))
}

fn definitions_in_files<'db>(
    db: &'db dyn Db,
    files: &[File],
    name: Name<'db>,
) -> Vec<Definition<'db>> {
    let mut seen = FxHashSet::default();
    files
        .iter()
        .flat_map(|file| file.resolve_export(db, name))
        .filter(|definition| seen.insert(*definition))
        .collect()
}

/// Return no candidates when re-export resolution revisits the same query key.
/// This matches the result for a re-export whose source package is not loaded.
fn resolve_cycle_result<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    package: Package,
    name: Name<'db>,
    visibility: NamespaceVisibility,
    projection: PackageProjection,
) -> Vec<Definition<'db>> {
    record(
        db,
        Recovery::PackageResolve(package, name, visibility, projection),
    );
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
    /// In the package's known export names ([`Package::export_names()`])
    /// but not listed in `export()`. The names cover `base` and the matches
    /// of `exportPattern()`, which apply only to the namespace's own
    /// bindings, not to its imports. The package exports the name even when
    /// no definition resolves.
    Listed,
    /// Matched by `exportPattern()` but not listed in `export()`, with export
    /// names unknown. Patterns apply only to the namespace's own bindings,
    /// not to its imports.
    Pattern,
    /// The package has no `NAMESPACE` (`base`) and its export names are
    /// unknown, so every top-level binding is exported.
    Unrestricted,
    NotExported,
}

impl ExportStatus {
    /// Whether `pkg::name` may follow `importFrom()` when the package has
    /// no definition of its own. Pattern matches alone do not allow this.
    pub fn follows_imports(self) -> bool {
        match self {
            ExportStatus::Explicit | ExportStatus::Unrestricted => true,
            ExportStatus::Listed | ExportStatus::Pattern | ExportStatus::NotExported => false,
        }
    }
}

impl Package {
    /// Classify how the package exports `name` using metadata and export
    /// names alone, without fetched sources. [`ExportStatus::Pattern`] is not
    /// proof of a binding. It permits export only if the package defines the
    /// name itself.
    ///
    /// Known export names replace pattern matching and `base`'s unrestricted
    /// exports, even when sources are fetched: they are R's own export list
    /// for the installed build, while sources can define bindings the build
    /// doesn't export or miss bindings created at load time. `export()` is
    /// checked first, so an explicit export keeps following `importFrom()`.
    pub fn export_status(self, db: &dyn SourceDb, name: &str) -> ExportStatus {
        let listed = self.export_names(db).map(|names| {
            names
                .binary_search_by(|listed| listed.as_str().cmp(name))
                .is_ok()
        });
        let listed_status = |listed: bool| match listed {
            true => ExportStatus::Listed,
            false => ExportStatus::NotExported,
        };

        if self.name(db) == "base" {
            return listed.map_or(ExportStatus::Unrestricted, listed_status);
        }
        if self.namespace(db).exports.contains_str(name) {
            return ExportStatus::Explicit;
        }
        if let Some(listed) = listed {
            return listed_status(listed);
        }
        if self.export_patterns(db).is_match(name) {
            return ExportStatus::Pattern;
        }
        ExportStatus::NotExported
    }
}
