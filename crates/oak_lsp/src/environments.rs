//! Resolve each environment's R libraries on the `oak-env` pool.
//!
//! An environment is a workspace root, an environment directory inside one
//! (holding `.Rprofile` or `.Renviron`), or the default for files outside
//! every root. Workspace environments get their library paths from a fresh R
//! subprocess started in their directory. The default runs in an empty temporary
//! directory, unless the host supplies its own session's library paths through
//! [`EventContext::set_default_library_paths()`]. The `oak_scan` environment
//! writers maintain the merged [`LibraryRoots`](oak_db::LibraryRoots).
//!
//! [`EventContext::set_default_library_paths()`]: crate::handlers::EventContext::set_default_library_paths
//!
//! Like workspace scans and source fetches, resolution jobs hold no database
//! handle while doing I/O. The main loop submits them to
//! [`LspState::environment_pool`]. Each job runs R, or takes the host's paths,
//! and lists the packages in the resulting libraries.
//! [`CoreEvent::EnvironmentResolved`] returns the result to
//! [`EnvironmentScheduler::finish()`] for a main-loop database write.
//!
//! [`LspState::environment_pool`]: crate::main_loop::LspState::environment_pool
//!
//! Each workspace environment runs the R build its project pins (rig, rv or
//! renv), chosen by [`oak_r_versions`] from the installations on the machine.
//! The pin is the nearest one at or above the environment's directory, up to
//! its workspace root, so a nested environment without its own pin inherits
//! its parent's. Unpinned environments and the default run the server's R.
//! A successful run records its build with the libraries
//! ([`Environment::build()`]), and host-supplied default paths record the
//! server's R, so source and sidecar jobs for a library's packages can run
//! its home environment's build.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use aether_path::FilePath;
use aether_r_process::Profile;
use aether_r_process::RunOptions;
use aether_r_process::TimeoutError;
use anyhow::anyhow;
use anyhow::Context;
use camino::Utf8Path;
use oak_db::DbInputs;
use oak_db::Environment;
use oak_db::EnvironmentFailure;
use oak_db::EnvironmentFailureKind;
use oak_db::OakDatabase;
use oak_db::RBuild;
use oak_db::Root;
use oak_r_versions::find_pin;
#[cfg(any(test, feature = "testing"))]
use oak_r_versions::Installation;
use oak_r_versions::Installations;
use oak_r_versions::Pin;
use oak_r_versions::PinSpec;
use oak_r_versions::PinWarning;
use oak_r_versions::PIN_FILES;
use oak_scan::is_environment_sentinel;
use oak_scan::list_libraries;
use oak_scan::DbScan;
use oak_scan::LibraryListing;

use crate::io_pool::IoPool;
use crate::main_loop::CoreEvent;
use crate::main_loop::CoreSender;

/// Timeout passed to the R subprocess runner. A hung `.Rprofile` would
/// otherwise block the single `oak-env` thread and all queued resolutions.
pub(crate) const RESOLUTION_TIMEOUT: Duration = Duration::from_secs(30);

/// Paths relative to an environment directory. Changes can affect R startup
/// there, but these files do not discover new environment directories. Pin
/// files ([`PIN_FILES`]) are environment sentinels instead, see
/// [`environment_refresh_scope()`].
pub(crate) const ENVIRONMENT_REFRESH_PATHS: &[&str] = &[
    "renv/activate.R",
    "renv/settings.json",
    "rv/scripts/activate.R",
];

/// Writes the subprocess's `.libPaths()` to the file named by the first trailing
/// argument, one UTF-8 path per line.
///
/// Only this script creates the result file, after R startup finishes. If a
/// startup file quits R before the script runs, the missing result is a failure
/// rather than a resolved environment with no libraries.
const LIBRARY_PATHS_SCRIPT: &str = r#"local({
    result <- commandArgs(trailingOnly = TRUE)[[1L]]
    writeLines(enc2utf8(.libPaths()), result, useBytes = TRUE)
})
"#;

/// Number of trailing `stderr` lines kept in the error of a failed run. R
/// reports the error that stopped startup last, followed by "Execution
/// halted".
const STDERR_TAIL_LINES: usize = 5;

