//! Package facts computed by a separate R process, without using the user's session.
//!
//! Batches request facts for library packages whose [`Package::facts_revision()`]
//! differs from their current `DESCRIPTION` revision, unless a request failed
//! at that revision. A change in a library's home environment or its ordered
//! library paths invalidates both outcomes. Jobs run independently of source
//! fetches in [`crate::sources`], regardless of
//! `oak.sourceFetching.enabled` or the outcome of a source fetch.
//! For installed `base`, they supply primitive stubs as generated files in
//! [`Package::files()`]. For installed packages with lazy data, they supply
//! the object names that `pkg::` lists through [`Package::lazy_data()`]. For
//! `base` and installed packages with `exportPattern()`, they supply the
//! export names in [`Package::export_names()`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use oak_db::Db;
use oak_db::Environment;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_scan::DbScan;
use oak_sidecar::export_names;
use oak_sidecar::lazy_data;
use oak_sidecar::primitives::PrimitivesCache;
use stdext::result::ResultExt;

use crate::install_cache::install_dir;
use crate::install_cache::InstallCache;
use crate::io_pool::IoPool;
use crate::main_loop::CoreEvent;
use crate::main_loop::CoreSender;

/// Compute package facts without owning a database handle.
///
/// Tests can supply facts without starting R or using the shared cache.
pub trait SidecarHandler: Send + Sync {
    fn handle(&self, request: &SidecarRequest) -> SidecarResponse;
}

/// Uses the local R to compute package facts. Primitive stubs are cached on
/// disk for [`Package::files()`]. Each `base` install ingests stubs from its
/// own [`InstallCache`] entry. Lazy data indexes for all packages in the
/// request are read in a single R process. Export names are read in a
/// separate R process per home environment, so each namespace and its
/// dependencies load using that environment's library order.
pub struct OakSidecarHandler {
    r: PathBuf,
    primitives: PrimitivesCache,

    /// If the install cache fails to open, omit primitive stubs. Lazy data
    /// reads do not need the cache.
    installs: Option<InstallCache>,
}

impl OakSidecarHandler {
    pub(crate) fn new(r: PathBuf) -> anyhow::Result<Self> {
        let primitives = PrimitivesCache::open(r.clone())?;
        let installs = InstallCache::open()
            .context("Can't open the install cache, primitive stubs are disabled")
            .log_err();
        Ok(Self {
            r,
            primitives,
            installs,
        })
    }

    /// Build the handler with every cache rooted under `root`, so tests don't
    /// touch the real on-disk cache.
    #[cfg(any(test, feature = "testing"))]
    pub fn new_in(root: &std::path::Path, r: PathBuf) -> anyhow::Result<Self> {
        let primitives = PrimitivesCache::open_in(root.join("primitives"), r.clone())?;
        let installs = InstallCache::open_in(root.join("install"))?;
        Ok(Self {
            r,
            primitives,
            installs: Some(installs),
        })
    }
}

impl SidecarHandler for OakSidecarHandler {
    fn handle(&self, request: &SidecarRequest) -> SidecarResponse {
        // Lazy data results omit packages that didn't request them.
        let mut lazy_data = self.lazy_data(request).into_iter();
        let export_names = self.export_names(request);

        let packages = request
            .packages
            .iter()
            .zip(export_names)
            .map(|(package, export_names)| {
                let lazy_data = match package.lazy_data {
                    Some(_) => lazy_data.next().flatten(),
                    None => None,
                };
                PackageFacts {
                    package: package.package,
                    primitive_stubs: self.primitive_stubs(package),
                    lazy_data,
                    export_names,
                }
            })
            .collect();

        SidecarResponse { packages }
    }
}

