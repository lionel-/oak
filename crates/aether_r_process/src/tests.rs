//! These tests require R on the `PATH`.

use std::future::poll_fn;
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

#[cfg(unix)]
use nix::errno::Errno;
#[cfg(unix)]
use nix::sys::signal::kill;
#[cfg(target_os = "linux")]
use nix::sys::signal::signal;
#[cfg(target_os = "linux")]
use nix::sys::signal::SigHandler;
#[cfg(target_os = "linux")]
use rustix::process::pidfd_open;
#[cfg(target_os = "linux")]
use rustix::process::waitid;
#[cfg(target_os = "linux")]
use rustix::process::Pid as RustixPid;
#[cfg(target_os = "linux")]
use rustix::process::PidfdFlags;
#[cfg(target_os = "linux")]
use rustix::process::WaitId;
#[cfg(target_os = "linux")]
use rustix::process::WaitIdOptions;
use tokio::runtime::Builder;
use tokio::time::sleep;
use tokio::time::timeout;

use super::*;

fn find_r() -> PathBuf {
    // Use `where` on Windows for native paths. Git's `which` returns POSIX paths
    // that `Command::new()` cannot resolve.
    let output = Command::new(if cfg!(windows) { "where" } else { "which" })
        .arg("R")
        .output()
        .unwrap();
    assert!(output.status.success());

    let stdout = String::from_utf8(output.stdout).unwrap();
    PathBuf::from(stdout.trim().lines().next().unwrap())
}

fn run_stdout(text: &str, options: &RunOptions) -> String {
    let output = run_text(&find_r(), text, options).unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn test_timeout_kills_child() {
    let start = Instant::now();

    let err = run_text(&find_r(), "Sys.sleep(60)", &RunOptions {
        timeout: Some(Duration::from_secs(1)),
        ..Default::default()
    })
    .unwrap_err();

    assert_eq!(err.to_string(), "R subprocess timed out after 1s");
    assert_eq!(
        err.downcast_ref::<TimeoutError>(),
        Some(&TimeoutError {
            timeout: Duration::from_secs(1)
        })
    );
    assert!(start.elapsed() < Duration::from_secs(30));
}

#[test]
fn test_no_timeout_returns_output() {
    let output = run_stdout("cat('hello')", &RunOptions {
        timeout: Some(Duration::from_secs(30)),
        ..Default::default()
    });
    assert_eq!(output, "hello");

    let output = run_stdout("cat('hello')", &RunOptions::default());
    assert_eq!(output, "hello");
}

#[test]
fn test_output_larger_than_pipe_buffer() {
    // An unread pipe would block the child once its buffer filled, preventing
    // completion before the timeout.
    let output = run_stdout("cat(strrep('x', 1e6))", &RunOptions {
        timeout: Some(Duration::from_secs(30)),
        ..Default::default()
    });
    assert_eq!(output.len(), 1_000_000);
}

#[test]
fn test_stderr_is_captured() {
    let output = run_text(
        &find_r(),
        "message('oops'); quit(status = 3)",
        &RunOptions {
            timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(output.status.code(), Some(3));
    // Compare lines because R on Windows writes `\r\n` to a redirected stderr
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.lines().collect::<Vec<_>>(), vec!["oops"]);
}

/// The asynchronously launched process outlives its parent shell. Killing only
/// the R child would leave it running, but it remains in the child's process group.
#[cfg(unix)]
#[test]
fn test_timeout_kills_grandchild() -> anyhow::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let pidfile_str = pidfile.to_str().unwrap();

    let script = r#"
pidfile <- Sys.getenv("OAK_PIDFILE")
system("sh -c 'echo $$ > \"$OAK_PIDFILE\"; exec sleep 60'", wait = FALSE)
while (!file.exists(pidfile)) Sys.sleep(0.05)
Sys.sleep(60)
"#;

    let err = run_text(&find_r(), script, &RunOptions {
        timeout: Some(Duration::from_secs(5)),
        env: &[("OAK_PIDFILE", pidfile_str)],
        ..Default::default()
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "R subprocess timed out after 5s");
    assert!(err.is::<TimeoutError>());

    assert_process_exits(read_pid(&pidfile)?)
}

#[test]
fn test_working_dir() {
    let dir = tempfile::tempdir().unwrap();

    let output = run_stdout("cat(getwd())", &RunOptions {
        working_dir: Some(dir.path()),
        ..Default::default()
    });

    assert_eq!(
        std::fs::canonicalize(output).unwrap(),
        std::fs::canonicalize(dir.path()).unwrap()
    );
}

#[test]
fn test_startup_profile_runs_rprofile() {
    // CI sets `R_PROFILE_USER`, which takes precedence over a `.Rprofile` in the
    // working directory
    std::env::remove_var("R_PROFILE_USER");

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".Rprofile"),
        "options(oak_test_profile = TRUE)\n",
    )
    .unwrap();

    let script = "cat(isTRUE(getOption('oak_test_profile')))";

    let output = run_stdout(script, &RunOptions {
        profile: Profile::Startup,
        working_dir: Some(dir.path()),
        ..Default::default()
    });
    assert_eq!(output, "TRUE");

    let output = run_stdout(script, &RunOptions {
        profile: Profile::Vanilla,
        working_dir: Some(dir.path()),
        ..Default::default()
    });
    assert_eq!(output, "FALSE");
}

