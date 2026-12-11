use std::collections::BTreeSet;

use aether_path::FilePath;
use aether_path::VirtualUri;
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
