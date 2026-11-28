use std::io;
use std::process::Child;
use std::process::ExitStatus;

#[cfg(target_os = "linux")]
use rustix::process::pidfd_open;
#[cfg(target_os = "linux")]
use rustix::process::Pid;
#[cfg(target_os = "linux")]
use rustix::process::PidfdFlags;
#[cfg(target_os = "linux")]
use tokio::io::unix::AsyncFd;
#[cfg(target_os = "linux")]
use tokio::io::Interest;
use tokio::signal::unix::signal;
use tokio::signal::unix::Signal;
use tokio::signal::unix::SignalKind;

use crate::ExitDeadline;

pub(crate) struct ExitWait(Signal);

impl ExitWait {
    pub(crate) fn new() -> io::Result<Self> {
        // Install the handler before spawn so an inherited `SIG_IGN` cannot
        // auto-reap a child before we collect its status.
        signal(SignalKind::child()).map(Self)
    }

    pub(crate) async fn wait(
        mut self,
        child: &mut Child,
        deadline: ExitDeadline,
    ) -> anyhow::Result<ExitStatus> {
        #[cfg(target_os = "linux")]
        if let Err(err) = wait_pidfd(child).await {
            log::trace!("Using SIGCHLD after pidfd wait failed: {err:?}");
        }

        // A traced child's pidfd can stay readable before its parent can reap
        // it. The parent receives `SIGCHLD` when the tracer releases the child.
        loop {
            // The timer driver may not have observed the deadline yet.
            deadline.check()?;
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if self.0.recv().await.is_none() {
                return Err(io::Error::other("SIGCHLD listener closed").into());
            }
        }
    }
}

#[cfg(target_os = "linux")]
async fn wait_pidfd(child: &Child) -> io::Result<()> {
    // An unreaped child retains its PID, so this can open the pidfd after exit.
    let pidfd = pidfd_open(Pid::from_child(child), PidfdFlags::empty())?;

    // SAFETY: AsyncFd owns the descriptor and keeps it open until deregistration.
    let pidfd = unsafe { AsyncFd::register_with_interest(pidfd, Interest::READABLE) }
        .map_err(io::Error::from)?;
    let _ready = pidfd.readable().await?;
    Ok(())
}
