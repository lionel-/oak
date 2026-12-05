use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::future::Future;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::process::Stdio;
use std::sync::mpsc;
use std::sync::OnceLock;
use std::thread::Builder as ThreadBuilder;
use std::time::Duration;
use std::time::Instant;

#[cfg(unix)]
use nix::sys::signal::killpg;
#[cfg(unix)]
use nix::sys::signal::Signal;
#[cfg(unix)]
use nix::unistd::Pid;
use stdext::panic::spawn_blocking;
use stdext::panic::spawn_thread;
use tempfile::NamedTempFile;
use tokio::sync::oneshot;
use tokio::time::sleep_until;

mod exit_wait;
mod result_file;

use exit_wait::ExitWait;
pub use result_file::ResultFile;

static STARTUP_ENVIRONMENT: OnceLock<Vec<(OsString, OsString)>> = OnceLock::new();

const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Locations on the `PATH` to look for R when using `Command::new()`
#[cfg(unix)]
const COMMAND_R_NAMES: [&str; 1] = ["R"];

/// Locations on the `PATH` to look for R when using `Command::new()`
#[cfg(windows)]
const COMMAND_R_NAMES: [&str; 2] = ["R.exe", "R.bat"];

/// Which startup files the R subprocess runs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Skips environment files and site and user profiles via `--vanilla`.
    #[default]
    Vanilla,

    /// Uses R's normal environment-file and profile discovery, including
    /// environment-variable overrides and working-directory or home-directory
    /// lookup. Does not restore or save a workspace.
    Startup,
}

#[derive(Debug, Default)]
pub struct RunOptions<'a> {
    pub profile: Profile,

    /// Inherits this process's working directory when `None`.
    pub working_dir: Option<&'a Path>,

    /// Limits the wait after spawning. On expiry, attempts to kill the process
    /// tree, waits for the direct child to exit, and returns a
    /// [`TimeoutError`] once both succeed. If killing the child or waiting for
    /// it fails, that error is returned instead. Waits indefinitely when `None`.
    pub timeout: Option<Duration>,

    /// Available through `commandArgs()` with `trailingOnly = TRUE`.
    pub args: &'a [&'a str],

    /// Overrides the captured environment, or the current environment if no
    /// snapshot has been captured. Neither base passes on `R_HOME`, but this
    /// can set it. R startup files may change these values.
    pub env: &'a [(&'a str, &'a str)],
}

/// Returned by [`run_file()`], [`run_text()`] and [`run_text_async()`] when the
/// subprocess exceeds [`RunOptions::timeout`] and is then killed and reaped.
/// If killing or waiting for the child fails, that error is returned instead.
/// Callers can detect it with `anyhow::Error::downcast_ref()`, even after adding
/// context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeoutError {
    pub timeout: Duration,
}

impl fmt::Display for TimeoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "R subprocess timed out after {}s",
            self.timeout.as_secs_f64()
        )
    }
}

impl std::error::Error for TimeoutError {}

/// An orderly async cancellation completed without leaving the child running.
#[derive(Debug)]
pub struct CancelledError;

impl fmt::Display for CancelledError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("R subprocess cancelled")
    }
}

impl std::error::Error for CancelledError {}

/// Async cleanup could not confirm that the subprocess stopped.
#[derive(Debug)]
pub struct CleanupError(anyhow::Error);

impl fmt::Display for CleanupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Can't clean up R subprocess: {:#}", self.0)
    }
}

impl std::error::Error for CleanupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Locate an R executable, given an `R_HOME` path
///
/// - For unix, this look for `{R_HOME}/bin/R`
/// - For Windows, this looks for `{R_HOME}/bin/R.exe` and `{R_HOME}/bin/R.bat` (for rig compatibility)
pub fn r_executable(r_home: &Path) -> Option<PathBuf> {
    r_home_locations(r_home)
        .into_iter()
        .find(|candidate| candidate.exists())
}

