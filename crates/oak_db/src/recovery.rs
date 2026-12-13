//! Records every Salsa cycle-recovery handler invoked during a test or fuzz run.
//!
//! Recovery handlers return ordinary fallback values, often an empty `Vec` that
//! a non-cycling query can also return. Tests therefore cannot tell from a
//! query result whether recovery happened. [`record()`] writes the handler and
//! its query key here, allowing tests to assert the handler Salsa chose.
//!
//! The log is process-global so calls from Salsa worker threads are recorded.
//! Nextest runs each test in its own process, so tests do not share this log.
//!
//! Test and fuzz builds record firings, with each firing's Salsa key and
//! revision (see `sites()`). Other builds compile `record()` as a no-op.

#[cfg(any(test, feature = "fuzz"))]
use std::ops::Range;
#[cfg(any(test, feature = "fuzz"))]
use std::sync::Mutex;
#[cfg(any(test, feature = "fuzz"))]
use std::sync::PoisonError;

#[cfg(any(test, feature = "fuzz"))]
use salsa::plumbing::AsId;

use crate::file_imports::CollationView;
#[cfg(any(test, feature = "fuzz"))]
use crate::test_path::path_name;
use crate::Db;
use crate::File;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::PackageProjection;

/// One variant per query that declares a `cycle_result` handler, carrying
/// that query's salsa key.
#[cfg_attr(not(any(test, feature = "fuzz")), allow(dead_code))]
pub(crate) enum Recovery<'db> {
    SemanticIndex(File),
    Exports(File),
    ExportWrites(File),
    ExportValues(File),
    AttachedPackages(File),
    AttachedPackagesAnywhere(File),
    InheritedLayers(File, CollationView),
    CrossFileLayers(File, CollationView),
    PackageResolve(Package, Name<'db>, NamespaceVisibility, PackageProjection),
    BaseBinds(Package, Name<'db>),
}

#[cfg(any(test, feature = "fuzz"))]
static FIRED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Parallel to `FIRED`: the Salsa key and revision of each firing, which the
/// semantic oracle matches against Salsa events.
#[cfg(any(test, feature = "fuzz"))]
static SITES: Mutex<Vec<Site>> = Mutex::new(Vec::new());

/// The recovered query's Salsa key and the revision the handler ran in.
#[cfg(any(test, feature = "fuzz"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Site {
    /// Reads like `DatabaseKeyIndex`'s `Debug` output with a database
    /// attached, such as `File::semantic_index_(Id(400))`. `None` when no
    /// active query matches the handler and the key is interned, see
    /// [`site()`]. The fuzz oracle never clears a keyless firing, so it
    /// quietly skips the rest of the scenario's comparisons (see `Fallbacks`
    /// in `fuzz/oracle/compare.rs`).
    pub(crate) key: Option<String>,
    /// Whether `key` came from `salsa::Backtrace` rather than from
    /// [`struct_key()`].
    pub(crate) from_stack: bool,
    pub(crate) revision: salsa::Revision,
}

#[cfg(any(test, feature = "fuzz"))]
pub(crate) fn record(db: &dyn Db, recovery: Recovery<'_>) {
    SITES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(site(db, &recovery));
    FIRED.lock().unwrap().push(render(db, recovery));
}

/// Handlers receive their key's `salsa::Id` but drop it, so this recovers the
/// key from the active query stack: the innermost frame of the handler's
/// query. Salsa calls a handler either when its query finishes as a cycle
/// participant or head, where that query is the innermost frame, or when a
/// nested query re-enters it. In the second case the innermost frame of the
/// same query can be another key on the cycle. That key fires its own handler
/// when it finishes in the same revision, and the re-entered key fires again
/// when it finishes as the cycle head, so the attribution names no key that
/// would not be named anyway.
///
/// A re-entered key has no frame when Salsa holds it to verify an old memo
/// rather than to execute it, since verification pushes no active query. For
/// a query keyed by its `File` alone, the key's id is the file's, so
/// [`struct_key()`] names it. A query with more arguments interns them into a
/// key that cannot be rebuilt here, and its firing stays keyless.
///
/// `salsa::Backtrace`'s `Display` output is the only public view of the
/// stack. Its frame lines read `   0: File::semantic_index_(Id(400))`,
/// innermost first, between indented `at` and `cycle heads:` lines.
#[cfg(any(test, feature = "fuzz"))]
fn site(db: &dyn Db, recovery: &Recovery<'_>) -> Site {
    let ingredient = ingredient(recovery);
    let stack_key = salsa::Backtrace::capture().and_then(|backtrace| {
        backtrace.to_string().lines().find_map(|line| {
            let (index, frame) = line.trim_start().split_once(": ")?;
            if !index.chars().all(|char| char.is_ascii_digit()) {
                return None;
            }
            let (name, _) = frame.split_once('(')?;
            (name == ingredient).then(|| frame.to_string())
        })
    });
    let from_stack = stack_key.is_some();
    Site {
        key: stack_key.or_else(|| struct_key(recovery)),
        from_stack,
        revision: salsa::plumbing::current_revision(db),
    }
}