/// Resolves an environment's library paths and lists their installed packages.
/// Tests can replace the R subprocess through this interface.
pub trait EnvironmentResolver: Send + Sync {
    /// Return libraries in `.libPaths()` lookup order, each with its package
    /// listing. On failure, the scheduler stores the error message in
    /// [`Environment::failure()`] and logs it with the environment name.
    /// Errors whose chain contains [`TimeoutError`] are recorded as
    /// [`EnvironmentFailureKind::TimedOut`]. All other errors are recorded as
    /// [`EnvironmentFailureKind::Startup`].
    fn resolve(&self, request: &EnvironmentRequest) -> anyhow::Result<Vec<LibraryListing>>;
}

/// The R startup directory of one environment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EnvironmentRequest {
    /// Run from an empty temporary directory to avoid workspace startup files.
    /// R still honors user and site startup files and environment overrides.
    Default,
    Directory(PathBuf),
}

/// Resolves libraries through a fresh R subprocess with normal startup-file
/// discovery, then lists the packages in each reported library.
pub(crate) struct RProcessResolver {
    r: PathBuf,
}

impl RProcessResolver {
    pub(crate) fn new(r: PathBuf) -> Self {
        Self { r }
    }

    /// The temporary directory owns the script and result file, plus the
    /// default environment's working directory. It is removed after the paths
    /// are read, before package listing begins.
    fn library_paths(&self, request: &EnvironmentRequest) -> anyhow::Result<Vec<PathBuf>> {
        let job_dir = tempfile::tempdir()
            .map_err(|err| anyhow!("can't create a temporary directory: {err}"))?;

        let script = job_dir.path().join("library-paths.R");
        fs::write(&script, LIBRARY_PATHS_SCRIPT)
            .map_err(|err| anyhow!("can't write the R script: {err}"))?;

        let result = job_dir.path().join("library-paths.txt");
        let Some(result_arg) = result.to_str() else {
            return Err(anyhow!(
                "the temporary directory {path} isn't valid UTF-8",
                path = job_dir.path().display()
            ));
        };

        let working_dir = match request {
            // Spawning in a missing directory fails with the same error as a
            // missing R executable, so name the directory instead.
            EnvironmentRequest::Directory(dir) if !dir.is_dir() => {
                return Err(anyhow!(
                    "the directory {dir} doesn't exist",
                    dir = dir.display()
                ));
            },
            EnvironmentRequest::Directory(dir) => dir.clone(),
            EnvironmentRequest::Default => {
                let dir = job_dir.path().join("default");
                fs::create_dir(&dir)
                    .map_err(|err| anyhow!("can't create a temporary directory: {err}"))?;
                dir
            },
        };

        let options = RunOptions {
            profile: Profile::Startup,
            working_dir: Some(&working_dir),
            timeout: Some(RESOLUTION_TIMEOUT),
            args: &[result_arg],
            env: &[],
        };

        // A timeout is one of these errors, and its message names the limit.
        // Preserve `TimeoutError` in the error chain so `failure_from_error()`
        // can classify it after context is added.
        let output = aether_r_process::run_file(&self.r, &script, &options)
            .with_context(|| format!("can't run R at {r}", r = self.r.display()))?;

        if !output.status.success() {
            let status = match output.status.code() {
                Some(code) => format!("R exited with status {code}"),
                None => String::from("R was terminated"),
            };
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(match stderr_tail(&stderr) {
                Some(tail) => anyhow!("{status}:\n{tail}"),
                None => anyhow!("{status}"),
            });
        }

        let contents = match fs::read_to_string(&result) {
            Ok(contents) => contents,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(anyhow!(
                    "R exited before reporting its library paths, a startup file may have quit R"
                ));
            },
            Err(err) => {
                return Err(anyhow!("can't read the library paths R reported: {err}"));
            },
        };

        Ok(parse_library_paths(&contents))
    }
}

impl EnvironmentResolver for RProcessResolver {
    fn resolve(&self, request: &EnvironmentRequest) -> anyhow::Result<Vec<LibraryListing>> {
        let paths = self.library_paths(request)?;
        Ok(list_libraries(paths))
    }
}