#[test]
fn test_stdin_is_null() {
    // `readLines()` should see EOF, not wait on an open stdin for input.
    let output = run_stdout("cat(length(readLines(file('stdin'))))", &RunOptions {
        timeout: Some(Duration::from_secs(30)),
        ..Default::default()
    });
    assert_eq!(output, "0");
}

#[test]
fn test_startup_environment_hides_later_variables() {
    capture_startup_environment();
    std::env::set_var("OAK_R_PROCESS_LATE", "late");

    let output = run_stdout(
        "cat(Sys.getenv('OAK_R_PROCESS_LATE', 'unset'), Sys.getenv('OAK_R_PROCESS_CALLER', 'unset'))",
        &RunOptions {
            env: &[("OAK_R_PROCESS_CALLER", "caller")],
            ..Default::default()
        },
    );
    assert_eq!(output, "unset caller");
}

/// `R_HOME` is only in the captured startup environment, which the runner
/// restores for children. A fake R reports whether it sees it, since a real
/// `bin/R` replaces it.
#[cfg(unix)]
#[test]
fn test_captured_r_home_does_not_reach_r() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let r = dir.path().join("R");
    std::fs::write(&r, "#!/bin/sh\nprintf '%s' \"${R_HOME-unset}\"\n")?;
    std::fs::set_permissions(&r, std::fs::Permissions::from_mode(0o755))?;

    std::env::set_var("R_HOME", dir.path());
    capture_startup_environment();
    std::env::remove_var("R_HOME");

    let output = run_text(&r, "", &RunOptions::default())?;
    assert_eq!(String::from_utf8(output.stdout)?, "unset");
    Ok(())
}

#[test]
fn test_result_file_ignores_stdout() -> anyhow::Result<()> {
    let result = ResultFile::new()?;
    let output = run_text(
        &find_r(),
        "cat('noise\\n')
         output <- file(commandArgs(trailingOnly = TRUE)[[1L]], open = 'wb')
         writeLines('result', output)
         close(output)",
        &RunOptions {
            args: &[result.arg()],
            ..Default::default()
        },
    )?;
    assert!(output.status.success());
    assert_eq!(result.read()?, Some(String::from("result\n")));
    Ok(())
}

#[test]
fn test_result_file_is_missing_until_written() -> anyhow::Result<()> {
    let result = ResultFile::new()?;
    let output = run_text(&find_r(), "cat('noise\\n')", &RunOptions {
        args: &[result.arg()],
        ..Default::default()
    })?;
    assert!(output.status.success());
    assert_eq!(result.read()?, None);
    Ok(())
}

