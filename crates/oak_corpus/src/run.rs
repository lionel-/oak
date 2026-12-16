use std::collections::BTreeMap;
use std::env;
#[cfg(unix)]
use std::fs::Permissions;
use std::io;
use std::io::BufWriter;
use std::io::Write;
use std::iter::once;
use std::num::NonZeroUsize;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::path::absolute;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::anyhow;
use clap::Args;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream;
use serde::Deserialize;
use serde::Serialize;
use tempfile::Builder;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use crate::Build;
use crate::Fixture;
use crate::Manifest;
use crate::Outcome;
use crate::Project;
use crate::ReadStatus;
use crate::Report;

#[derive(Args)]
pub struct Options {
    #[command(flatten)]
    fixture: Fixture,
    #[arg(long)]
    output: PathBuf,
    #[command(flatten)]
    execution: Execution,
}

#[derive(Args, PartialEq, Eq, Serialize, Deserialize)]
pub struct Execution {
    /// Maximum concurrent workers.
    #[arg(long, default_value = "4")]
    pub jobs: NonZeroUsize,
    /// Wall time limit per project, including worker startup.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout_seconds: u64,
}

pub async fn run(options: Options) -> anyhow::Result<()> {
    let executable = env::current_exe()?;
    supervise(options, |fixture, project| {
        let mut command = Command::new(&executable);
        command.arg("worker").arg(fixture).arg("--").arg(project);
        command
    })
    .await
}

async fn supervise(
    options: Options,
    command: impl Fn(&str, &str) -> Command,
) -> anyhow::Result<()> {
    let Options {
        mut fixture,
        output,
        execution,
    } = options;
    for path in once(&mut fixture.corpus)
        .chain(&mut fixture.libraries)
        .chain(&mut fixture.exports)
        .chain(&mut fixture.lazy_data)
    {
        *path = path
            .canonicalize()
            .with_context(|| format!("Resolving {}", path.display()))?;
    }
    let observed = Manifest::observe(&fixture)?;
    let args = serde_json::to_string(&fixture)?;
    // Reserve a writable sibling before paying for the workers. Publish it
    // only once the entire report is on disk.
    let output = absolute(output)?;
    if output.is_dir() {
        return Err(anyhow!("Output is a directory: {}", output.display()));
    }
    let parent = output.parent().context("Expected an output directory")?;
    let mut builder = Builder::new();
    // The rename keeps the temporary file's mode. Use ordinary creation
    // permissions so the caller's umask determines who can read the report.
    #[cfg(unix)]
    builder.permissions(Permissions::from_mode(0o666));
    let mut temp = builder
        .tempfile_in(parent)
        .with_context(|| format!("Creating output in {}", parent.display()))?;
    let limit = Duration::from_secs(execution.timeout_seconds);
    let projects = stream::iter(&observed.projects)
        .map(|path| run_project(path, command(&args, path), limit))
        .buffer_unordered(execution.jobs.get())
        .try_collect()
        .await?;
    let report = Report {
        build: Build::current(),
        requested: fixture,
        execution,
        observed_sha256: observed.digest()?,
        observed,
        projects,
    };
    {
        let mut writer = BufWriter::new(&mut temp);
        serde_json::to_writer_pretty(&mut writer, &report)?;
        writer.flush()?;
    }
    temp.persist(&output)
        .with_context(|| format!("Writing {}", output.display()))?;
    summary(&report);
    Ok(())
}

async fn run_project(
    path: &str,
    command: Command,
    limit: Duration,
) -> anyhow::Result<(String, Project)> {
    let start = Instant::now();
    let outcome = execute(command, limit, path)
        .await
        .with_context(|| format!("Analyzing {path}"))?;
    let elapsed_ms = start.elapsed().as_millis().try_into()?;
    Ok((path.to_owned(), Project {
        elapsed_ms,
        outcome,
    }))
}

async fn execute(mut command: Command, limit: Duration, project: &str) -> anyhow::Result<Outcome> {
    let mut worker = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = worker.stdout.take().context("Missing worker stdout")?;
    let stderr = worker.stderr.take().context("Missing worker stderr")?;
    let mut bytes = Vec::new();
    let mut tail = Vec::new();
    // Drain both pipes while waiting. Keep the stderr tail even if the
    // timeout cancels the read before EOF.
    let result = timeout(limit, async {
        tokio::try_join!(
            worker.wait(),
            stdout.read_to_end(&mut bytes),
            read_tail(stderr, &mut tail)
        )
    })
    .await;
    let outcome = if let Ok(result) = result {
        let (status, _, _) = result?;
        match status.code() {
            Some(0) => match serde_json::from_slice(&bytes) {
                Ok(analysis) => return Ok(Outcome::Finished(analysis)),
                Err(err) => {
                    eprintln!("{project}: invalid worker output: {err}");
                    Outcome::InvalidOutput
                },
            },
            // An uncaught Rust panic exits with 101. Aborts and stack
            // overflows need not unwind and can terminate by signal.
            Some(101) => Outcome::Panicked,
            Some(exit_code) => Outcome::Failed { exit_code },
            #[cfg(unix)]
            None => Outcome::Killed {
                signal: status.signal().context("Missing signal number")?,
            },
            #[cfg(not(unix))]
            None => return Err(anyhow!("Missing worker exit code: {status}")),
        }
    } else {
        worker.kill().await?;
        Outcome::TimedOut
    };
    for line in String::from_utf8_lossy(&tail).lines() {
        eprintln!("{project}: {line}");
    }
    Ok(outcome)
}

const STDERR_LIMIT: usize = 8192;

async fn read_tail(mut stderr: impl AsyncRead + Unpin, tail: &mut Vec<u8>) -> io::Result<()> {
    let mut buffer = [0; STDERR_LIMIT];
    loop {
        let count = stderr.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        tail.drain(..(tail.len() + count).saturating_sub(STDERR_LIMIT));
        tail.extend_from_slice(&buffer[..count]);
    }
}

fn summary(report: &Report) {
    let mut outcomes = BTreeMap::new();
    let mut counts = BTreeMap::new();
    let mut invalid = 0;
    for (path, project) in &report.projects {
        *outcomes.entry(project.outcome.label()).or_insert(0) += 1;
        let Outcome::Finished(analysis) = &project.outcome else {
            eprintln!("{path}: {}", project.outcome.label());
            continue;
        };
        invalid += analysis
            .files
            .values()
            .filter(|status| **status == ReadStatus::InvalidUtf8)
            .count();
        for diagnostic in &analysis.diagnostics {
            *counts.entry(&diagnostic.site.code).or_insert(0) += 1;
        }
    }
    println!("{} projects", report.projects.len());
    for (label, count) in outcomes {
        println!("{label}: {count}");
    }
    println!("Files read as empty (invalid UTF-8): {invalid}");
    for (code, count) in counts {
        println!("{code}: {count}");
    }
}

#[cfg(test)]
mod tests;