/// Create the production database with its default environment unresolved,
/// distinguishing an environment with no successful run from one resolved to no
/// libraries. `EnvironmentScheduler::submit()` marks it pending when the run starts.
/// [`OakDatabase::new()`] instead starts with the default resolved to no libraries.
/// Tests and benchmarks can use that constructor without requiring R startup.
pub fn unresolved_database() -> OakDatabase {
    let mut db = OakDatabase::new();
    db.mark_default_environment_unresolved();
    db
}

fn parse_library_paths(contents: &str) -> Vec<PathBuf> {
    contents
        .lines()
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn stderr_tail(stderr: &str) -> Option<String> {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(STDERR_TAIL_LINES);
    Some(lines[start..].join("\n"))
}

/// Resolves every environment to the same library paths, listing packages from
/// disk on each run. The LSP harness uses this to preserve its configured
/// libraries through the production startup handshake without starting R.
#[cfg(any(test, feature = "testing"))]
pub(crate) struct FixedEnvironmentResolver {
    paths: Vec<PathBuf>,
}

#[cfg(any(test, feature = "testing"))]
impl FixedEnvironmentResolver {
    pub(crate) fn new(paths: Vec<PathBuf>) -> Self {
        Self { paths }
    }
}

#[cfg(any(test, feature = "testing"))]
impl EnvironmentResolver for FixedEnvironmentResolver {
    fn resolve(&self, _request: &EnvironmentRequest) -> anyhow::Result<Vec<LibraryListing>> {
        Ok(list_libraries(self.paths.clone()))
    }
}

/// Makes the resolver that runs one R executable.
type ResolverFactory = dyn Fn(&Path) -> Arc<dyn EnvironmentResolver> + Send + Sync;

/// The R builds environments can run, shared by the scheduler and its jobs.
struct RBuilds {
    /// The R the host gave the server, run by unpinned environments.
    server: RBuild,

    /// Discovered on the `oak-env` pool the first time an environment has a
    /// pin. Unpinned workspaces never pay for discovery, and its probe of the
    /// server's R (up to 10 s, when its home can't be derived) blocks neither
    /// server startup nor the main loop. Installations added after discovery
    /// are seen only after a server restart.
    installations: OnceLock<Installations>,

    make_resolver: Box<ResolverFactory>,
}

impl RBuilds {
    /// Reads the pin files, and may run discovery, so call it only from jobs.
    fn choose(&self, scope: Option<&PinScope>) -> ChosenBuild {
        let pin = scope.and_then(|scope| find_pin(&scope.dir, &scope.root));
        let Some(pin) = pin else {
            return ChosenBuild {
                r: self.server.clone(),
                pin: None,
                warnings: Vec::new(),
            };
        };

        let installations = self
            .installations
            .get_or_init(|| Installations::discover(self.server.executable()));
        let choice = installations.choose(Some(&pin));
        ChosenBuild {
            r: RBuild::new(choice.installation.executable()),
            pin: Some(pin.pin),
            warnings: choice.warnings,
        }
    }
}

/// Where a workspace environment's pin is searched, see [`find_pin()`].
#[derive(Debug)]
struct PinScope {
    dir: PathBuf,
    root: PathBuf,
}

/// The R build a job ran, and the pin problems found choosing it.
#[derive(Debug)]
pub(crate) struct ChosenBuild {
    r: RBuild,
    pin: Option<Pin>,
    warnings: Vec<PinWarning>,
}

#[derive(Debug)]
pub struct EnvironmentCompleted {
    pub(crate) environment: Environment,
    /// `None` when the job ran no R.
    pub(crate) build: Option<ChosenBuild>,
    pub(crate) result: Result<Vec<LibraryListing>, EnvironmentFailure>,
}

/// Pin warnings already shown for one environment. They are shown again
/// only once the environment's build or pinned version changes.
struct ShownWarnings {
    r: RBuild,
    pinned: Option<PinSpec>,
    warnings: HashSet<PinWarning>,
}

/// State of an environment's job. Environments without a job have no entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobState {
    Running,

    /// A request arrived before completion. Discard the result and run again
    /// because it may not reflect the edit that triggered the request.
    RunningWithRerunQueued,
}