/// The key of a query keyed by one `File`, formatted like
/// `DatabaseKeyIndex`'s `Debug` output, or `None` for an interned key.
#[cfg(any(test, feature = "fuzz"))]
fn struct_key(recovery: &Recovery<'_>) -> Option<String> {
    let file = match recovery {
        Recovery::SemanticIndex(file) |
        Recovery::Exports(file) |
        Recovery::ExportWrites(file) |
        Recovery::ExportValues(file) |
        Recovery::AttachedPackages(file) |
        Recovery::AttachedPackagesAnywhere(file) => *file,
        Recovery::InheritedLayers(..) |
        Recovery::CrossFileLayers(..) |
        Recovery::PackageResolve(..) |
        Recovery::BaseBinds(..) => return None,
    };
    Some(format!("{}({:?})", ingredient(recovery), file.as_id()))
}

/// The Salsa debug name of each handler's query: the tracked function's name,
/// qualified by its type for a method.
#[cfg(any(test, feature = "fuzz"))]
pub(crate) fn ingredient(recovery: &Recovery<'_>) -> &'static str {
    match recovery {
        Recovery::SemanticIndex(_) => "File::semantic_index_",
        Recovery::Exports(_) => "File::exports_",
        Recovery::ExportWrites(_) => "File::export_writes_",
        Recovery::ExportValues(_) => "File::export_values_",
        Recovery::AttachedPackages(_) => "File::attached_packages_",
        Recovery::AttachedPackagesAnywhere(_) => "File::attached_packages_anywhere_",
        Recovery::InheritedLayers(..) => "File::inherited_layers_",
        Recovery::CrossFileLayers(..) => "File::cross_file_layers_",
        Recovery::PackageResolve(..) => "Package::resolve_projected_binding_",
        Recovery::BaseBinds(..) => "base_binds",
    }
}

#[cfg(not(any(test, feature = "fuzz")))]
pub(crate) fn record(_db: &dyn Db, _recovery: Recovery<'_>) {}

/// Clear before each probe. Salsa memoizes a cycle result, so a warm database
/// does not invoke its handler again. Without a reset, an earlier probe's entry
/// would look like recovery from this probe.
#[cfg(any(test, feature = "fuzz"))]
pub(crate) fn reset() {
    SITES.lock().unwrap_or_else(PoisonError::into_inner).clear();
    FIRED.lock().unwrap().clear();
}

/// Keys and revisions of the firings at `range` of [`fired()`].
#[cfg(any(test, feature = "fuzz"))]
pub(crate) fn sites(range: Range<usize>) -> Vec<Site> {
    SITES.lock().unwrap_or_else(PoisonError::into_inner)[range].to_vec()
}

/// Recorded firings, in the order salsa consulted them.
#[cfg(any(test, feature = "fuzz"))]
pub(crate) fn fired() -> Vec<String> {
    FIRED.lock().unwrap().clone()
}

#[cfg(any(test, feature = "fuzz"))]
pub(crate) fn render(db: &dyn Db, recovery: Recovery<'_>) -> String {
    match recovery {
        Recovery::SemanticIndex(file) => format!("semantic_index({})", path_name(file.path(db))),
        Recovery::Exports(file) => format!("exports({})", path_name(file.path(db))),
        Recovery::ExportWrites(file) => {
            format!("export_writes({})", path_name(file.path(db)))
        },
        Recovery::ExportValues(file) => {
            format!("export_values({})", path_name(file.path(db)))
        },
        Recovery::AttachedPackages(file) => {
            format!("attached_packages({})", path_name(file.path(db)))
        },
        Recovery::AttachedPackagesAnywhere(file) => {
            format!("attached_packages_anywhere({})", path_name(file.path(db)))
        },
        Recovery::InheritedLayers(file, view) => {
            format!("inherited_layers({}, {view:?})", path_name(file.path(db)))
        },
        Recovery::CrossFileLayers(file, view) => {
            format!("cross_file_layers({}, {view:?})", path_name(file.path(db)))
        },
        Recovery::PackageResolve(package, name, visibility, projection) => {
            let package = package.name(db);
            let name = name.text(db);
            match projection {
                PackageProjection::All => {
                    format!("Package::resolve({package}, {name}, {visibility:?})")
                },
                _ => format!(
                    "Package::resolve_projected_binding[{projection:?}]({package}, {name}, {visibility:?})"
                ),
            }
        },
        Recovery::BaseBinds(package, name) => {
            format!(
                "base_binds({}, {})",
                package.name(db),
                name.text(db).as_str()
            )
        },
    }
}