/// Find the `R_HOME` of the R installation to use
///
/// Takes `R_HOME` from the environment if set (typically by Positron, CI, or the
/// kernel specification), else from the output of `R RHOME` with R found on the
/// `PATH`. Then checks that the path exists and that R can be run from it.
///
/// Doesn't set `R_HOME` in the process environment. Callers that embed R must
/// do so themselves for `R_HomeDir()`.
pub fn find_r_home() -> anyhow::Result<PathBuf> {
    let home = match std::env::var("R_HOME") {
        Ok(home) => home,

        Err(_) => {
            let result = r_command_from_path(|command| {
                command.arg("RHOME");
            })
            .map_err(|err| anyhow::anyhow!("Can't find R or `R_HOME`: {err}"))?;

            let home = String::from_utf8(result.stdout)
                .map_err(|err| anyhow::anyhow!("Invalid UTF-8 from R RHOME output: {err}"))?;
            home.trim().to_string()
        },
    };

    let path = PathBuf::from(home);
    match path.try_exists() {
        Ok(true) => {
            r_command(&path, |command| {
                command.arg("RHOME");
            })
            .map_err(|err| anyhow::anyhow!("Can't run R: {err}"))?;

            Ok(path)
        },
        Ok(false) => Err(anyhow::anyhow!(
            "The `R_HOME` path '{}' does not exist.",
            path.display()
        )),
        Err(err) => Err(anyhow::anyhow!(
            "Can't check if `R_HOME` path exists: {err}"
        )),
    }
}

/// Execute a `Command` for R, trying multiple names for the R executable
///
/// - For unix, this look at `R`
/// - For Windows, this looks at `R.exe` and `R.bat` (for rig compatibility)
///
/// The executable name is joined to the path in `r_home`. Use `find_r_home()` to
/// retrieve this.
///
/// Returns the `Ok()` value of the first success, or the `Err()` value of the
/// last failure if all locations fail.
///
/// Unlike `r_executable()`, which picks the first location that exists, this
/// tries the next location when `Command::output()` returns an error, as when
/// the executable is missing. A nonzero exit status does not trigger a retry.
pub fn r_command<F>(r_home: &Path, build: F) -> std::io::Result<Output>
where
    F: Fn(&mut Command),
{
    r_command_from_locs(r_home_locations(r_home), build)
}

/// Execute a `Command` for R found on the `PATH`
///
/// This is like `r_command()` but the R executable is executed as a bare name and the
/// shell executes it from `PATH`.
pub fn r_command_from_path<F>(build: F) -> std::io::Result<Output>
where
    F: Fn(&mut Command),
{
    // Use the bare command names so they are found from the `PATH`
    let locations: Vec<PathBuf> = COMMAND_R_NAMES.map(PathBuf::from).into();

    r_command_from_locs(locations, build)
}

fn r_home_locations(r_home: &Path) -> Vec<PathBuf> {
    COMMAND_R_NAMES
        .map(|name| r_home.join("bin").join(name))
        .into()
}

fn r_command_from_locs<F>(locations: Vec<PathBuf>, build: F) -> std::io::Result<Output>
where
    F: Fn(&mut Command),
{
    assert!(!locations.is_empty());

    let mut out = None;

    for program in locations.into_iter() {
        // Build the `Command` from the user's function
        let mut command = Command::new(program);
        build(&mut command);

        // Run it, waiting on it to finish.
        // Store it as `out` no matter what. If all locations fail
        // we end up returning the last failure.
        let result = command.output();
        let ok = result.is_ok();
        out = Some(result);

        if ok {
            // We had a successful command, don't try any more
            break;
        }
    }

    // Unwrap: The `assert!` above ensures at least 1 program location is provided
    out.unwrap()
}

/// Captures the base environment for subsequent calls to [`run_file()`],
/// [`run_text()`] and [`run_text_async()`]. The first capture wins.
///
/// Call after setting `R_HOME` but before starting the embedded R session.
/// Session changes such as renv setting `R_LIBS_USER` would otherwise leak the
/// session's library paths into subprocesses. Without a snapshot, subprocesses
/// inherit the current environment. Either way, they don't inherit `R_HOME`.
/// [`RunOptions::env`] overrides either base.
pub fn capture_startup_environment() {
    if STARTUP_ENVIRONMENT
        .set(std::env::vars_os().collect())
        .is_err()
    {
        log::warn!("Startup environment for R subprocesses was already captured");
    }
}

/// Runs an R file in a subprocess via `R` and returns its output.
///
/// Stdin is null, so reads reach EOF rather than waiting for frontend input.
/// This does not guarantee that R input functions return an error.
pub fn run_file(r: &Path, file: &Path, options: &RunOptions) -> anyhow::Result<Output> {
    let mut command = script_command(r, options);
    add_script_args(&mut command, file, options.profile, options.args);
    let output = CapturedOutput::attach(&mut command)?;
    let mut child = command.spawn()?;

    let status = match options.timeout {
        Some(timeout) => wait_with_timeout(&mut child, timeout)?,
        None => child.wait()?,
    };

    output.collect(status)
}

