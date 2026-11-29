mod environments;
mod eviction;
mod identity;
mod library;
mod notebook;
mod packages;
mod rd;
mod scheduler;
mod sources;
mod tidy;
mod watch;
mod workspace;

use std::fs;
use std::path::Path;

use oak_db::Package;
use oak_db::SourceDb;

/// The package named `name` as the default environment sees it, for tests
/// whose libraries come from `set_library_paths()` or that only use
/// workspace packages.
fn default_package(db: &dyn SourceDb, name: &str) -> Option<Package> {
    db.default_environment().package_by_name(db, name)
}

/// Callers skip their test when this returns `false`. The skip message is only
/// visible with `--no-capture`, because nextest hides output of passing tests.
fn is_case_insensitive(dir: &Path) -> bool {
    fs::write(dir.join("probe"), "").unwrap();
    let insensitive = dir.join("PROBE").exists();
    fs::remove_file(dir.join("probe")).unwrap();
    if !insensitive {
        eprintln!(
            "Skipping: {dir} is on a case-sensitive volume",
            dir = dir.display()
        );
    }
    insensitive
}

/// Callers skip their test unless an NFC name resolves to a file created with
/// its NFD spelling. This holds on macOS only, so the `is_same_file()` fallback
/// in `package_at()` has no coverage elsewhere. As in [`is_case_insensitive()`],
/// the skip message is only visible with `--no-capture`.
fn is_normalization_insensitive(dir: &Path) -> bool {
    fs::write(dir.join("probe-e\u{301}"), "").unwrap();
    let insensitive = dir.join("probe-\u{e9}").exists();
    fs::remove_file(dir.join("probe-e\u{301}")).unwrap();
    if !insensitive {
        eprintln!(
            "Skipping: {dir} is on a normalization-sensitive volume",
            dir = dir.display()
        );
    }
    insensitive
}