#[test]
fn test_uncaptured_startup_environment_inherits() {
    std::env::set_var("OAK_R_PROCESS_LATE", "late");

    let output = run_stdout(
        "cat(Sys.getenv('OAK_R_PROCESS_LATE', 'unset'))",
        &RunOptions::default(),
    );
    assert_eq!(output, "late");
}

#[test]
fn test_async_render_does_not_hold_a_runtime_or_blocking_pool_thread() {
    let r = find_r();
    let dir = tempfile::tempdir().unwrap();
    let done = dir.path().join("done");
    let ready = dir.path().join("ready");
    std::fs::write(
        dir.path().join(".Rprofile"),
        "options(oak_test_profile = TRUE)\n",
    )
    .unwrap();
    std::env::remove_var("R_PROFILE_USER");
    capture_startup_environment();
    std::env::set_var("OAK_R_PROCESS_TEST", "late");

    // The runtime has one async worker and one blocking-pool thread. R holds
    // the gate open until the test can use both, but exits even on regression.
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let options = RunOptions {
            profile: Profile::Startup,
            working_dir: Some(dir.path()),
            args: &["test arg"],
            env: &[("OAK_R_PROCESS_CALLER", "caller")],
            ..Default::default()
        };
        let run = run_text_async(
            &r,
            r#"
stopifnot(isTRUE(getOption('oak_test_profile')),
          Sys.getenv('OAK_R_PROCESS_TEST', 'unset') == 'unset',
          Sys.getenv('OAK_R_PROCESS_CALLER') == 'caller',
          identical(commandArgs(TRUE), 'test arg'),
          length(readLines(file('stdin'))) == 0L)
writeLines('ready', 'ready')
for (i in seq_len(300L)) {
    if (file.exists('done')) break
    Sys.sleep(0.05)
}
stopifnot(file.exists('done'))
cat(strrep('x', 1e6))
message('oops')
quit(status = 3)
"#,
            &options,
        );
        let release = async {
            wait_for_file(&ready).await.unwrap();
            timeout(Duration::from_secs(5), spawn_blocking(|| {}))
                .await
                .unwrap()
                .unwrap();
            std::fs::write(done, "").unwrap();
        };
        tokio::pin!(run);
        tokio::select! {
            output = &mut run => panic!("R exited before the gate was released: {output:?}"),
            () = release => {},
        }

        let output = run.await.unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, vec![b'x'; 1_000_000]);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.lines().collect::<Vec<_>>(), vec!["oops"]);
    });
}

#[test]
fn test_async_exits_without_a_timer_driver() -> anyhow::Result<()> {
    let r = find_r();
    let runtime = Builder::new_current_thread().enable_io().build()?;
    runtime.block_on(async {
        let options = RunOptions::default();
        let (first, second, third) = tokio::join!(
            run_text_async(&r, "Sys.sleep(0.2); cat('first')", &options),
            run_text_async(&r, "cat('second')", &options),
            run_text_async(&r, "cat('third')", &options),
        );
        for (output, expected) in [(first, "first"), (second, "second"), (third, "third")] {
            let output = output?;
            assert!(output.status.success());
            assert_eq!(output.stdout, expected.as_bytes());
        }
        Ok(())
    })
}