/// Runs a snippet of R code in a subprocess via `R` and returns its output.
///
/// Writes the snippet to a temp file, because using `-e` is very unreliable regarding
/// how things are quoted, particularly on Windows
pub fn run_text(r: &Path, text: &str, options: &RunOptions) -> anyhow::Result<Output> {
    let file = write_tempfile(text)?;
    run_file(r, file.path(), options)
}

/// Like [`run_text()`], but waits for R without holding a Tokio worker or
/// blocking-pool thread. Requires a Tokio runtime with I/O enabled on Unix
/// and time enabled when a timeout is set.
/// On Unix, Tokio installs a process-wide `SIGCHLD` handler before launch.
/// Signal-based waits require that handler to remain installed.
///
/// Dropping the future prevents a queued launch. Once spawn is underway, the
/// runner attempts to kill the process tree and reap the child in the background,
/// even during runtime shutdown. If a cleanup thread cannot start, cleanup runs
/// inline. The runner holds the temporary script, but not caller-owned files.
pub async fn run_text_async(
    r: &Path,
    text: &str,
    options: &RunOptions<'_>,
) -> anyhow::Result<Output> {
    run_text_async_until_cancelled(r, text, options, std::future::pending()).await
}

/// Like [`run_text_async()`], but a cancellation signal kills the process tree
/// and waits to reap the child before returning an error. Keep awaiting this
/// call after signalling cancellation if R uses files owned by the caller.
pub async fn run_text_async_until_cancelled(
    r: &Path,
    text: &str,
    options: &RunOptions<'_>,
    cancelled: impl Future<Output = ()>,
) -> anyhow::Result<Output> {
    let mut cancelled = std::pin::pin!(cancelled);
    tokio::select! {
        biased;
        _ = &mut cancelled => return Err(CancelledError.into()),
        _ = std::future::ready(()) => {},
    }
    let exit = ExitWait::new()?;
    let prepare = prepare_script(r, text, options);
    // Do not drop the launch future on cancellation: spawn may be underway,
    // and the caller needs to know R has been reaped before removing its files.
    let process = launch_script(prepare).await?;
    process.wait(exit, options.timeout, cancelled).await
}

fn prepare_script(
    r: &Path,
    text: &str,
    options: &RunOptions<'_>,
) -> impl FnOnce() -> anyhow::Result<(Command, NamedTempFile, CapturedOutput)> + Send + 'static {
    let mut command = script_command(r, options);
    let text = text.to_owned();
    let profile = options.profile;
    let args = options
        .args
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect::<Vec<_>>();
    move || {
        let script = write_tempfile(&text)?;
        add_script_args(&mut command, script.path(), profile, &args);
        let output = CapturedOutput::attach(&mut command)?;
        Ok((command, script, output))
    }
}

async fn launch_script(
    prepare: impl FnOnce() -> anyhow::Result<(Command, NamedTempFile, CapturedOutput)> + Send + 'static,
) -> anyhow::Result<PendingScript> {
    // Dropping the receiver cancels queued work and any launch still in setup.
    // If spawn is already underway, dropping the result instead cleans up R.
    let (send, receive) = oneshot::channel();
    // The task answers through `send`, so its own result isn't awaited. A
    // panic drops `send`, so the receiver reports it as an error.
    drop(spawn_blocking(move || launch(send, prepare)));
    receive.await?
}

fn launch(
    send: oneshot::Sender<anyhow::Result<PendingScript>>,
    prepare: impl FnOnce() -> anyhow::Result<(Command, NamedTempFile, CapturedOutput)>,
) {
    if send.is_closed() {
        return;
    }
    let (mut command, script, output) = match prepare() {
        Ok(prepared) => prepared,
        Err(err) => {
            if let Err(Err(err)) = send.send(Err(err)) {
                log::trace!("R script preparation failed after cancellation: {err:?}");
            }
            return;
        },
    };
    if send.is_closed() {
        return;
    }
    let result = command.spawn().map(|child| {
        PendingScript(Some(RunningScript {
            child,
            script,
            output,
            started: Instant::now(),
        }))
    });
    if let Err(Err(err)) = send.send(result.map_err(Into::into)) {
        log::trace!("R failed to start after cancellation: {err:?}");
    }
}