impl OakSidecarHandler {
    /// Find cached primitive stubs for `base`'s version and `Built:`,
    /// generating them with the local R if needed. Return the per-install
    /// directory, or `None` for packages other than `base`.
    fn primitive_stubs(&self, package: &SidecarPackage) -> Option<PathBuf> {
        let base = package.base.as_ref()?;
        let installs = self.installs.as_ref()?;
        let shared = match self.primitives.get(&base.version, &base.built) {
            Some(directory) => directory,
            None => self.primitives.insert(&base.version, &base.built)?,
        };
        installs.entry(&base.install_dir, &shared)
    }

    /// Returns one entry per requested `Rdata.rds`, in request order.
    /// If [`lazy_data::read_object_names()`] returns an error, every entry is
    /// `None`. An unreadable individual index gives `Some` with no names.
    fn lazy_data(&self, request: &SidecarRequest) -> Vec<Option<Vec<String>>> {
        let files: Vec<PathBuf> = request
            .packages
            .iter()
            .filter_map(|package| package.lazy_data.clone())
            .collect();

        match lazy_data::read_object_names(&self.r, &files) {
            Ok(names) => names.into_iter().map(Some).collect(),
            Err(err) => {
                log::error!("Failed to read lazy data names: {err:?}");
                vec![None; files.len()]
            },
        }
    }

    /// Returns one entry per package, in request order. A failed environment
    /// run leaves its packages' export names unknown and doesn't affect the
    /// other environments or facts.
    fn export_names(&self, request: &SidecarRequest) -> Vec<Option<Vec<String>>> {
        let mut results = vec![None; request.packages.len()];
        for batch in &request.export_batches {
            let names = match export_names::read_export_names_in(
                &self.r,
                &batch.library_paths,
                &batch.package_dirs,
            ) {
                Ok(names) => names,
                Err(err) => {
                    log::error!(
                        "Failed to read export names in {:?}: {err:?}",
                        batch.library_paths
                    );
                    continue;
                },
            };
            for (&index, names) in batch.package_indices.iter().zip(names) {
                results[index] = names;
            }
        }
        results
    }
}

#[derive(Debug, Clone)]
pub struct SidecarRequest {
    packages: Vec<SidecarPackage>,
    export_batches: Vec<ExportBatch>,
}

/// Namespaces share an R process only when their packages have the same home.
#[derive(Debug, Clone)]
struct ExportBatch {
    library_paths: Vec<PathBuf>,
    package_indices: Vec<usize>,
    package_dirs: Vec<PathBuf>,
}

/// An installed package with at least one fact to compute.
#[derive(Debug, Clone)]
pub struct SidecarPackage {
    package: Package,

    /// The `DESCRIPTION` revision the facts are requested for.
    description_revision: FileRevision,

    /// Invalidates requests even when the `DESCRIPTION` revision is unchanged.
    facts_generation: u64,

    /// The build fields that key the primitive-stub cache. `Some` only for
    /// `base`.
    base: Option<BaseBuild>,

    /// The package's `data/Rdata.rds`, which lists its lazy data objects.
    /// `Some` only when the file exists.
    lazy_data: Option<PathBuf>,

    /// The installed package directory whose namespace R loads to list its
    /// exports. `Some` only for `base` and packages whose `NAMESPACE` has
    /// `exportPattern()`. Other packages list their exports with `export()`.
    export_names: Option<PathBuf>,
}

/// The build fields select shared primitive stubs. The install directory
/// keeps the paths ingested by each `base` copy distinct.
#[derive(Debug, Clone)]
struct BaseBuild {
    version: String,
    built: String,
    install_dir: PathBuf,
}

#[derive(Debug)]
pub struct SidecarResponse {
    pub packages: Vec<PackageFacts>,
}

#[derive(Debug)]
pub struct PackageFacts {
    pub package: Package,

    /// Cached directory of primitive stubs. `None` for packages other than
    /// `base`, or when no stubs could be obtained.
    pub(crate) primitive_stubs: Option<PathBuf>,

    /// Lazy data object names, in any order. `None` if no index was requested
    /// or the batch read failed. An unreadable index gives `Some` with no names
    /// and counts as an answered lazy data request.
    pub lazy_data: Option<Vec<String>>,