#[cfg(unix)]
#[tokio::test]
async fn test_exit_wait_preserves_status_of_already_exited_child() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    // SAFETY: No other test runs in this process, and SIG_IGN runs no handler.
    unsafe {
        signal(Signal::SIGCHLD, SigHandler::SigIgn)?;
    }
    let exit = ExitWait::new()?;
    #[cfg(not(target_os = "linux"))]
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
    let process = launch_script(|| {
        let mut command = Command::new("sh");
        command.args(["-c", "printf started; exit 23"]);
        set_own_process_group(&mut command);
        let output = CapturedOutput::attach(&mut command)?;
        Ok((command, tempfile::NamedTempFile::new()?, output))
    })
    .await?;

    // Wait for exit without reaping or installing another SIGCHLD handler.
    #[cfg(target_os = "linux")]
    {
        let Some(running) = &process.0 else {
            unreachable!("new script has a child");
        };
        waitid(
            WaitId::Pid(RustixPid::from_child(&running.child)),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        )?;
    }
    #[cfg(not(target_os = "linux"))]
    assert_eq!(
        timeout(Duration::from_secs(5), signal.recv()).await?,
        Some(())
    );
    let output = process
        .wait(exit, Some(Duration::from_secs(5)), std::future::pending())
        .await?;
    assert_eq!(output.status.code(), Some(23));
    assert_eq!(output.stdout, b"started");
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_pidfd_observes_exit_without_sigchld_delivery() -> anyhow::Result<()> {
    let exit = ExitWait::new()?;
    let mut child = Command::new("sh")
        .args(["-c", "read line; exit 23"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    let input = child.stdin.take();
    // Probe the kernel independently so a regression to signal-only waiting
    // still fails on hosts that support pidfds.
    let probe = pidfd_open(RustixPid::from_child(&child), PidfdFlags::empty())
        .map_err(std::io::Error::from)
        .and_then(|fd| {
            // SAFETY: The registration owns the open descriptor.
            unsafe {
                tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)
            }
            .map_err(std::io::Error::from)
        });
    if let Err(err) = probe {
        eprintln!("Skipping pidfd-only test because registration failed: {err}");
        drop(input);
        child.wait()?;
        return Ok(());
    }
    drop(probe);
    // SAFETY: nextest isolates the process. SIG_DFL leaves the child waitable
    // while preventing Tokio's signal handler from observing its exit.
    unsafe { signal(Signal::SIGCHLD, SigHandler::SigDfl)? };
    let deadline = ExitDeadline::new(Instant::now(), None);
    let result = {
        let mut wait = std::pin::pin!(exit.wait(&mut child, deadline));
        assert!(poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx)))
            .await
            .is_pending());
        drop(input);
        timeout(Duration::from_secs(5), wait).await
    };
    child.wait()?;
    assert_eq!(result??.code(), Some(23));
    Ok(())
}

#[test]
fn test_cancelled_launch_skips_queued_work() -> anyhow::Result<()> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    runtime.block_on(async {
        let (started, running) = oneshot::channel();
        let (release, gate) = mpsc::channel();
        let blocker = spawn_blocking(move || {
            assert!(started.send(()).is_ok());
            gate.recv_timeout(Duration::from_secs(10))
        });
        running.await?;

        let prepared = Arc::new(AtomicBool::new(false));
        let check = Arc::clone(&prepared);
        let mut launch = Box::pin(launch_script(move || {
            check.store(true, Ordering::Relaxed);
            Err(anyhow::anyhow!("cancelled launch began setup"))
        }));
        assert!(poll_fn(|cx| Poll::Ready(launch.as_mut().poll(cx)))
            .await
            .is_pending());
        drop(launch);

        release.send(())?;
        blocker.await??;
        // Drain the queue on the same sole worker before checking the probe.
        spawn_blocking(|| {}).await?;
        assert!(!prepared.load(Ordering::Relaxed));
        Ok(())
    })
}

#[test]
fn test_launch_deadline_is_checked_on_delayed_first_poll() {
    let runtime = Builder::new_current_thread().build().unwrap();
    let started = Instant::now();
    let timeout = Duration::from_millis(20);
    let mut deadline = std::pin::pin!(ExitDeadline::new(started, Some(timeout)).wait());
    std::thread::sleep(timeout);
    let result = runtime.block_on(poll_fn(|cx| Poll::Ready(deadline.as_mut().poll(cx))));
    assert_eq!(result, Poll::Ready(TimeoutError { timeout }));
}