/// The work one resolution job does on the `oak-env` pool.
enum Job {
    /// Choose the R build from the environment's pin, if `pin_scope` is set,
    /// then start that R through its resolver.
    Resolve {
        builds: Arc<RBuilds>,
        request: EnvironmentRequest,
        pin_scope: Option<PinScope>,
    },
    /// List host-supplied library paths.
    List(Vec<PathBuf>),
    /// Record a failure without I/O, when the job needs R and the scheduler
    /// has no R, or the environment's directory isn't a file path.
    Fail(EnvironmentFailure),
}

/// Controls R subprocesses for source fetching, sidecar jobs and library
/// resolution. Without an executable, these are disabled, but the host can
/// still supply library paths for the default environment.
#[derive(Clone, Debug)]
pub enum RExecutable {
    Found(PathBuf),
    /// No R executable was found. Resolution jobs that need R fail with
    /// [`EnvironmentFailureKind::NoRExecutable`], whose diagnostic advises
    /// installing R.
    NotFound,
    /// The host intentionally disables R subprocesses. Resolution jobs that
    /// need R fail with [`EnvironmentFailureKind::RDisabled`], without an
    /// environment failure diagnostic.
    Disabled,
}

impl RExecutable {
    pub fn path(&self) -> Option<&Path> {
        match self {
            RExecutable::Found(path) => Some(path),
            RExecutable::NotFound | RExecutable::Disabled => None,
        }
    }
}

/// Decides which environments to resolve and when, and applies results
/// through `oak_scan`'s environment writers.
///
/// At startup, the one-thread pool runs the default first, then workspace
/// roots in workspace order. Scans add nested environments as they discover
/// them. Submission order does not determine the merged library order, which
/// the writers derive from the live environment list.
///
/// For each live environment, `pending` must be set exactly when `jobs`
/// holds an entry. [`Self::submit()`] sets it, and the writer that applies
/// the result clears it. Every path that starts or drops a job must preserve
/// this invariant.
///
/// A host with its own R session can supply the default's library paths
/// with [`Self::set_host_default_paths()`]. From then on the default's jobs
/// list those paths instead of starting R.
pub struct EnvironmentScheduler {
    /// When R is unavailable, stores the failure returned by jobs that need R.
    /// Host-supplied paths still allow the default environment to resolve.
    /// No pin makes R available.
    builds: Result<Arc<RBuilds>, EnvironmentFailure>,

    /// Includes queued and running jobs, even for removed environments. Entries
    /// remain until completion so settlement waits for those jobs too.
    jobs: HashMap<Environment, JobState>,

    /// The default's library paths as the host last supplied them, in
    /// `.libPaths()` order.
    host_default_paths: Option<Vec<PathBuf>>,

    shown_warnings: HashMap<Environment, ShownWarnings>,

    /// Libraries listed by environments with different builds, with those
    /// builds sorted, already logged by [`Self::log_shared_libraries()`].
    logged_shared_libraries: HashSet<(Root, Vec<RBuild>)>,

    /// Whether applied results record their build ([`Environment::build()`]).
    /// Only [`Self::with_resolver()`] turns it off.
    records_builds: bool,
}

impl EnvironmentScheduler {
    /// Create a scheduler that resolves environments in fresh R subprocesses.
    /// Jobs that need R fail with [`EnvironmentFailureKind::NoRExecutable`]
    /// for [`RExecutable::NotFound`], or [`EnvironmentFailureKind::RDisabled`]
    /// for [`RExecutable::Disabled`]. Host-supplied default paths need no R.
    pub fn new(r_executable: RExecutable) -> Self {
        let builds = match r_executable {
            RExecutable::Found(server) => Ok(Arc::new(RBuilds {
                server: RBuild::new(server),
                installations: OnceLock::new(),
                make_resolver: Box::new(|r: &Path| {
                    Arc::new(RProcessResolver::new(r.to_path_buf())) as Arc<dyn EnvironmentResolver>
                }),
            })),
            RExecutable::NotFound => Err(EnvironmentFailure::new(
                EnvironmentFailureKind::NoRExecutable,
                "no R executable was found",
            )),
            RExecutable::Disabled => Err(EnvironmentFailure::new(
                EnvironmentFailureKind::RDisabled,
                "R is disabled",
            )),
        };
        Self::from_builds(builds)
    }

