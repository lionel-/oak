//! Libraries available for semantic checks, the last resolution failure,
//! and whether resolution is pending.
//!
//! Neither readiness method is tracked. [`File::library_readiness()`] calls
//! the tracked [`File::environment()`] and then reads `Environment` inputs.
//!
//! `pending` is read only here, outside its writer. Queries that don't call
//! these methods, such as [`File::semantic_index()`], keep their memos when it
//! changes. A tracked query that calls them depends on `pending`, so every
//! scheduling write invalidates it.

use crate::Environment;
use crate::EnvironmentFailure;
use crate::EnvironmentStatus;
use crate::File;
use crate::Root;
use crate::SourceDb;

/// An environment's available libraries, last failure, and pending resolution.
/// These facts are independent. A rerun after a failure retains that failure
/// and any libraries from the last success while `pending` is set.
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
    /// Whether a run is queued or running, so the libraries, and the packages
    /// they hold, can still change.
    pub pending: bool,
}

impl Environment {
    /// Return this environment's available libraries, last failure, and
    /// pending state. For file requests, use [`File::library_readiness()`]
    /// to select the environment and [`File::reports_environment_failure()`]
    /// to report a shared notebook failure only once.
    pub fn library_readiness(self, db: &dyn SourceDb) -> LibraryReadiness<'_> {
        let libraries = match self.status(db) {
            EnvironmentStatus::Unresolved => None,
            EnvironmentStatus::Resolved(roots) => Some(roots.as_slice()),
        };
        LibraryReadiness {
            environment: self,
            libraries,
            failure: self.failure(db).as_ref(),
            pending: self.pending(db),
        }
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
