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
//! Workspace environments use [`oak_r_versions`] to choose an installed R
//! from a rig, rv or renv pin. Pin files don't identify environment
//! directories: a directory with a lock file but no startup file belongs to
//! its enclosing environment. The pin comes from the nearest directory, at or
//! above the environment's, up to the workspace root, whose pin files yield
//! one. A nested environment without a usable pin inherits its parent's pin.
//! Without a pin or a matching installation, resolution falls back to the
//! server's R. The default also uses the server's R.
//!
//! Pin warnings are shown once per distinct [`PinWarning`], however many
//! environments produce it, see [`EnvironmentScheduler::finish()`].
//!
//! A successful run records its build with the libraries
//! ([`Environment::build()`]). Host-supplied default paths record the server's
//! R, if available. Source and sidecar jobs use a library's home environment's
//! build when they need R.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use aether_path::FilePath;
use aether_r_process::Profile;
use aether_r_process::ResultFile;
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
/// files ([`PIN_FILES`]) don't either, but rerun every environment at or below
/// their directory, see [`environment_refresh_scope()`].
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
    /// listing, as reported by the R executable `r` chosen for the
    /// environment. On failure, the scheduler stores the error message in
    /// [`Environment::failure()`] and logs it with the environment name.
    /// Errors whose chain contains [`TimeoutError`] are recorded as
    /// [`EnvironmentFailureKind::TimedOut`]. All other errors are recorded as
    /// [`EnvironmentFailureKind::Startup`].
    fn resolve(
        &self,
        r: &Path,
        request: &EnvironmentRequest,
    ) -> anyhow::Result<Vec<LibraryListing>>;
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
pub(crate) struct RProcessResolver;

impl RProcessResolver {
    /// The temporary directory owns the script, plus the default environment's
    /// working directory. It and the result file are removed after the paths
    /// are read, before package listing begins.
    fn library_paths(r: &Path, request: &EnvironmentRequest) -> anyhow::Result<Vec<PathBuf>> {
        let job_dir = tempfile::tempdir()
            .map_err(|err| anyhow!("can't create a temporary directory: {err}"))?;

        let script = job_dir.path().join("library-paths.R");
        fs::write(&script, LIBRARY_PATHS_SCRIPT)
            .map_err(|err| anyhow!("can't write the R script: {err}"))?;

        let result = ResultFile::new()?;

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
            args: &[result.arg()],
            env: &[],
        };

        // A timeout is one of these errors, and its message names the limit.
        // Preserve `TimeoutError` in the error chain so `failure_from_error()`
        // can classify it after context is added.
        let output = aether_r_process::run_file(r, &script, &options)
            .with_context(|| format!("can't run R at {r}", r = r.display()))?;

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

        let Some(contents) = result.read()? else {
            return Err(anyhow!(
                "R exited before reporting its library paths, a startup file may have quit R"
            ));
        };

        Ok(parse_library_paths(&contents))
    }
}

impl EnvironmentResolver for RProcessResolver {
    fn resolve(
        &self,
        r: &Path,
        request: &EnvironmentRequest,
    ) -> anyhow::Result<Vec<LibraryListing>> {
        let paths = Self::library_paths(r, request)?;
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
    fn resolve(
        &self,
        _r: &Path,
        _request: &EnvironmentRequest,
    ) -> anyhow::Result<Vec<LibraryListing>> {
        Ok(list_libraries(self.paths.clone()))
    }
}

/// The R builds environments can run, shared by the scheduler and its jobs.
struct RBuilds {
    /// The R the host gave the server, run by unpinned environments.
    server: RBuild,

    /// Discovery runs once, on the `oak-env` pool, when a job first finds a
    /// usable pin. Its R subprocess probe can take up to 10 seconds, so it
    /// must not run on the main loop. Installations added later are not seen
    /// until the server restarts.
    installations: OnceLock<Installations>,

