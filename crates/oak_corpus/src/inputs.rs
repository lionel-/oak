//! The manifest describes the fixture on disk. Each worker separately reports
//! which files Oak discovered and decoded.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::ErrorKind;
use std::path::MAIN_SEPARATOR;
use std::path::Path;
use std::path::PathBuf;

use aether_path::FilePath;
use anyhow::Context;
use anyhow::anyhow;
use clap::Args;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::ImportLayer;
use oak_db::OakDatabase;
use oak_package_metadata::description::Description;
use oak_scan::LibraryListing;
use oak_scan::list_libraries;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use walkdir::DirEntry;
use walkdir::WalkDir;

use crate::analyze::database;

#[derive(Args, Serialize, Deserialize)]
pub struct Fixture {
    pub corpus: PathBuf,
    /// Repeat in search order, including R's base library.
    #[arg(long = "library", required = true)]
    pub libraries: Vec<PathBuf>,
    /// TSV of package and export name. Later files replace earlier package lists.
    #[arg(long)]
    pub exports: Vec<PathBuf>,
    /// TSV of package and lazy-data name. An empty name means a known empty list.
    #[arg(long)]
    pub lazy_data: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub projects: BTreeSet<String>,
    files: BTreeMap<String, String>,
    libraries: Vec<BTreeMap<String, Package>>,
    exports: Vec<String>,
    lazy_data: Vec<String>,
    default_packages: Vec<String>,
    diagnostics: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Package {
    version: String,
    metadata: BTreeMap<String, String>,
}

impl Manifest {
    pub fn observe(fixture: &Fixture) -> anyhow::Result<Self> {
        check_root(&fixture.corpus)?;
        for library in &fixture.libraries {
            check_root(library)?;
            check_library(library)?;
        }
        let mut files = BTreeMap::new();
        let mut projects = BTreeSet::new();
        for entry in tree(&fixture.corpus) {
            let entry = entry?;
            let path = relative_path(&fixture.corpus, entry.path())?;
            if entry.file_type().is_file() {
                files.insert(path, digest(entry.path())?);
            } else if entry.depth() == 2 {
                projects.insert(path);
            }
        }
        if projects.is_empty() {
            return Err(anyhow!("Expected directories under CORPUS/<set>/<project>"));
        }

        let listings = list_libraries(fixture.libraries.clone());
        let libraries = listings
            .iter()
            .map(library_manifest)
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            projects,
            files,
            libraries,
            exports: fixture
                .exports
                .iter()
                .map(|path| digest(path))
                .collect::<anyhow::Result<_>>()?,
            lazy_data: fixture
                .lazy_data
                .iter()
                .map(|path| digest(path))
                .collect::<anyhow::Result<_>>()?,
            default_packages: default_packages(&database(fixture, listings)?)?,
            diagnostics: "all File::diagnostics (including experimental)".into(),
        })
    }

    pub fn differences(&self, other: &Self) -> Vec<String> {
        let mut changes = Vec::new();
        if self.projects != other.projects {
            changes.push("project list".into());
        }
        for path in changed_keys(&self.files, &other.files) {
            changes.push(format!("file {path}"));
        }
        if self.libraries.len() != other.libraries.len() {
            changes.push("number of libraries".into());
        }
        for (index, (left, right)) in self.libraries.iter().zip(&other.libraries).enumerate() {
            for name in changed_keys(left, right) {
                changes.push(format!("library {} package {name}", index + 1));
            }
        }
        for (label, changed) in [
            ("export facts", self.exports != other.exports),
            ("lazy-data facts", self.lazy_data != other.lazy_data),
            (
                "default packages",
                self.default_packages != other.default_packages,
            ),
            ("diagnostics", self.diagnostics != other.diagnostics),
        ] {
            if changed {
                changes.push(label.into());
            }
        }
        changes
    }

    // This is compact JSON in declaration order. Sort maps and project names,
    // but keep the caller's library and fact-file order: precedence matters.
    pub fn digest(&self) -> anyhow::Result<String> {
        Ok(sha256(&serde_json::to_vec(self)?))
    }
}