fn script_command(r: &Path, options: &RunOptions) -> Command {
    let mut command = Command::new(r);

    if let Some(dir) = options.working_dir {
        command.current_dir(dir);
    }

    if let Some(environment) = STARTUP_ENVIRONMENT.get() {
        command.env_clear().envs(environment.iter().cloned());
    }
    // An inherited `R_HOME` belongs to the installation that started this
    // process, not necessarily `r`'s, and `r` needs its own home. R's
    // Unix `bin/R` wrapper replaces a mismatched value with its own home but
    // first prints `WARNING: ignoring environment value of R_HOME` to stdout,
    // where callers that read stdout would see it. On Windows, `R.exe` derives
    // `R_HOME` from its own location, so removing it loses nothing on either
    // platform.
    command.env_remove("R_HOME");
    for (key, value) in options.env {
        command.env(key, value);
    }

    command.stdin(Stdio::null());
    set_own_process_group(&mut command);
    command
}

fn add_script_args(command: &mut Command, file: &Path, profile: Profile, args: &[impl AsRef<str>]) {
    command.arg("-f").arg(file);

    match profile {
        Profile::Vanilla => {
            // `--no-save`, `--no-restore`, `--no-site-file`, `--no-init-file`, `--no-environ`
            command.arg("--vanilla");
        },
        Profile::Startup => {
            command.arg("--no-save").arg("--no-restore");
        },
    }

    command.arg("--no-echo");
    if !args.is_empty() {
        command.arg("--args").args(args.iter().map(AsRef::as_ref));
    }
}

struct CapturedOutput {
    stdout: File,
    stderr: File,
}

impl CapturedOutput {
    fn attach(command: &mut Command) -> anyhow::Result<Self> {
        // Temporary files let the child write more than a pipe would hold
        // without having to drain stdout and stderr while we wait.
        let create = || {
            tempfile::tempfile()
                .map_err(|err| anyhow::anyhow!("Failed to create temporary file: {err}"))
        };
        let stdout = create()?;
        let stderr = create()?;
        command
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        Ok(Self { stdout, stderr })
    }

    fn collect(mut self, status: ExitStatus) -> anyhow::Result<Output> {
        Ok(Output {
            status,
            stdout: read_from_start(&mut self.stdout)?,
            stderr: read_from_start(&mut self.stderr)?,
        })
    }
}

struct RunningScript {
    child: Child,
    script: NamedTempFile,
    output: CapturedOutput,
    started: Instant,
}

/// Owns the child and its script until the child is reaped or cleanup takes over.
struct PendingScript(Option<RunningScript>);

impl PendingScript {
    async fn wait(
        mut self,
        exit: ExitWait,
        timeout: Option<Duration>,
        cancelled: impl Future<Output = ()>,
    ) -> anyhow::Result<Output> {
        let Some(process) = self.0.as_mut() else {
            unreachable!("new script has a child");
        };
        let deadline = ExitDeadline::new(process.started, timeout);
        let result = tokio::select! {
            biased;
            _ = cancelled => Err(CancelledError.into()),
            error = deadline.wait() => Err(error.into()),
            result = exit.wait(&mut process.child, deadline) => result,
        };
        match result {
            Ok(status) => {
                // The wait already reaped the child. Disarm cleanup before yielding.
                let Some(RunningScript { script, output, .. }) = self.0.take() else {
                    unreachable!("reaped script has a child");
                };
                spawn_blocking(move || {
                    let _script = script;
                    output.collect(status)
                })
                .await?
            },
            Err(err) => {
                self.cleanup().await.map_err(CleanupError)?;
                Err(err)
            },
        }
    }

    async fn cleanup(&mut self) -> anyhow::Result<()> {
        if let Some(cleanup) = self.start_cleanup(spawn_cleanup_thread)? {
            cleanup.await??;
        }
        Ok(())
    }