    /// Create a scheduler with a caller-supplied environment resolver, used
    /// for every environment. The only installation is a server R at `R`,
    /// so a pin never matches and falls back to it with a warning.
    ///
    /// Results record no build, as when the host has no R. Callers seed the
    /// database with libraries, which carry no build, and expect resolving
    /// the same libraries again to change nothing. Without a build, the
    /// production source and sidecar handlers start no R for these
    /// libraries' packages.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_resolver(resolver: Arc<dyn EnvironmentResolver>) -> Self {
        let server = Installation::fake("R", None, true);
        let installations = Installations::from_parts(server, Vec::new());
        Self {
            records_builds: false,
            ..Self::with_installations(installations, move |_r: &Path| Arc::clone(&resolver))
        }
    }

    /// Create a scheduler that chooses among `installations` instead of
    /// discovering them, and resolves through the resolver `make_resolver`
    /// returns for the chosen executable.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_installations(
        installations: Installations,
        make_resolver: impl Fn(&Path) -> Arc<dyn EnvironmentResolver> + Send + Sync + 'static,
    ) -> Self {
        Self::from_builds(Ok(Arc::new(RBuilds {
            server: RBuild::new(installations.server().executable()),
            installations: OnceLock::from(installations),
            make_resolver: Box::new(make_resolver),
        })))
    }

    fn from_builds(builds: Result<Arc<RBuilds>, EnvironmentFailure>) -> Self {
        Self {
            builds,
            jobs: HashMap::new(),
            host_default_paths: None,
            shown_warnings: HashMap::new(),
            logged_shared_libraries: HashSet::new(),
            records_builds: true,
        }
    }

    /// A host that supplied paths before `initialize` already scheduled the
    /// default's job.
    pub(crate) fn request_default(
        &mut self,
        db: &mut OakDatabase,
        pool: &IoPool,
        core_tx: &CoreSender,
    ) {
        if self.host_default_paths.is_some() {
            return;
        }
        let default = db.default_environment();
        self.request(db, [default], pool, core_tx);
    }

    /// Resolve the default environment to `paths` without starting R, and
    /// keep doing so for every later run of the default. Unchanged paths
    /// schedule nothing. A subprocess run still in flight is superseded
    /// through [`Self::request()`], so its result is never applied.
    pub(crate) fn set_host_default_paths(
        &mut self,
        db: &mut OakDatabase,
        paths: Vec<PathBuf>,
        pool: &IoPool,
        core_tx: &CoreSender,
    ) {
        if self.host_default_paths.as_ref() == Some(&paths) {
            return;
        }
        self.host_default_paths = Some(paths);
        let default = db.default_environment();
        self.request(db, [default], pool, core_tx);
    }

    /// Resolve newly added workspace environments. The writer removes
    /// environments whose directories are no longer wanted and evicts libraries
    /// that no remaining environment lists.
    pub(crate) fn reconcile(&mut self, db: &mut OakDatabase, pool: &IoPool, core_tx: &CoreSender) {
        let added = db.reconcile_environments();
        self.request(db, added, pool, core_tx);
    }

    /// Request one run per live workspace environment with a startup file
    /// or project activation/configuration file in the watcher batch, and
    /// per live workspace environment at or below a pin file in the batch.
    ///
    /// A pin file can change the build of nested environments that inherit
    /// it. Rerunning nested environments with their own pin is harmless: they
    /// choose the same build again.
    ///
    /// Directories without a live environment must first be discovered by a
    /// workspace scan, then added through [`Self::reconcile()`].
    pub(crate) fn rerun_for_watched_paths(
        &mut self,
        db: &mut OakDatabase,
        paths: &[FilePath],
        pool: &IoPool,
        core_tx: &CoreSender,
    ) {
        let scopes: Vec<RefreshScope> = paths
            .iter()
            .filter_map(|path| environment_refresh_scope(path.as_path()?))
            .collect();
        if scopes.is_empty() {
            return;
        }

        let environments: Vec<Environment> = db
            .workspace_environments()
            .environments(db)
            .iter()
            .copied()
            .filter(|environment| {
                environment
                    .dir(db)
                    .as_ref()
                    .and_then(|dir| dir.as_path())
                    .is_some_and(|dir| scopes.iter().any(|scope| scope.contains(dir)))
            })
            .collect();
        self.request(db, environments, pool, core_tx);
    }

    /// Coalesce requests while a job is queued or running. Discard that job
    /// result and submit one more run on completion, regardless of how many
    /// requests arrive in the meantime.
    fn request(
        &mut self,
        db: &mut OakDatabase,
        environments: impl IntoIterator<Item = Environment>,
        pool: &IoPool,
        core_tx: &CoreSender,
    ) {
        for environment in environments {
            match self.jobs.get_mut(&environment) {
                Some(state) => *state = JobState::RunningWithRerunQueued,
                None => self.submit(db, environment, pool, core_tx),
            }
        }
    }

    fn submit(
        &mut self,
        db: &mut OakDatabase,
        environment: Environment,
        pool: &IoPool,
        core_tx: &CoreSender,
    ) {
        let job = self.job(db, environment);

        self.jobs.insert(environment, JobState::Running);
        db.mark_environment_pending(environment);

        let on_abort = CoreEvent::EnvironmentResolved(EnvironmentCompleted {
            environment,
            build: None,
            result: Err(EnvironmentFailure::new(
                EnvironmentFailureKind::Startup,
                "the library resolution job stopped before reporting a result",
            )),
        });
        pool.submit_reporting(core_tx, on_abort, move || {
            let (build, result) = match job {
                Job::Resolve {
                    builds,
                    request,
                    pin_scope,
                } => {
                    let build = builds.choose(pin_scope.as_ref());
                    let resolver = (builds.make_resolver)(build.r.executable());
                    let result = resolver.resolve(&request).map_err(failure_from_error);
                    (Some(build), result)
                },
                Job::List(paths) => (None, Ok(list_libraries(paths))),
                Job::Fail(failure) => (None, Err(failure)),
            };
            CoreEvent::EnvironmentResolved(EnvironmentCompleted {
                environment,
                build,
                result,
            })
        });
    }

    fn job(&self, db: &OakDatabase, environment: Environment) -> Job {
        let request = match environment.dir(db) {
            None => match &self.host_default_paths {
                Some(paths) => return Job::List(paths.clone()),
                None => EnvironmentRequest::Default,
            },
            Some(dir) => match dir.as_path() {
                Some(path) => EnvironmentRequest::Directory(path.as_std_path().to_path_buf()),
                // A directory that isn't a file path fails through the job, so
                // the failure is recorded and explained like any other.
                None => {
                    return Job::Fail(EnvironmentFailure::new(
                        EnvironmentFailureKind::Startup,
                        format!("{dir} is not a file path"),
                    ));
                },
            },
        };
        match &self.builds {
            Ok(builds) => {
                let pin_scope = match &request {
                    EnvironmentRequest::Directory(dir) => Some(PinScope {
                        dir: dir.clone(),
                        root: workspace_root_of(db, environment).unwrap_or_else(|| dir.clone()),
                    }),
                    EnvironmentRequest::Default => None,
                };
                Job::Resolve {
                    builds: Arc::clone(builds),
                    request,
                    pin_scope,
                }
            },
            Err(failure) => Job::Fail(failure.clone()),
        }
    }

    /// Apply results only for live environments with no queued rerun. A removed
    /// environment gets no further run. A live environment with a queued rerun
    /// runs again without applying this result.
    ///
    /// A success replaces the environment's libraries. A failure records its
    /// error, preserving the libraries from its last successful run, if any.
    /// Applying either result also clears `pending`. A queued rerun applies
    /// no result, so `pending` stays set.
    ///
    /// Returns the pin warnings to show the user, which applying a result
    /// logs. See [`Self::new_pin_warnings()`] for when a warning is new.
    pub(crate) fn finish(
        &mut self,
        db: &mut OakDatabase,
        completed: EnvironmentCompleted,
        pool: &IoPool,
        core_tx: &CoreSender,
    ) -> Vec<String> {
        let EnvironmentCompleted {
            environment,
            build,
            result,
        } = completed;

        let state = self.jobs.remove(&environment);

        if !environment.is_live(db) {
            self.shown_warnings.remove(&environment);
            return Vec::new();
        }

        match state {
            Some(JobState::RunningWithRerunQueued) => {
                self.submit(db, environment, pool, core_tx);
                return Vec::new();
            },
            Some(JobState::Running) => {},
            None => log::warn!("Received an untracked environment resolution, applying it"),
        }

        let name = environment_name(db, environment);
        let warnings = match &build {
            Some(build) => self.new_pin_warnings(environment, build),
            None => Vec::new(),
        };
        for warning in &warnings {
            log::warn!("R version pin for {name}: {warning}");
        }

        match result {
            Ok(libraries) => {
                let paths: Vec<String> = libraries
                    .iter()
                    .map(|library| library.path.display().to_string())
                    .collect();
                let with_r = match &build {
                    Some(build) => format!(" with R at {}", build.r.executable().display()),
                    None => String::new(),
                };
                crate::log_info!(
                    "Resolved R libraries for {name}{with_r}: {paths}",
                    paths = paths.join(", ")
                );
                // Only host-supplied paths resolve without a chosen build.
                // They come from the host's session, which runs the server's R.
                let libraries_build = match build {
                    Some(build) => Some(build.r),
                    None => self.server_build(),
                }
                .filter(|_| self.records_builds);
                db.resolve_environment(environment, libraries, libraries_build);
                self.log_shared_libraries(db);
            },
            Err(failure) => {
                log::warn!(
                    "Can't resolve R libraries for {name}: {message}",
                    message = failure.message
                );
                db.record_environment_failure(environment, failure);
            },
        }

        warnings
    }

    /// The warnings of `build` not yet shown for `environment` with the same
    /// R build and pinned version. A change of either forgets what was shown,
    /// so the next warning for the environment is shown again.
    fn new_pin_warnings(&mut self, environment: Environment, build: &ChosenBuild) -> Vec<String> {
        let pinned = build.pin.as_ref().map(|pin| pin.spec.clone());
        let fresh = || ShownWarnings {
            r: build.r.clone(),
            pinned: pinned.clone(),
            warnings: HashSet::new(),
        };
        let shown = self.shown_warnings.entry(environment).or_insert_with(fresh);
        if shown.r != build.r || shown.pinned != pinned {
            *shown = fresh();
        }

        build
            .warnings
            .iter()
            .filter(|warning| shown.warnings.insert((*warning).clone()))
            .map(|warning| warning.to_string())
            .collect()
    }

    fn server_build(&self) -> Option<RBuild> {
        self.builds
            .as_ref()
            .ok()
            .map(|builds| builds.server.clone())
    }

    /// Log when environments with different R builds list the same library,
    /// once per library and set of builds. Its packages resolve imports and
    /// get facts for their home environment only, and their jobs run the
    /// home's build, so the other environments see that build's view.
    fn log_shared_libraries(&mut self, db: &OakDatabase) {
        let environments = db
            .workspace_environments()
            .environments(db)
            .iter()
            .copied()
            .chain([db.default_environment()]);

        let mut builds_by_root: HashMap<Root, Vec<RBuild>> = HashMap::new();
        for environment in environments {
            let Some(build) = environment.build(db) else {
                continue;
            };
            for &root in environment.status(db).library_roots() {
                let builds = builds_by_root.entry(root).or_default();
                if !builds.contains(build) {
                    builds.push(build.clone());
                }
            }
        }

        for (root, mut builds) in builds_by_root {
            if builds.len() < 2 {
                continue;
            }
            builds.sort();
            if !self.logged_shared_libraries.insert((root, builds.clone())) {
                continue;
            }
            let home = root.home_environment(db);
            let home_r = match home.build(db) {
                Some(build) => build.executable().display().to_string(),
                None => String::from("no R"),
            };
            let builds: Vec<String> = builds
                .iter()
                .map(|build| build.executable().display().to_string())
                .collect();
            crate::log_info!(
                "R library {path} is listed by environments running different R builds ({builds}). \
                 Its packages are analysed for {home}, and their jobs run R at {home_r}.",
                path = root.path(db),
                builds = builds.join(", "),
                home = environment_name(db, home),
            );
        }
    }

    /// Resolution jobs are tracked outside the analysis pool counters, so
    /// settlement must check them separately.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn has_pending(&self) -> bool {
        !self.jobs.is_empty()
    }
}

