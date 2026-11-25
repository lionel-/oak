//! Libraries available for semantic checks, the last resolution failure,
//! and whether resolution is pending.
//!
//! None of these readers is tracked. [`File::library_readiness()`] calls the
//! tracked [`File::environment()`] and then reads `Environment` inputs.
//!
//! Outside its writer, `pending` is read only by
//! [`Environment::libraries_pending()`] and [`libraries_pending()`]. A tracked
//! caller of either would re-execute on every scheduling write.
//! [`Environment::library_readiness()`] doesn't read `pending`, so its
//! callers, and queries such as [`File::semantic_index()`], keep their memos
//! across pending-only writes.

use crate::Environment;
use crate::EnvironmentFailure;
use crate::EnvironmentStatus;
use crate::File;
use crate::Root;
use crate::SourceDb;

/// An environment's available libraries and last failure. These facts are
/// independent: a rerun after a failure retains that failure and any
/// libraries from the last success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LibraryReadiness<'db> {
    /// The environment these facts describe, so callers that need its `dir()`
    /// read it from here.
    pub environment: Environment,
    /// The selected environment's library roots from its last successful
    /// resolution, in `.libPaths()` lookup order. They gate semantic checks:
    /// `None` means unresolved, so hosts run syntax-only checks. They do not
    /// limit package lookup, which searches the merged `LibraryRoots` of every
    /// environment (`SourceDb::package_by_name()`).
    /// `Some` permits semantic checks even when the slice is empty, as it is
    /// for a newly created default environment until the host resets it.
    /// A failed or pending rerun retains the roots from the last success.
    pub libraries: Option<&'db [Root]>,
    /// Failure from the last unsuccessful run, cleared on success or when
    /// the default environment is marked unresolved.
    pub failure: Option<&'db EnvironmentFailure>,
}

impl Environment {
    /// Return this environment's available libraries and last failure. For
    /// file requests, use [`File::library_readiness()`] to select the
    /// environment and [`File::reports_environment_failure()`] to report a
    /// shared notebook failure only once.
    pub fn library_readiness(self, db: &dyn SourceDb) -> LibraryReadiness<'_> {
        let libraries = match self.status(db) {
            EnvironmentStatus::Unresolved => None,
            EnvironmentStatus::Resolved(roots) => Some(roots.as_slice()),
        };
        LibraryReadiness {
            environment: self,
            libraries,
            failure: self.failure(db).as_ref(),
        }
    }

    /// Whether this environment has a resolution run queued or running, so
    /// its libraries, and the packages they hold, can still change.
    ///
    /// Untracked, like [`libraries_pending()`], and for the same reason kept
    /// out of tracked queries. Hosts deciding completeness use
    /// [`libraries_pending()`], which covers every environment.
    pub fn libraries_pending(self, db: &dyn SourceDb) -> bool {
        self.pending(db)
    }
}

impl File {
    /// The library readiness of this file's environment, selected by
    /// [`File::environment()`]. Notebook cells share their notebook's
    /// environment.
    pub fn library_readiness(self, db: &dyn SourceDb) -> LibraryReadiness<'_> {
        self.environment(db).library_readiness(db)
    }

    /// Whether to report an environment failure in this file, if one exists.
    /// Notebook cells share one environment, so only the first cell reports
    /// its failure. Other files each report their environment's failure.
    pub fn reports_environment_failure(self, db: &dyn SourceDb) -> bool {
        self.earlier_notebook_cells(db).is_empty()
    }
}

/// Whether the default environment or any workspace environment has a
/// resolution run queued or running.
///
/// Hosts mark completion answers incomplete while this is true, including
/// answers that do not use packages. The requesting file's environment alone
/// isn't enough, because a lookup can read packages listed by another
/// environment's libraries, for example through a package's imports and
/// re-exports.
///
/// This function is untracked. Keep it outside tracked queries, which would
/// otherwise depend on the `pending` fields it reads and could re-execute
/// when those fields change.
pub fn libraries_pending(db: &dyn SourceDb) -> bool {
    db.default_environment().libraries_pending(db) ||
        db.workspace_environments()
            .environments(db)
            .iter()
            .any(|environment| environment.libraries_pending(db))
}
