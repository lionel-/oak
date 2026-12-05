//! Package facts computed by a separate R process, without using the user's session.
//!
//! Batches request facts for library packages whose [`Package::facts_revision()`]
//! differs from their current `DESCRIPTION` revision, unless a request failed
//! at that revision. Every [`FactChange`](oak_db::FactChange) the scanner
//! observes resets both outcomes, including a change in a library's home
//! environment, its ordered library paths or its R build. A batch then
//! requests install facts only when they are not stored, and context facts
//! whenever eligible ([`SidecarFact::needs_request()`]). Jobs run independently of source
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
use oak_db::RBuild;
use oak_db::SidecarFact;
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

/// Runs R to compute package facts, each package's with its home build
/// ([`SidecarPackage::build()`]). Primitive stubs are cached on disk for
/// [`Package::files()`]. Each `base` install ingests stubs from its own
/// [`InstallCache`] entry. Lazy data indexes are read in one R process per
/// build. Export names are read in a separate R process per home environment,
/// so each namespace and its dependencies load using that environment's
/// library order.
///
/// Packages without a build get only cached stubs: no R runs for them, and
/// their other requested facts stay unanswered.
pub struct OakSidecarHandler {
    primitives: PrimitivesCache,

    /// If the install cache fails to open, omit primitive stubs. Lazy data
    /// reads do not need the cache.
    installs: Option<InstallCache>,
}

impl OakSidecarHandler {
    pub(crate) fn new() -> anyhow::Result<Self> {
        let primitives = PrimitivesCache::open()?;
        let installs = InstallCache::open()
            .context("Can't open the install cache, primitive stubs are disabled")
            .log_err();
        Ok(Self {
            primitives,
            installs,
        })
    }

    /// Build the handler with every cache rooted under `root`, so tests don't
    /// touch the real on-disk cache.
    #[cfg(any(test, feature = "testing"))]
    pub fn new_in(root: &std::path::Path) -> anyhow::Result<Self> {
        let primitives = PrimitivesCache::open_in(root.join("primitives"))?;
        let installs = InstallCache::open_in(root.join("install"))?;
        Ok(Self {
            primitives,
            installs: Some(installs),
        })
    }
}

impl SidecarHandler for OakSidecarHandler {
    fn handle(&self, request: &SidecarRequest) -> SidecarResponse {
        let lazy_data = self.lazy_data(request);
        let export_names = self.export_names(request);

        let packages = request
            .packages
            .iter()
            .zip(lazy_data)
            .zip(export_names)
            .map(|((package, lazy_data), export_names)| PackageFacts {
                package: package.package,
                primitive_stubs: self.primitive_stubs(package),
                lazy_data,
                export_names,
            })
            .collect();

        SidecarResponse { packages }
    }
}

impl OakSidecarHandler {
    /// Find cached primitive stubs for `base`'s version and `Built:`,
    /// generating them with the package's build if needed. Return the
    /// per-install directory, or `None` if this batch doesn't request stubs
    /// for `package` or none could be obtained. Only `base` can request them,
    /// and an exports-only refresh of `base` doesn't.
    fn primitive_stubs(&self, package: &SidecarPackage) -> Option<PathBuf> {
        let base = package.base.as_ref()?;
        let installs = self.installs.as_ref()?;
        let shared = match self.primitives.get(&base.version, &base.built) {
            Some(directory) => directory,
            None => {
                let r = package.build.as_ref()?.executable();
                self.primitives.insert(r, &base.version, &base.built)?
            },
        };
        installs.entry(&base.install_dir, &shared)
    }