pub fn changed_keys<'a, T: PartialEq>(
    left: &'a BTreeMap<String, T>,
    right: &'a BTreeMap<String, T>,
) -> BTreeSet<&'a String> {
    left.keys()
        .chain(right.keys())
        .filter(|key| left.get(*key) != right.get(*key))
        .collect()
}

/// Use archive separators for the manifest, project keys and diagnostic sites.
pub fn relative_path(root: &Path, path: &Path) -> anyhow::Result<String> {
    let relative = path.strip_prefix(root)?;
    let text = relative.to_str().context("Expected a UTF-8 corpus path")?;
    Ok(text.replace(MAIN_SEPARATOR, "/"))
}

fn tree(root: &Path) -> impl Iterator<Item = anyhow::Result<DirEntry>> {
    WalkDir::new(root)
        .follow_root_links(false)
        .into_iter()
        .map(|entry| {
            let entry = entry?;
            if !entry.file_type().is_dir() && !entry.file_type().is_file() {
                return Err(anyhow!(
                    "Not a regular file or directory: {}",
                    entry.path().display()
                ));
            }
            Ok(entry)
        })
}

fn check_root(path: &Path) -> anyhow::Result<()> {
    if !path.is_dir() || FilePath::from_path_buf(path.to_owned()).is_none() {
        return Err(anyhow!(
            "Expected an absolute UTF-8 directory: {}",
            path.display()
        ));
    }
    Ok(())
}

const METADATA: [&str; 5] = [
    "DESCRIPTION",
    "Meta/package.rds",
    "NAMESPACE",
    "INDEX",
    "data/Rdata.rds",
];

// Check paths before list_libraries follows package links or reads NAMESPACE.
// Links elsewhere (such as bundled documentation) don't affect diagnostics.
fn check_library(root: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let dir = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() && dir.is_dir() {
            return Err(anyhow!("Symlinked package directory: {}", dir.display()));
        }
        if !kind.is_dir() {
            continue;
        }
        for name in ["Meta", "data"].into_iter().chain(METADATA) {
            let path = dir.join(name);
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            if metadata.is_symlink() || (METADATA.contains(&name) && !metadata.is_file()) {
                return Err(anyhow!("Invalid package metadata path: {}", path.display()));
            }
        }
    }
    Ok(())
}

fn library_manifest(listing: &LibraryListing) -> anyhow::Result<BTreeMap<String, Package>> {
    let mut packages = BTreeMap::new();
    for entry in &listing.packages {
        let dir = listing.path.join(&entry.name);
        let bytes = fs::read(dir.join("DESCRIPTION"))?;
        // A legacy DESCRIPTION can have non-UTF-8 bytes outside Version.
        let description = Description::parse(&String::from_utf8_lossy(&bytes))
            .with_context(|| format!("Reading DESCRIPTION in {}", dir.display()))?;
        let mut metadata = BTreeMap::new();
        for name in METADATA {
            let path = dir.join(name);
            if path.try_exists()? {
                metadata.insert(name.into(), digest(&path)?);
            }
        }
        packages.insert(entry.name.clone(), Package {
            version: description.version,
            metadata,
        });
    }
    Ok(packages)
}

// Ask Oak what an empty script sees instead of copying its private search path
// or starting R to inspect the user's session.
fn default_packages(db: &OakDatabase) -> anyhow::Result<Vec<String>> {
    let file = File::new(
        db,
        FilePath::parse("untitled:empty.R")?,
        FileRevision::zero(),
        Some(String::new()),
        None,
    );
    Ok(file
        .imports(db)
        .iter()
        .filter_map(|layer| match layer {
            ImportLayer::Package(package) => Some(package.name(db).to_owned()),
            _ => None,
        })
        .collect())
}

fn digest(path: &Path) -> anyhow::Result<String> {
    if !path.symlink_metadata()?.is_file() {
        return Err(anyhow!("Not a regular file: {}", path.display()));
    }
    let file = fs::File::open(path).with_context(|| format!("Opening {}", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hash = Sha256::new();
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        hash.update(bytes);
        let count = bytes.len();
        reader.consume(count);
    }
    Ok(hex::encode(hash.finalize()))
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