    /// Export names, in any order. `None` if none were requested or they
    /// couldn't be read, which leaves [`Package::export_names()`] unknown.
    pub export_names: Option<Vec<String>>,
}

#[derive(Debug)]
pub struct SidecarCompleted {
    batch_id: u64,

    /// Retained so [`SidecarScheduler::finish()`] can reject stale requests
    /// and detect missing facts, even when there is no response.
    request: SidecarRequest,

    /// `None` when the job stopped before reporting a response.
    response: Option<SidecarResponse>,
}

/// Schedules sidecar batches and records their outcomes in the database.
///
/// [`Package::is_pending()`] reads ingested facts through
/// [`Package::facts_revision()`] and failures through
/// [`Package::facts_failed_revision()`]. Only the batch in flight is tracked
/// outside the database.
pub struct SidecarScheduler {
    handler: Option<Arc<dyn SidecarHandler>>,

    /// The ID of the one submitted batch, if any. Only its completion can
    /// clear the slot, even if a later batch requests the same packages.
    in_flight: Option<InFlight>,
    last_batch_id: u64,
}

struct InFlight {
    id: u64,
    revisions: HashMap<Package, (FileRevision, u64)>,
}

impl SidecarScheduler {
    /// With no `handler`, no batch ever runs.
    pub fn new(handler: Option<Arc<dyn SidecarHandler>>) -> Self {
        Self {
            handler,
            in_flight: None,
            last_batch_id: 0,
        }
    }

    /// The capability advertised as [`oak_db::PackageJobs::facts_may_be_computed()`].
    pub(crate) fn has_handler(&self) -> bool {
        self.handler.is_some()
    }

    /// Submit a batch on `pool` for library packages not covered by
    /// [`Package::facts_revision()`] and not failed at their current
    /// `DESCRIPTION` revision. Results arrive as [`CoreEvent::SidecarCompleted`]
    /// for [`Self::finish()`] to validate before ingestion.
    ///
    /// Includes packages shadowed by an earlier library in R's library search
    /// order. At most one batch runs at a time. Packages needing facts that
    /// appear or change during a batch wait for the next batch.
    ///
    /// Returns packages with no facts to request, even while a batch is in
    /// flight. The caller must record them as covered with empty facts so
    /// answers that depend on them can settle without waiting for R.
    /// With no handler, submits nothing and returns no packages.
    ///
    /// The job owns no database handle, so waiting for R cannot block a
    /// main-loop write that needs exclusive database access.
    #[must_use]
    pub(crate) fn schedule(
        &mut self,
        db: &dyn Db,
        pool: &IoPool,
        core_tx: &CoreSender,
    ) -> Vec<Package> {
        let Some(handler) = &self.handler else {
            return Vec::new();
        };

        let mut covered = Vec::new();
        let mut packages = Vec::new();

        for package in library_packages(db) {
            let description_revision = package.description_revision(db);

            if package.facts_revision(db) == Some(description_revision) ||
                package.facts_failed_revision(db) == Some(description_revision) ||
                self.in_flight.as_ref().is_some_and(|batch| {
                    batch.revisions.get(&package) ==
                        Some(&(description_revision, package.facts_generation(db)))
                })
            {
                continue;
            }

            let Some(sidecar_package) = SidecarPackage::from_package(db, package) else {
                covered.push(package);
                continue;
            };
            if self.in_flight.is_none() {
                packages.push(sidecar_package);
            }
        }

        if packages.is_empty() {
            return covered;
        }

        let handler = Arc::clone(handler);
        let request = SidecarRequest::new(db, packages);
        self.last_batch_id += 1;
        let batch_id = self.last_batch_id;
        self.in_flight = Some(InFlight {
            id: batch_id,
            revisions: request
                .packages
                .iter()
                .map(|package| {
                    (
                        package.package,
                        (package.description_revision, package.facts_generation),
                    )
                })
                .collect(),
        });

        // Without a response, `finish()` records every requested package as
        // failed at its requested revision.
        let on_abort = CoreEvent::SidecarCompleted(SidecarCompleted {
            batch_id,
            request: request.clone(),
            response: None,
        });

        pool.submit_reporting(core_tx, on_abort, move || {
            let response = handler.handle(&request);
            CoreEvent::SidecarCompleted(SidecarCompleted {
                batch_id,
                request,
                response: Some(response),
            })
        });

        covered
    }