/// The environments a changed file can affect.
enum RefreshScope<'a> {
    /// The environment in this directory, whose R startup reads the file.
    Dir(&'a Utf8Path),
    /// Environments at or below this directory, whose pin the file can be.
    Tree(&'a Utf8Path),
}

impl RefreshScope<'_> {
    fn contains(&self, dir: &Utf8Path) -> bool {
        match self {
            RefreshScope::Dir(scope) => dir == *scope,
            RefreshScope::Tree(scope) => dir.starts_with(scope),
        }
    }
}

fn environment_refresh_scope(path: &Utf8Path) -> Option<RefreshScope<'_>> {
    let file_name = path.file_name()?;
    if PIN_FILES
        .iter()
        .any(|pin_file| pin_file.eq_ignore_ascii_case(file_name))
    {
        return path.parent().map(RefreshScope::Tree);
    }
    if is_environment_sentinel(file_name) {
        return path.parent().map(RefreshScope::Dir);
    }
    ENVIRONMENT_REFRESH_PATHS
        .iter()
        .find_map(|relative| {
            relative.rsplit('/').try_fold(path, |path, component| {
                if path.file_name()?.eq_ignore_ascii_case(component) {
                    path.parent()
                } else {
                    None
                }
            })
        })
        .map(RefreshScope::Dir)
}

