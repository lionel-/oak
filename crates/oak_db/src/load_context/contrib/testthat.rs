use std::borrow::Cow;

use camino::Utf8Path;

use crate::file_imports::CollationView;
use crate::load_context::load_environment;
use crate::load_context::EnvironmentChain;
use crate::load_context::LoadContext;
use crate::load_context::LoadEnvironment;
use crate::load_context::LoadKind;
use crate::load_context::LoaderInfo;
use crate::load_context::SearchPathKind;
use crate::File;
use crate::Package;
use crate::SourceDb;

const LOADER: LoaderInfo = LoaderInfo {
    name: "testthat",
    loads: "`helper*.R` and `setup*.R` before your tests",
};

/// A `tests/testthat/` file. It runs with the package loaded and `testthat`
/// attached, after testthat has sourced the package's `helper*.R` and
/// `setup*.R` files into the test environment. Lookup includes the default
/// session search path for tests, but not for the package's `R/` files.
///
/// Support files form their own collation. An `Eager` view keeps only
/// source-order predecessors, while a `Deferred` view keeps every support file.
/// Every `R/` file remains visible because package loading finishes first.
pub(crate) fn load_context(
    db: &dyn SourceDb,
    file: File,
    view: CollationView,
) -> Option<LoadContext> {
    let package = file.package(db)?;
    if !is_testthat_file(file, package, db) {
        return None;
    }

    let mut support: Vec<File> = package
        .scripts(db)
        .iter()
        .copied()
        .filter(|script| is_testthat_support_file(*script, package, db))
        .collect();
    support.sort_by_cached_key(|script| testthat_support_key(*script, db));

    let mut environments = match support.iter().position(|script| *script == file) {
        Some(position) => EnvironmentChain(vec![load_environment(file, &support, view, position)]),
        None => {
            let mut chain = EnvironmentChain::own(file);
            chain.0.push(LoadEnvironment { files: support });
            chain
        },
    };

    // The test environment shadows the package namespace regardless of load
    // order. Within the namespace, reverse collation order gives later files
    // priority.
    environments.0.push(LoadEnvironment {
        files: package.files(db).to_vec(),
    });

    Some(LoadContext {
        kind: LoadKind::Namespace(package),
        environments,
        implicit_attaches: vec!["testthat"],
        search_path: SearchPathKind::Default,
        loader: Some(LOADER),
    })
}

/// True when `file` sits directly in its package's `tests/testthat/`, the
/// only directory testthat sources and runs files from. testthat lists that
/// directory without recursing, so files in nested directories, including a
/// fixture's own `.../tests/testthat/`, are ordinary package scripts.
///
/// [`FileLoadLayers`](crate::file_imports::FileLoadLayers) relies on this:
/// the files that load after a testthat file are its siblings, which share
/// its environment.
pub(crate) fn is_testthat_file(file: File, package: Package, db: &dyn SourceDb) -> bool {
    let Some(parent) = file.path(db).as_path().and_then(Utf8Path::parent) else {
        return false;
    };
    let description_path = package.description_path(db);
    let Some(package_dir) = description_path.as_path().and_then(Utf8Path::parent) else {
        return false;
    };
    parent == package_dir.join("tests").join("testthat")
}

/// `testthat` loads `helper*.R` and `setup*.R` before tests, so their bindings
/// are visible. Teardown files run afterward and are excluded.
fn is_testthat_support_file(file: File, package: Package, db: &dyn SourceDb) -> bool {
    if !is_testthat_file(file, package, db) {
        return false;
    }
    match file.path(db).file_name() {
        Some(name) => name.starts_with("helper") || name.starts_with("setup"),
        None => false,
    }
}

/// Byte-wise basename sort key keeps support-file precedence platform-stable.
fn testthat_support_key(file: File, db: &dyn SourceDb) -> Cow<'_, str> {
    file.path(db).file_name().unwrap_or_default()
}
