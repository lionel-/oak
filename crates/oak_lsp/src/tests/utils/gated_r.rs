use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use tokio::time::timeout;

/// Bounds both the wait for startup and each subprocess's wait for release,
/// so a failed test does not leave a subprocess waiting indefinitely.
const GATE_TIMEOUT: Duration = Duration::from_secs(30);

/// A test R executable that waits for release or timeout, then exits with a
/// failure status. Each run logs its arguments and records its PID, so tests
/// can check which renders started and whether the latest process still exists.
///
/// The script derives its files from `$0`, the absolute path it is run by, so
/// it embeds no path that would need shell quoting.
pub struct GatedR {
    path: PathBuf,
}

impl GatedR {
    pub fn new(dir: &Path) -> Self {
        let path = dir.join("gated-r");
        let polls = GATE_TIMEOUT.as_millis() / 20;
        fs::write(
            &path,
            format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> \"$0-starts\"\n\
                 echo $$ > \"$0-pid\"\n\
                 echo >> \"$0-started\"\n\
                 i=0\n\
                 while [ ! -e \"$0-gate\" ] && [ $i -lt {polls} ]; do\n\
                 \x20   sleep 0.02\n\
                 \x20   i=$((i + 1))\n\
                 done\n\
                 exit 1\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Self { path }
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// Wait until a run has started. The caller must poll the server
    /// concurrently or run it on another thread.
    pub async fn wait_for_start(&self) {
        self.wait_for_starts(1).await;
    }

    /// Wait until `count` runs have started, like [`Self::wait_for_start()`].
    pub async fn wait_for_starts(&self, count: usize) {
        let started = self.file("started");
        let starts = || {
            fs::read_to_string(&started)
                .unwrap_or_default()
                .matches('\n')
                .count()
        };
        timeout(GATE_TIMEOUT, async {
            while starts() < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    /// Let held and future runs finish.
    pub fn release(&self) {
        fs::write(self.file("gate"), "").unwrap();
    }

    /// The arguments of every run so far, one run per line.
    pub fn starts(&self) -> String {
        fs::read_to_string(self.file("starts")).unwrap_or_default()
    }

    /// Whether the process of the latest run still exists, zombies included,
    /// so a run that exited but was never reaped counts as running.
    pub fn is_running(&self) -> bool {
        let pid = fs::read_to_string(self.file("pid")).unwrap();
        Command::new("kill")
            .arg("-0")
            .arg(pid.trim())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    fn file(&self, suffix: &str) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!("-{suffix}"));
        PathBuf::from(name)
    }
}