#[test]
fn test_overflowing_launch_deadline_is_pending_without_a_timer_driver() {
    let runtime = Builder::new_current_thread().build().unwrap();
    let started = Instant::now();
    assert!(started.checked_add(Duration::MAX).is_none());
    let mut deadline = std::pin::pin!(ExitDeadline::new(started, Some(Duration::MAX)).wait());
    let result = runtime.block_on(poll_fn(|cx| Poll::Ready(deadline.as_mut().poll(cx))));
    assert!(result.is_pending());
}

#[cfg(unix)]
#[tokio::test]
async fn test_exit_wait_checks_deadline_on_delayed_second_poll() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gate = dir.path().join("exit");
    let exit = ExitWait::new()?;
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
    let working_dir = dir.path().to_owned();
    let mut process = launch_script(move || {
        let mut command = Command::new("sh");
        command
            .current_dir(working_dir)
            .args(["-c", "while [ ! -e exit ]; do sleep 0.01; done"]);
        set_own_process_group(&mut command);
        let output = CapturedOutput::attach(&mut command)?;
        Ok((command, tempfile::NamedTempFile::new()?, output))
    })
    .await?;
    let child = &mut process.0.as_mut().unwrap().child;
    let limit = Duration::from_millis(50);
    let deadline = ExitDeadline::new(Instant::now(), Some(limit));
    let result = {
        let mut wait = std::pin::pin!(exit.wait(child, deadline));
        assert!(poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx)))
            .await
            .is_pending());
        sleep(limit).await;
        std::fs::write(gate, "")?;
        timeout(Duration::from_secs(5), signal.recv())
            .await?
            .unwrap();
        poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx))).await
    };
    let Poll::Ready(Err(error)) = result else {
        panic!("Expected timeout instead of reaping: {result:?}");
    };
    assert_eq!(
        error.downcast_ref::<TimeoutError>(),
        Some(&TimeoutError { timeout: limit })
    );
    process.cleanup().await
}

#[tokio::test]
async fn test_async_timeout_kills_tree() -> anyhow::Result<()> {
    let r = find_r();
    let dir = tempfile::tempdir()?;
    let limit = Duration::from_secs(5);
    let Err(err) = timeout(
        Duration::from_secs(15),
        run_text_async(&r, SLEEPING_TREE, &RunOptions {
            working_dir: Some(dir.path()),
            timeout: Some(limit),
            ..Default::default()
        }),
    )
    .await?
    else {
        panic!("Sleeping R subprocess did not time out");
    };
    assert_eq!(
        err.downcast_ref::<TimeoutError>(),
        Some(&TimeoutError { timeout: limit })
    );
    assert_tree_exits(dir.path())
}

#[tokio::test]
async fn test_async_cancellation_reaps_before_returning() -> anyhow::Result<()> {
    let r = find_r();
    let dir = tempfile::tempdir()?;
    let options = RunOptions {
        working_dir: Some(dir.path()),
        ..Default::default()
    };
    let (cancel, cancelled) = oneshot::channel();
    let run = run_text_async_until_cancelled(&r, SLEEPING_TREE, &options, async {
        let _ = cancelled.await;
    });
    let cancel_when_ready = async {
        let script = sleeping_tree_ready(dir.path()).await?;
        assert!(cancel.send(()).is_ok());
        Ok::<_, anyhow::Error>(script)
    };
    let (result, script) = timeout(Duration::from_secs(15), async {
        tokio::join!(run, cancel_when_ready)
    })
    .await?;
    assert!(result.unwrap_err().is::<CancelledError>());
    assert!(!script?.exists());
    assert_tree_exits(dir.path())
}

#[test]
fn test_dropping_async_run_kills_tree_and_removes_script() -> anyhow::Result<()> {
    let r = find_r();
    let dir = tempfile::tempdir()?;
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let working_dir = dir.path().to_path_buf();
    #[expect(
        clippy::disallowed_methods,
        reason = "The test drops the task with the runtime and installs no panic hook"
    )]
    runtime.spawn(async move {
        run_text_async(&r, SLEEPING_TREE, &RunOptions {
            working_dir: Some(&working_dir),
            ..Default::default()
        })
        .await
    });
    let script = runtime.block_on(sleeping_tree_ready(dir.path()))?;
    assert!(script.is_file());

    // Runtime shutdown drops the waiting future; cleanup must finish without
    // a live runtime or a caller awaiting the result.
    drop(runtime);
    assert_tree_exits(dir.path())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while script.exists() && Instant::now() < deadline {
        std::thread::sleep(POLL_INTERVAL);
    }
    assert!(!script.exists());
    Ok(())
}