    /// Return complete facts for packages still installed at the requested
    /// `DESCRIPTION` revision. The caller must ingest them and record
    /// [`Package::facts_revision()`] before scheduling again.
    ///
    /// Completions without a matching batch ID are ignored. Within that batch,
    /// drop requests for packages whose revision or facts generation changed,
    /// including removals and same-mtime reinstalls. The next batch can request
    /// them again if installed and still needing facts.
    ///
    /// If a requested primitive stub directory or lazy data list is missing,
    /// or nothing requested was answered, record failure at the requested
    /// revision as [`Package::facts_failed_revision()`] instead of returning
    /// partial facts. This also handles jobs that stop without a response.
    /// Missing export names alone don't fail a package that has other facts.
    /// See [`SidecarPackage::is_answered_by()`].
    #[must_use]
    pub(crate) fn finish(
        &mut self,
        db: &mut OakDatabase,
        completed: SidecarCompleted,
    ) -> Vec<PackageFacts> {
        let SidecarCompleted {
            batch_id,
            request,
            response,
        } = completed;
        if self.in_flight.as_ref().map(|batch| batch.id) != Some(batch_id) {
            return Vec::new();
        }
        self.in_flight = None;

        let mut facts: HashMap<Package, PackageFacts> = response
            .into_iter()
            .flat_map(|response| response.packages)
            .map(|facts| (facts.package, facts))
            .collect();

        let mut ingested = Vec::new();

        for requested in request.packages {
            let package = requested.package;
            let description_revision = requested.description_revision;

            if !package.is_installed(db) ||
                package.description_revision(db) != description_revision ||
                package.facts_generation(db) != requested.facts_generation
            {
                continue;
            }

            match facts
                .remove(&package)
                .filter(|facts| requested.is_answered_by(facts))
            {
                Some(facts) => ingested.push(facts),
                None => db.record_package_facts_failure(package, description_revision),
            }
        }

        ingested
    }

    /// Whether a batch is in flight. Test pumps must check this separately
    /// from analysis-pool counters, which do not include the sidecar job.
    pub fn has_pending(&self) -> bool {
        self.in_flight.is_some()
    }
}

/// Packages of every library root, in library search order.
fn library_packages(db: &dyn Db) -> impl Iterator<Item = Package> + '_ {
    db.library_roots()
        .roots(db)
        .iter()
        .flat_map(|root| root.packages(db).iter().copied())
        // A package that a deeper workspace root also holds is not installed
        // for analysis, and `SidecarScheduler::finish()` would drop its facts.
        // Selecting it anyway would submit it again after every completion.
        .filter(|package| package.is_installed(db))
}

impl SidecarRequest {
    fn new(db: &dyn Db, packages: Vec<SidecarPackage>) -> Self {
        let mut batches_by_home: HashMap<Environment, usize> = HashMap::new();
        let mut export_batches = Vec::new();
        for (index, package) in packages.iter().enumerate() {
            let Some(dir) = &package.export_names else {
                continue;
            };
            let home = package.package.environment(db);
            let batch_index = *batches_by_home.entry(home).or_insert_with(|| {
                let index = export_batches.len();
                let library_paths = home
                    .status(db)
                    .library_roots()
                    .iter()
                    .filter_map(|root| Some(root.path(db).as_path()?.as_std_path().to_path_buf()))
                    .collect();
                export_batches.push(ExportBatch {
                    library_paths,
                    package_indices: Vec::new(),
                    package_dirs: Vec::new(),
                });
                index
            });
            let batch = &mut export_batches[batch_index];
            batch.package_indices.push(index);
            batch.package_dirs.push(dir.clone());
        }
        Self {
            packages,
            export_batches,
        }
    }