    /// Returns one entry per package, in request order. A failed run leaves
    /// the lazy data names of its build's packages unknown and doesn't affect
    /// the other builds or facts. An unreadable individual index gives `None`
    /// for that package.
    fn lazy_data(&self, request: &SidecarRequest) -> Vec<Option<Vec<String>>> {
        let mut results = vec![None; request.packages.len()];
        for batch in &request.lazy_data_batches {
            let Some(build) = &batch.build else {
                continue;
            };
            let names = match lazy_data::read_object_names(build.executable(), &batch.files) {
                Ok(names) => names,
                Err(err) => {
                    log::error!(
                        "Failed to read lazy data names with R at {}: {err:?}",
                        build.executable().display()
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

    /// Returns one entry per package, in request order. A failed environment
    /// run leaves its packages' export names unknown and doesn't affect the
    /// other environments or facts.
    fn export_names(&self, request: &SidecarRequest) -> Vec<Option<Vec<String>>> {
        let mut results = vec![None; request.packages.len()];
        for batch in &request.export_batches {
            let Some(build) = &batch.build else {
                continue;
            };
            let names = match export_names::read_export_names_in(
                build.executable(),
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
    lazy_data_batches: Vec<LazyDataBatch>,
    export_batches: Vec<ExportBatch>,
}

/// Lazy data indexes share an R process when their packages have the same
/// home build.
#[derive(Debug, Clone)]
struct LazyDataBatch {
    build: Option<RBuild>,
    package_indices: Vec<usize>,
    files: Vec<PathBuf>,
}

/// Namespaces share an R process only when their packages have the same home,
/// and so the same build.
#[derive(Debug, Clone)]
struct ExportBatch {
    build: Option<RBuild>,
    library_paths: Vec<PathBuf>,
    package_indices: Vec<usize>,
    package_dirs: Vec<PathBuf>,
}

/// An installed package with at least one fact this batch requests. Each
/// field below is `Some` only when the fact is requested, which needs both
/// eligibility and [`SidecarFact::needs_request()`].
#[derive(Debug, Clone)]
pub struct SidecarPackage {
    package: Package,

    /// The `DESCRIPTION` revision the facts are requested for.
    description_revision: FileRevision,

    /// Invalidates requests even when the `DESCRIPTION` revision is unchanged.
    facts_generation: u64,

    /// The home build ([`Package::r_build()`]) when the batch was dispatched,
    /// which computes the package's facts. [`SidecarScheduler::finish()`]
    /// drops facts computed for a build the package's home no longer has.
    build: Option<RBuild>,

    /// The build fields that key the primitive-stub cache, when this batch
    /// requests `base`'s stubs. `None` for other packages, and for `base`
    /// when its stubs are stored or its build fields can't be read.
    base: Option<BaseBuild>,

    /// The package's `data/Rdata.rds`, which lists its lazy data objects,
    /// when this batch requests its names. The library scan reports an
    /// index when the file exists or when its existence check fails, so the
    /// file may still be unreadable.
    lazy_data: Option<PathBuf>,

    /// The installed package directory whose namespace R loads to list its
    /// exports, when this batch requests them. Only `base` and packages whose
    /// `NAMESPACE` has `exportPattern()` are eligible. Other packages list
    /// their exports with `export()`.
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

    /// Cached directory of primitive stubs. `None` if this batch didn't
    /// request stubs for the package, which includes an exports-only refresh
    /// of `base`, or if they were requested and no stubs could be obtained.
    pub(crate) primitive_stubs: Option<PathBuf>,

    /// Lazy data object names, in any order. `None` if this batch didn't
    /// request them, or if they were requested and the read failed, for
    /// instance because the index the scan reported is unreadable. Only a
    /// successful read can give `Some([])`.
    pub lazy_data: Option<Vec<String>>,

    /// Export names, in any order. `None` if this batch didn't request them,
    /// or if they were requested and couldn't be read. Either way
    /// [`Package::export_names()`] is left unknown.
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
    /// flight. The caller must merge `SuppliedFacts::default()` to record
    /// coverage without waiting for R. This keeps stored install facts and
    /// makes export names unknown, so dependent answers can settle.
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

        // Without a response, `finish()` records each requested package that
        // is still current (installed, same revision and generation) as failed
        // at its requested revision.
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

    /// Return successful requested facts for packages still installed at the
    /// requested `DESCRIPTION` revision. Before scheduling again, the caller
    /// must apply them with `merge_package_facts()` to record
    /// [`Package::facts_revision()`].
    ///
    /// Completions without a matching batch ID are ignored. Within that batch,
    /// drop requests for packages whose revision, facts generation or home
    /// build changed, including removals and same-mtime reinstalls. The next
    /// batch can request them again if installed and still needing facts.
    /// A home build change also advances the facts generation through
    /// context invalidation, but the build check doesn't rely on that.
    ///
    /// If no requested fact succeeded, record
    /// [`Package::facts_failed_revision()`] instead. This includes jobs that
    /// stop without a response. See [`SidecarPackage::answer()`].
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
                package.facts_generation(db) != requested.facts_generation ||
                package.r_build(db) != requested.build.as_ref()
            {
                continue;
            }

            let answer = facts
                .remove(&package)
                .and_then(|facts| requested.answer(&*db, facts));
            match answer {
                Some(answer) => ingested.push(answer),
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
        Self {
            lazy_data_batches: lazy_data_batches(&packages),
            export_batches: export_batches(db, &packages),
            packages,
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

/// Group the requested lazy data indexes by the build that reads them.
fn lazy_data_batches(packages: &[SidecarPackage]) -> Vec<LazyDataBatch> {
    let mut batches_by_build: HashMap<Option<&RBuild>, usize> = HashMap::new();
    let mut batches = Vec::new();
    for (index, package) in packages.iter().enumerate() {
        let Some(file) = &package.lazy_data else {
            continue;
        };
        let batch_index = *batches_by_build
            .entry(package.build.as_ref())
            .or_insert_with(|| {
                batches.push(LazyDataBatch {
                    build: package.build.clone(),
                    package_indices: Vec::new(),
                    files: Vec::new(),
                });
                batches.len() - 1
            });
        let batch = &mut batches[batch_index];
        batch.package_indices.push(index);
        batch.files.push(file.clone());
    }
    batches
}

/// Group the requested namespaces by home environment, which loads them with
/// its ordered libraries and its build.
fn export_batches(db: &dyn Db, packages: &[SidecarPackage]) -> Vec<ExportBatch> {
    let mut batches_by_home: HashMap<Environment, usize> = HashMap::new();
    let mut batches = Vec::new();
    for (index, package) in packages.iter().enumerate() {
        let Some(dir) = &package.export_names else {
            continue;
        };
        let home = package.package.environment(db);
        let batch_index = *batches_by_home.entry(home).or_insert_with(|| {
            let library_paths = home
                .status(db)
                .library_roots()
                .iter()
                .filter_map(|root| Some(root.path(db).as_path()?.as_std_path().to_path_buf()))
                .collect();
            batches.push(ExportBatch {
                build: package.build.clone(),
                library_paths,
                package_indices: Vec::new(),
                package_dirs: Vec::new(),
            });
            batches.len() - 1
        });
        let batch = &mut batches[batch_index];
        batch.package_indices.push(index);
        batch.package_dirs.push(dir.clone());
    }
    batches
}

impl SidecarPackage {
    /// Request primitive stubs for `base` when its cache-key fields are
    /// available, lazy data names when the library scan recorded a lazy-data
    /// index (it also records one when it can't check), and export
    /// names for `base` and packages with `exportPattern()`. Returns `None`
    /// if none can be requested. Export eligibility comes from the library
    /// scan or in-memory metadata, without evaluating [`Package::namespace()`].
    ///
    /// Request an eligible fact only if [`SidecarFact::needs_request()`].
    /// Stored install facts need no request under the install-fact invariant
    /// on [`Package`].
    ///
    /// Request nothing for a package the scanner last observed as a workspace
    /// package ([`Package::is_observed_install()`] is false). A workspace can
    /// adopt a package before a library root drops it. This guard prevents
    /// sidecar answers from attaching installed stubs and facts to the source
    /// checkout, even when `base`'s name or patterns in `namespace_override`
    /// would otherwise make it eligible.
    fn from_package(db: &dyn Db, package: Package) -> Option<Self> {
        if !package.is_observed_install(db) {
            return None;
        }

        let is_base = package.name(db) == "base";
        let package_dir = package
            .description_path(db)
            .as_path()
            .and_then(|path| path.parent())
            .map(|directory| directory.as_std_path().to_path_buf());

        let mut base = None;
        let mut lazy_data = None;
        let mut export_names = None;

        for fact in SidecarFact::ALL {
            if !fact.needs_request(db, package) {
                continue;
            }
            match fact {
                SidecarFact::PrimitiveStubs => {
                    if is_base {
                        base = BaseBuild::from_package(db, package).log_err();
                    }
                },
                SidecarFact::LazyData => {
                    lazy_data = package_dir
                        .as_deref()
                        .filter(|_| package.has_lazy_data_index(db))
                        .map(lazy_data::rdata_file);
                },
                SidecarFact::ExportNames => {
                    export_names = package_dir
                        .clone()
                        .filter(|_| is_base || package.has_installed_export_patterns(db));
                },
            }
        }

        if base.is_none() && lazy_data.is_none() && export_names.is_none() {
            return None;
        }

        Some(Self {
            package,
            description_revision: package.description_revision(db),
            facts_generation: package.facts_generation(db),
            build: package.r_build(db).cloned(),
            base,
            lazy_data,
            export_names,
        })
    }

    /// Keep only successful requested facts. One success counts, including an
    /// empty lazy data or export list. If none succeeded, return `None` so
    /// [`SidecarScheduler::finish()`] records a failure.
    ///
    /// Warn and discard unrequested facts. Accepting them could overwrite a
    /// retained install fact or count a request as answered when none of its
    /// requested reads succeeded.
    fn answer(self, db: &dyn Db, facts: PackageFacts) -> Option<PackageFacts> {
        let SidecarPackage {
            package,
            description_revision: _,
            facts_generation: _,
            build: _,
            base,
            lazy_data,
            export_names,
        } = self;
        let PackageFacts {
            package: _,
            primitive_stubs: answered_stubs,
            lazy_data: answered_lazy_data,
            export_names: answered_export_names,
        } = facts;

        let primitive_stubs = requested_answer(
            db,
            package,
            SidecarFact::PrimitiveStubs,
            base.is_some(),
            answered_stubs,
        );
        let lazy_data = requested_answer(
            db,
            package,
            SidecarFact::LazyData,
            lazy_data.is_some(),
            answered_lazy_data,
        );
        let export_names = requested_answer(
            db,
            package,
            SidecarFact::ExportNames,
            export_names.is_some(),
            answered_export_names,
        );

        if primitive_stubs.is_none() && lazy_data.is_none() && export_names.is_none() {
            return None;
        }

        Some(PackageFacts {
            package,
            primitive_stubs,
            lazy_data,
            export_names,
        })
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn package(&self) -> Package {
        self.package
    }

    #[cfg(test)]
    pub(crate) fn description_revision(&self) -> FileRevision {
        self.description_revision
    }

    pub fn build(&self) -> Option<&RBuild> {
        self.build.as_ref()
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

fn requested_answer<T>(
    db: &dyn Db,
    package: Package,
    fact: SidecarFact,
    is_requested: bool,
    answered: Option<T>,
) -> Option<T> {
    if is_requested {
        return answered;
    }
    if answered.is_some() {
        let name = package.name(db);
        log::warn!("Ignoring unrequested sidecar fact {fact:?} for package {name}");
    }
    None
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