/// The workspace root whose environment directories first list
/// `environment`'s directory, matching how environments are reconciled.
fn workspace_root_of(db: &OakDatabase, environment: Environment) -> Option<PathBuf> {
    let dir = environment.dir(db).as_ref()?;
    db.workspace_roots()
        .roots(db)
        .iter()
        .find(|root| root.path(db) == dir || root.environment_dirs(db).contains(dir))
        .and_then(|root| root.path(db).as_path())
        .map(|root| root.as_std_path().to_path_buf())
}

/// Inspect the error chain so resolver context does not hide `TimeoutError`.
fn failure_from_error(err: anyhow::Error) -> EnvironmentFailure {
    let kind = if err.chain().any(|cause| cause.is::<TimeoutError>()) {
        EnvironmentFailureKind::TimedOut
    } else {
        EnvironmentFailureKind::Startup
    };
    EnvironmentFailure::new(kind, format!("{err:#}"))
}

fn environment_name(db: &OakDatabase, environment: Environment) -> String {
    match environment.dir(db) {
        Some(dir) => dir.to_string(),
        None => String::from("the default environment"),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use aether_r_process::TimeoutError;
    use anyhow::anyhow;
    use anyhow::Context;
    use oak_db::EnvironmentFailure;
    use oak_db::EnvironmentFailureKind;

    use super::failure_from_error;
    use super::parse_library_paths;
    use super::stderr_tail;

    #[test]
    fn test_failure_from_error_detects_timeout_under_context() {
        let timeout = TimeoutError {
            timeout: Duration::from_secs(30),
        };
        let err = Err::<(), _>(anyhow::Error::from(timeout))
            .context("can't run R at /usr/bin/R")
            .unwrap_err();

        assert_eq!(
            failure_from_error(err),
            EnvironmentFailure::new(
                EnvironmentFailureKind::TimedOut,
                "can't run R at /usr/bin/R: R subprocess timed out after 30s"
            )
        );
        assert_eq!(
            failure_from_error(anyhow!("R exited with status 1")),
            EnvironmentFailure::new(EnvironmentFailureKind::Startup, "R exited with status 1")
        );
    }

    #[test]
    fn test_parse_library_paths_skips_empty_lines() {
        let paths = parse_library_paths("/lib/a\n\n/lib/b\r\n");
        assert_eq!(paths, vec![
            PathBuf::from("/lib/a"),
            PathBuf::from("/lib/b")
        ]);
    }

    #[test]
    fn test_stderr_tail_keeps_last_lines() {
        let stderr = "1\n2\n\n3\n4\n5\n6\n";
        assert_eq!(stderr_tail(stderr), Some(String::from("2\n3\n4\n5\n6")));
        assert_eq!(stderr_tail("\n  \n"), None);
    }
}