    /// Request facts for every library package that has any to compute.
    #[cfg(any(test, feature = "testing"))]
    pub fn from_db(db: &dyn Db) -> Self {
        let packages = library_packages(db)
            .filter_map(|package| SidecarPackage::from_package(db, package))
            .collect();

        Self::new(db, packages)
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn packages(&self) -> &[SidecarPackage] {
        &self.packages
    }
}

impl SidecarPackage {
    /// Request primitive stubs for `base` when its cache-key fields are
    /// available, lazy data names when `data/Rdata.rds` exists, and export
    /// names for `base` and packages with `exportPattern()`. Returns `None`
    /// if none can be requested. Export eligibility comes from the library
    /// scan or in-memory metadata, without evaluating [`Package::namespace()`].
    fn from_package(db: &dyn Db, package: Package) -> Option<Self> {
        let is_base = package.name(db) == "base";

        let base = if is_base {
            BaseBuild::from_package(db, package).log_err()
        } else {
            None
        };

        let package_dir = package
            .description_path(db)
            .as_path()
            .and_then(|path| path.parent())
            .map(|directory| directory.as_std_path().to_path_buf());

        let lazy_data = package_dir
            .as_deref()
            .map(lazy_data::rdata_file)
            .filter(|file| file.is_file());

        let export_names =
            package_dir.filter(|_| is_base || package.has_installed_export_patterns(db));

        if base.is_none() && lazy_data.is_none() && export_names.is_none() {
            return None;
        }

        Some(Self {
            package,
            description_revision: package.description_revision(db),
            facts_generation: package.facts_generation(db),
            base,
            lazy_data,
            export_names,
        })
    }

    /// Primitive stubs and lazy data are required: if either was requested
    /// and is missing, the package fails. Export names are not, so a failed
    /// read leaves them unknown while the package's other facts are ingested.
    /// A package that requested only export names and got none fails, so
    /// [`Package::facts_failed_revision()`] records that nothing was ingested.
    fn is_answered_by(&self, facts: &PackageFacts) -> bool {
        let required = (self.base.is_none() || facts.primitive_stubs.is_some()) &&
            (self.lazy_data.is_none() || facts.lazy_data.is_some());
        let requests_only_export_names = self.base.is_none() && self.lazy_data.is_none();

        required && (!requests_only_export_names || facts.export_names.is_some())
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn package(&self) -> Package {
        self.package
    }

    #[cfg(test)]
    pub(crate) fn description_revision(&self) -> FileRevision {
        self.description_revision
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn has_primitives(&self) -> bool {
        self.base.is_some()
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn has_lazy_data(&self) -> bool {
        self.lazy_data.is_some()
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn lazy_data_file(&self) -> Option<&std::path::Path> {
        self.lazy_data.as_deref()
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn export_names_dir(&self) -> Option<&std::path::Path> {
        self.export_names.as_deref()
    }
}

impl BaseBuild {
    /// A missing version or `Built:` field is an error, because both fields
    /// are required for the primitive-stub cache key. A virtual `DESCRIPTION`
    /// also fails because it cannot identify an install directory.
    fn from_package(db: &dyn Db, package: Package) -> anyhow::Result<Self> {
        let name = package.name(db);

        let Some(version) = package.version(db).to_owned() else {
            return Err(anyhow::anyhow!(
                "Package {name} is missing a version to compute primitive stubs for."
            ));
        };

        let Some(built) = package.built(db) else {
            return Err(anyhow::anyhow!(
                "Package {name} is missing a `Built` field to compute primitive stubs for."
            ));
        };

        let install_dir = install_dir(db, package)?;

        Ok(Self {
            version,
            built,
            install_dir,
        })
    }
}
