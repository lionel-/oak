use std::collections::BTreeSet;

use aether_path::FilePath;
use aether_path::VirtualUri;
use oak_semantic::effects::DeclarationTable;
use oak_semantic::stubs::parse_stub;
use oak_semantic::stubs::ParsedStub;
use url::Url;

use crate::Db;
use crate::File;
use crate::FileRevision;
use crate::SourceDb;

/// Oak's bundled stubs as files, one per package with a stub, keyed by
/// package name.
///
/// Each file's text is the stub text `oak_semantic::stubs::text()` embeds,
/// set as the file's source text override, at a synthetic `oak-stub:` path.
/// The files belong to no root, so path lookup and workspace aggregates don't
/// see them, and to no [`crate::Package`]: a stub is found by package name
/// whether or not the package is installed. They are also kept out of
/// [`crate::Package::generated_files()`], whose non-empty list means the
/// sidecar stored primitive stubs.
///
/// The files are created together on first access, like the database's
/// other singleton inputs, and nothing sets their fields afterwards. They
/// bypass the [`crate::IdentityMap`], so an editor buffer opened at an
/// `oak-stub:` URI gets a file of its own and can't replace the embedded
/// text.
///
/// The inputs keep the default durability although they never change. The
/// fuzz oracle resumes comparisons after a cycle recovery only because every
/// cross-revision read of a memo is verified deeply, which a higher
/// durability on any input of this crate would let Salsa skip.
#[salsa::input]
pub struct StubFiles {
    #[returns(ref)]
    pub files: Vec<(String, File)>,
}

impl StubFiles {
    pub fn bundled(db: &dyn Db) -> Self {
        let mut files = Vec::new();
        for package in oak_semantic::stubs::packages() {
            let Some(text) = oak_semantic::stubs::text(package) else {
                continue;
            };
            let url = match Url::parse(&format!("oak-stub:///{package}.ty.R")) {
                Ok(url) => url,
                Err(err) => {
                    log::error!("Can't build the stub path of `{package}`: {err:?}");
                    continue;
                },
            };
            let path = FilePath::Virtual(VirtualUri::new(url));
            let file = File::new(db, path, FileRevision::zero(), Some(text.to_string()), None);
            files.push((package.to_string(), file));
        }
        Self::new(db, files)
    }
}

/// The stub file of `package`, if Oak has a stub for it.
pub fn stub_file(db: &dyn SourceDb, package: &str) -> Option<File> {
    db.stub_files()
        .files(db)
        .iter()
        .find(|(name, _)| name == package)
        .map(|(_, file)| *file)
}

/// The declarations of the stub `file`, by function name.
///
/// Reads the file's parse tree and nothing else: no semantic index and no
/// imports. `&dyn SourceDb` keeps semantic queries out of reach, so a caller
/// that is building an index can ask for a declaration without forming a
/// cycle.
#[salsa::tracked(returns(ref))]
pub fn stub_declarations(db: &dyn SourceDb, file: File) -> ParsedStub {
    parse_stub(&file.parse(db).tree())
}

/// The declarations of every stub by function name, which the builder's
/// resolver hands to the scan (see
/// [`ImportsResolver::declarations()`](oak_semantic::ImportsResolver::declarations))
/// and which consumers outside the scan ask for a resolved callee's
/// declaration.
///
/// Tracked so the table is built once per revision: the scan asks it at
/// every call. Reads only the stub files, through [`stub_declarations()`],
/// so like that query it is safe to call while an index is being built.
///
/// Every reader depends on the whole table, and so on every stub file: each
/// `File::semantic_index()` (through `SalsaImportsResolver` and the cycle
/// fallback), `package_declaration()`, `File::untyped_callee_domains()` and the
/// inherited-shadow diagnostics. Package lookup and call binding read
/// individual declarations. The whole-table
/// dependency costs nothing because [`StubFiles`] is created once and its
/// files are never set. If a declaration source could change, as a stub file
/// whose text is edited or a package's own declarations, a change to one
/// declaration would rerun all of these. Keeping them narrow would take two
/// keyed queries in place of this one:
///
/// - The declaration of a package's function, keyed by package and name,
///   read from [`stub_file()`] and [`stub_declarations()`] of that package
///   alone. `DeclarationTable::lookup()` and `lookup_domains()` callers,
///   such as `package_declaration()` and `effect_in_layers()`, would use it.
/// - The declarations of a name in every package, keyed by name, backdated
///   when they are equal. The scan's spelling-only questions (`declares()`,
///   `lookup_any()`) would use it, so `ImportsResolver::declarations()` would
///   answer per name rather than hand out one table that
///   `SalsaImportsResolver` fetches once per build.
#[salsa::tracked(returns(ref))]
pub fn stub_declaration_table(db: &dyn SourceDb) -> DeclarationTable {
    let files = db.stub_files().files(db);
    let table = DeclarationTable::new(
        files
            .iter()
            .map(|(package, file)| (package.as_str(), stub_declarations(db, *file))),
    );
    #[cfg(test)]
    if db.full_package_lookup() {
        return table.with_full_package_lookup();
    }
    table
}

/// The names of the functions every stub declares. Parses each stub once.
#[salsa::tracked(returns(ref))]
pub fn stub_declared_names(db: &dyn SourceDb) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for (_, file) in db.stub_files().files(db) {
        let stub = stub_declarations(db, *file);
        names.extend(stub.declarations().map(|(name, _)| name.to_string()));
    }
    names
}