#[tokio::test]
async fn test_cleanup_reaps_inline_if_thread_cannot_start() -> anyhow::Result<()> {
    let r = find_r();
    let dir = tempfile::tempdir()?;
    let mut process = launch_script(prepare_script(&r, SLEEPING_TREE, &RunOptions {
        working_dir: Some(dir.path()),
        ..Default::default()
    }))
    .await?;
    let script = sleeping_tree_ready(dir.path()).await?;
    assert!(script.is_file());
    let cleanup =
        process.start_cleanup(|_| Err(std::io::Error::other("cleanup thread unavailable")))?;
    assert!(cleanup.is_none());
    assert!(!script.exists());
    assert_tree_exits(dir.path())
}

const SLEEPING_TREE: &str = r#"
args <- commandArgs()
file_arg <- grep('^--file=', args, value = TRUE)
path <- if (length(file_arg)) sub('^--file=', '', file_arg[1L]) else args[match('-f', args) + 1L]
writeLines(enc2utf8(path), 'script-path', useBytes = TRUE)
writeLines(as.character(Sys.getpid()), 'r-pid')
if (.Platform$OS.type == 'unix') {
    system("sh -c 'echo $$ > child-pid; exec sleep 30'", wait = FALSE)
} else {
    command <- "[IO.File]::WriteAllText('child-pid', [string]$PID); Start-Sleep -Seconds 30"
    system2('powershell.exe', c('-NoProfile', '-NonInteractive', '-Command', shQuote(command, type = 'cmd')),
            wait = FALSE, invisible = TRUE)
}
Sys.sleep(30)
"#;

async fn sleeping_tree_ready(dir: &Path) -> anyhow::Result<PathBuf> {
    wait_for_file(&dir.join("child-pid")).await?;
    assert!(process_exists(read_pid(&dir.join("r-pid"))?)?);
    assert!(process_exists(read_pid(&dir.join("child-pid"))?)?);
    let script = std::fs::read_to_string(dir.join("script-path"))?;
    Ok(PathBuf::from(script.trim_end()))
}

fn assert_tree_exits(dir: &Path) -> anyhow::Result<()> {
    assert_process_exits(read_pid(&dir.join("r-pid"))?)?;
    assert_process_exits(read_pid(&dir.join("child-pid"))?)?;
    Ok(())
}

async fn wait_for_file(path: &Path) -> anyhow::Result<()> {
    timeout(Duration::from_secs(10), async {
        while std::fs::metadata(path).map_or(true, |meta| meta.len() == 0) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

fn read_pid(path: &Path) -> anyhow::Result<u32> {
    Ok(std::fs::read_to_string(path)?.trim().parse()?)
}

fn assert_process_exits(pid: u32) -> anyhow::Result<()> {
    // An orphan can still have a PID after exit, until the OS reaps it.
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_exists(pid)? {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

#[cfg(unix)]
fn process_exists(pid: u32) -> anyhow::Result<bool> {
    match kill(Pid::from_raw(i32::try_from(pid)?), None) {
        Ok(()) => Ok(true),
        Err(Errno::ESRCH) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

#[cfg(windows)]
fn process_exists(pid: u32) -> anyhow::Result<bool> {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()?;
    assert!(output.status.success());
    // A matching row starts with a quoted image name and then a quoted PID.
    // The localized message for no matches is not a CSV row.
    let quoted_pid = format!("\"{pid}\"");
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.split(',').nth(1) == Some(quoted_pid.as_str())))
}
