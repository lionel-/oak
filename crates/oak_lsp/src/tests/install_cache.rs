//! Verify that source and sidecar handlers give each installed copy its own
//! paths even when the copies share a content cache entry.
//!
//! The shared entries are seeded, so these tests cover reuse of an existing
//! entry. Populating a cold entry runs R or downloads from CRAN, which these
//! tests avoid.

use std::path::Path;
use std::path::PathBuf;

use oak_cache::short_hash;
use oak_cache::Cache;
use oak_db::Db;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_scan::DbScan;
use oak_scan::SuppliedFacts;

use super::sidecar_handler::install_package;
use crate::sidecar::OakSidecarHandler;
use crate::sidecar::SidecarHandler;
use crate::sidecar::SidecarRequest;
use crate::sources::OakSourceHandler;
use crate::sources::SourceHandler;
use crate::sources::SourceRequest;
use crate::sources::SourceResponse;

/// Give both installs the same version and `Built:` field so they can
/// share cached sources and, for `base`, primitive stubs.
fn two_installs(name: &str) -> (tempfile::TempDir, tempfile::TempDir, OakDatabase) {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    install_package(first.path(), name, 1_000, false);
    install_package(second.path(), name, 1_000, false);

    let mut db = OakDatabase::new();
    db.set_library_paths(&[first.path().to_path_buf(), second.path().to_path_buf()]);
    (first, second, db)
}

/// Collect matching packages in library order, without applying lookup precedence.
fn installs_of(db: &dyn Db, name: &str) -> Vec<Package> {
    db.library_roots()
        .roots(db)
        .iter()
        .flat_map(|root| root.packages(db).iter().copied())
        .filter(|package| package.name(db) == name)
        .collect()
}

fn shared_entry(root: &Path, key: &str, files: &[(&str, &str)]) -> PathBuf {
    let cache = Cache::open_in(root.to_path_buf()).unwrap();
    cache
        .insert(key, |dir| {
            for (name, contents) in files {
                std::fs::write(dir.join(name), contents)?;
            }
            Ok(true)
        })
        .unwrap()
        .unwrap()
}

fn file_paths(db: &dyn Db, package: Package) -> Vec<String> {
    package
        .files(db)
        .iter()
        .map(|file| file.path(db).to_string())
        .collect()
}

fn entries(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_dir())
        .count()
}

#[test]
fn test_source_handler_gives_each_install_its_own_sources() {
    let (_first, _second, mut db) = two_installs("pkg");
    let packages = installs_of(&db, "pkg");
    assert_eq!(packages.len(), 2);

    let cache = tempfile::tempdir().unwrap();
    let cran = cache.path().join("source").join("cran");
    let shared = shared_entry(&cran, "pkg_0.0.0", &[]);
    std::fs::create_dir(shared.join("R")).unwrap();
    std::fs::write(shared.join("R").join("fns.R"), "f <- function() 1\n").unwrap();

    let handler = OakSourceHandler::new_in(cache.path(), PathBuf::new()).unwrap();
    let directories: Vec<PathBuf> = packages
        .iter()
        .map(|package| {
            let request = SourceRequest::from_package(&db, package).unwrap();
            match handler.handle(&request) {
                SourceResponse::Success { directory, .. } => directory,
                response => panic!("Unexpected response {response:?}"),
            }
        })
        .collect();

    assert_ne!(directories[0], directories[1]);
    assert_eq!(entries(&cran), 1);

    for (package, directory) in packages.iter().zip(&directories) {
        db.set_package_sources(*package, directory);
    }

    let first = file_paths(&db, packages[0]);
    let second = file_paths(&db, packages[1]);
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_ne!(first, second);
}

#[test]
fn test_source_handler_answers_data_only_package_with_empty_entry() {
    let (_first, _second, mut db) = two_installs("pkg");
    let package = installs_of(&db, "pkg")[0];

    let cache = tempfile::tempdir().unwrap();
    shared_entry(&cache.path().join("source").join("cran"), "pkg_0.0.0", &[]);

    let handler = OakSourceHandler::new_in(cache.path(), PathBuf::new()).unwrap();
    let request = SourceRequest::from_package(&db, &package).unwrap();
    let SourceResponse::Success { directory, .. } = handler.handle(&request) else {
        panic!("Expected a successful response");
    };
    db.set_package_sources(package, &directory);

    assert!(package.files(&db).is_empty());
    assert_eq!(
        package.sources_revision(&db),
        Some(package.description_revision(&db))
    );
}

#[test]
fn test_sidecar_handler_gives_each_base_install_its_own_stubs() {
    let (_first, _second, mut db) = two_installs("base");
    let packages = installs_of(&db, "base");
    assert_eq!(packages.len(), 2);

    let cache = tempfile::tempdir().unwrap();
    let primitives_root = cache.path().join("primitives");
    let key = format!("0.0.0_{}", short_hash("dummy"));
    shared_entry(&primitives_root, &key, &[(
        "primitives.R",
        "sum <- function(..., na.rm = FALSE) NULL\n",
    )]);

    let handler = OakSidecarHandler::new_in(cache.path(), PathBuf::new()).unwrap();
    let response = handler.handle(&SidecarRequest::from_db(&db));

    let stubs: Vec<PathBuf> = packages
        .iter()
        .map(|package| {
            let facts = response
                .packages
                .iter()
                .find(|facts| facts.package == *package)
                .unwrap();
            facts.primitive_stubs.clone().unwrap()
        })
        .collect();

    assert_ne!(stubs[0], stubs[1]);
    assert_eq!(entries(&primitives_root), 1);

    for (package, directory) in packages.iter().zip(&stubs) {
        db.merge_package_facts(*package, SuppliedFacts {
            generated: Some(directory),
            ..Default::default()
        });
    }

    let first = file_paths(&db, packages[0]);
    let second = file_paths(&db, packages[1]);
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_ne!(first, second);
}