    fn start_cleanup(
        &mut self,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) -> anyhow::Result<Option<oneshot::Receiver<anyhow::Result<()>>>> {
        let Some(mut process) = self.0.take() else {
            return Ok(None);
        };
        let (handoff, work) = mpsc::channel::<RunningScript>();
        let (send, receive) = oneshot::channel();
        // Keep ownership until a thread accepts the child. On thread creation
        // failure, killing and reaping inline is better than leaking R.
        match spawn(Box::new(move || {
            if let Ok(mut process) = work.recv() {
                let result = kill_and_wait(&mut process.child);
                drop(process);
                if let Err(Err(err)) = send.send(result) {
                    log::error!("Can't clean up R subprocess: {err:?}");
                }
            }
        })) {
            Ok(()) => match handoff.send(process) {
                Ok(()) => return Ok(Some(receive)),
                Err(err) => process = err.0,
            },
            Err(err) => log::warn!("Can't start R subprocess cleanup thread: {err:?}"),
        }
        kill_and_wait(&mut process.child)?;
        Ok(None)
    }
}

#[derive(Clone, Copy)]
struct ExitDeadline(Option<(Instant, TimeoutError)>);

impl ExitDeadline {
    fn new(started: Instant, timeout: Option<Duration>) -> Self {
        // A deadline beyond Instant's range cannot expire during this process.
        Self(
            timeout.and_then(|timeout| {
                Some((started.checked_add(timeout)?, TimeoutError { timeout }))
            }),
        )
    }

    fn check(self) -> Result<(), TimeoutError> {
        match self.0 {
            Some((deadline, error)) if Instant::now() >= deadline => Err(error),
            _ => Ok(()),
        }
    }

    async fn wait(self) -> TimeoutError {
        let Some((deadline, error)) = self.0 else {
            return std::future::pending().await;
        };
        if Instant::now() < deadline {
            sleep_until(deadline.into()).await;
        }
        error
    }
}

impl Drop for PendingScript {
    fn drop(&mut self) {
        if let Err(err) = self.start_cleanup(spawn_cleanup_thread) {
            log::error!("Can't clean up R subprocess: {err:?}");
        }
    }
}

fn spawn_cleanup_thread(task: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    // Cleanup can block and must also work during Tokio shutdown. A panic
    // drops the task's result sender, so the waiting caller gets an error.
    spawn_thread(ThreadBuilder::new(), task, |message| {
        log::error!("R subprocess cleanup panicked: {message}");
    })
    .map(|_| ())
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> anyhow::Result<ExitStatus> {
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    kill_and_wait(child)?;
    Err(TimeoutError { timeout }.into())
}

fn kill_and_wait(child: &mut Child) -> anyhow::Result<()> {
    if let Err(err) = kill_tree(child) {
        log::error!("Can't kill R subprocess tree, killing the direct child only: {err:?}");
        child.kill()?;
    }

    child.wait()?;
    Ok(())
}

/// Gives the child a process group identified by its PID so `kill_tree()` can
/// use `killpg()` to reach descendants even after their parents exit. Descendants
/// that leave the group are not reached.
#[cfg(unix)]
fn set_own_process_group(command: &mut Command) {
    command.process_group(0);
}

#[cfg(windows)]
fn set_own_process_group(_command: &mut Command) {}

#[cfg(unix)]
fn kill_tree(child: &Child) -> anyhow::Result<()> {
    let pgid = Pid::from_raw(i32::try_from(child.id())?);
    killpg(pgid, Signal::SIGKILL)?;

    Ok(())
}

/// `taskkill /T` walks the tree by parent PID. It covers `R.exe`, a launcher that
/// waits on its `Rterm.exe` child, but misses a descendant whose parent has already
/// exited.
#[cfg(windows)]
fn kill_tree(child: &Child) -> anyhow::Result<()> {
    let status = Command::new("taskkill")
        .args(["/T", "/F", "/PID"])
        .arg(child.id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;

    if !status.success() {
        return Err(anyhow::anyhow!("`taskkill` failed with {status}"));
    }

    Ok(())
}

/// Rewinds the offset shared with the child's duplicated handle so reads include
/// the output already written.
fn read_from_start(file: &mut File) -> anyhow::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;

    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;

    Ok(contents)
}

fn write_tempfile(text: &str) -> anyhow::Result<NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .suffix(".R")
        .tempfile()
        .map_err(|err| anyhow::anyhow!("Failed to create temporary file: {err}"))?;

    file.write_all(text.as_bytes())
        .map_err(|err| anyhow::anyhow!("Failed to write temporary file: {err}"))?;

    Ok(file)
}

#[cfg(test)]
mod tests;
