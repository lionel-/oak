use std::io;
use std::process::Child;
use std::process::ExitStatus;

use tokio::signal::unix::signal;
use tokio::signal::unix::Signal;
use tokio::signal::unix::SignalKind;

pub(crate) struct ExitWait(Signal);

impl ExitWait {
    // Subscribe before spawn so an exit racing the first status check cannot
    // be lost. The notification can be for any child; only reap our own.
    pub(crate) fn new() -> io::Result<Self> {
        signal(SignalKind::child()).map(Self)
    }

    pub(crate) async fn wait(mut self, child: &mut Child) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if self.0.recv().await.is_none() {
                return Err(io::Error::other("SIGCHLD listener closed"));
            }
        }
    }
}