    resolver: Arc<dyn EnvironmentResolver>,
}

impl RBuilds {
    /// Reads the pin files, and may run discovery, so call it only from jobs.
    fn choose(&self, scope: Option<&PinScope>) -> ChosenBuild {
        let pin = scope.and_then(|scope| find_pin(&scope.dir, &scope.root));
        let Some(pin) = pin else {
            return ChosenBuild {
                r: self.server.clone(),
                warnings: Vec::new(),
            };
        };

        let installations = self
            .installations
            .get_or_init(|| Installations::discover(self.server.executable()));
        let choice = installations.choose(&pin);
        ChosenBuild {
            r: RBuild::new(choice.installation.executable()),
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
    warnings: Vec<PinWarning>,
}

#[derive(Debug)]
pub struct EnvironmentCompleted {
    pub(crate) environment: Environment,
    /// `None` when the job ran no R.
    pub(crate) build: Option<ChosenBuild>,
    pub(crate) result: Result<Vec<LibraryListing>, EnvironmentFailure>,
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
    /// then resolve the environment with that R.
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
    /// Pins cannot override a missing executable or the host disabling R.
    builds: Result<Arc<RBuilds>, EnvironmentFailure>,

    /// Includes queued and running jobs, even for removed environments. Entries
    /// remain until completion so settlement waits for those jobs too.
    jobs: HashMap<Environment, JobState>,

    /// The default's library paths as the host last supplied them, in
    /// `.libPaths()` order.
    host_default_paths: Option<Vec<PathBuf>>,

    /// The pin warnings of each live environment whose last applied run
    /// produced any. Their union holds the warnings already shown and not
    /// shown again until they leave it, see [`Self::pin_warnings_to_show()`].
    pin_warnings: HashMap<Environment, HashSet<PinWarning>>,

    /// Suppresses repeat logs for the same library and set of builds.
    /// Sorted builds make the key independent of environment order.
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
                resolver: Arc::new(RProcessResolver),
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

    /// Use `resolver` for every environment without discovering installations.
    /// The only installation is a fake server R with an unknown version, so
    /// any pin is unmatched and produces a fallback warning.
    ///
    /// Results record no build. This preserves facts when tests seed the
    /// database with libraries but no build, then resolve the same libraries.
    /// Production source and sidecar handlers start no R for these packages.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_resolver(resolver: Arc<dyn EnvironmentResolver>) -> Self {
        let server = Installation::fake("R", None, true);
        let installations = Installations::from_parts(server, Vec::new());
        Self {
            records_builds: false,
            ..Self::with_installations(installations, resolver)
        }
    }

    /// Choose from `installations` without discovery. Each job passes its
    /// chosen executable to `resolver`.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_installations(
        installations: Installations,
        resolver: Arc<dyn EnvironmentResolver>,
    ) -> Self {
        Self::from_builds(Ok(Arc::new(RBuilds {
            server: RBuild::new(installations.server().executable()),
            installations: OnceLock::from(installations),
            resolver,
        })))
    }

    fn from_builds(builds: Result<Arc<RBuilds>, EnvironmentFailure>) -> Self {
        Self {
            builds,
            jobs: HashMap::new(),
            host_default_paths: None,
            pin_warnings: HashMap::new(),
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
    /// or project activation/configuration file in the watcher batch. A pin
    /// file event also requests runs for environments at or below its directory,
    /// because they may inherit its pin.
    ///
    /// Nested environments with their own pin files are rerun too. Their pin
    /// search still stops at their own directory.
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
                    let result = builds
                        .resolver
                        .resolve(build.r.executable(), &request)
                        .map_err(failure_from_error);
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
    /// Logs the pin warnings this environment's previous run didn't produce,
    /// and returns those newly entering the union of the live environments'
    /// warnings for the caller to show the user. See
    /// [`Self::pin_warnings_to_show()`].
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
        let warnings = self.pin_warnings_to_show(db, environment, &name, build.as_ref());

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
                // Host-supplied paths have no chosen build. Associate them
                // with the server's R, if the host supplied one.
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

    /// Record the pin warnings of `environment`'s run, log those its previous
    /// run didn't produce, and return those newly entering the union of the
    /// live environments' warnings.
    ///
    /// A warning is shown when it enters the union of the live environments'
    /// warnings. Reruns that produce it again show nothing, and neither do
    /// nested environments inheriting the same pin. Once no environment
    /// produces it, for instance after a pin edit, the next run that produces
    /// it shows it again. The key is the whole [`PinWarning`], so a change to
    /// anything it names is a new warning: the pin file and pin, plus the
    /// build used for an unmatched pin or the disagreeing pins for a conflict.
    fn pin_warnings_to_show(
        &mut self,
        db: &OakDatabase,
        environment: Environment,
        name: &str,
        build: Option<&ChosenBuild>,
    ) -> Vec<String> {
        // Environments removed while no job runs never reach `finish()`.
        // Keeping their warnings would suppress those warnings for good.
        self.pin_warnings
            .retain(|environment, _| environment.is_live(db));

        let warnings = build.map_or(&[][..], |build| build.warnings.as_slice());
        let previous = self.pin_warnings.remove(&environment).unwrap_or_default();
        if warnings.is_empty() {
            return Vec::new();
        }

        let mut to_show = Vec::new();
        for warning in warnings {
            if previous.contains(warning) {
                continue;
            }
            log::warn!("R version pin for {name}: {warning}");
            let shown = self
                .pin_warnings
                .values()
                .any(|others| others.contains(warning));
            if !shown {
                to_show.push(warning.to_string());
            }
        }
        self.pin_warnings
            .insert(environment, warnings.iter().cloned().collect());
        to_show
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
    /// Environments at or below this directory that may inherit its pin.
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

/// Use the first workspace root that is or lists `environment`'s directory,
/// matching the deduplication order in environment reconciliation.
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
