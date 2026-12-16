//! Run Oak directly on prepared files. Neither operation needs an R session.

mod analyze;
mod compare;
mod inputs;
mod run;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use serde::Deserialize;
use serde::Serialize;

use crate::inputs::Fixture;
use crate::inputs::Manifest;
use crate::run::Execution;

#[derive(Parser)]
#[command(version)]
enum Command {
    /// Analyze each project under CORPUS/<set>/<project> in a separate process.
    Run(run::Options),
    /// Compare diagnostics and outcomes, refusing different inputs.
    Compare { before: PathBuf, after: PathBuf },
    #[command(hide = true)]
    Worker { fixture: String, project: PathBuf },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<ExitCode> {
    match Command::parse() {
        Command::Run(options) => run::run(options).await?,
        Command::Compare { before, after } => {
            // As with diff, reserve 1 for differences. Returning an anyhow
            // error from main would also exit 1.
            return Ok(match compare::compare(&before, &after) {
                Ok(false) => ExitCode::SUCCESS,
                Ok(true) => ExitCode::FAILURE,
                Err(err) => {
                    eprintln!("Error: {err:#}");
                    ExitCode::from(2)
                },
            });
        },
        Command::Worker { fixture, project } => {
            analyze::worker(&serde_json::from_str(&fixture)?, &project)?;
        },
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Serialize, Deserialize)]
struct Report {
    build: Build,
    requested: Fixture,
    execution: Execution,
    observed: Manifest,
    observed_sha256: String,
    projects: BTreeMap<String, Project>,
}

#[derive(Serialize, Deserialize)]
struct Build {
    revision: Option<String>,
    dirty: Option<bool>,
    tracked_diff_sha256: Option<String>,
    profile: String,
}

impl Build {
    fn current() -> Self {
        Self {
            revision: option_env!("OAK_REVISION").map(String::from),
            dirty: option_env!("OAK_DIRTY").map(|dirty| dirty == "true"),
            tracked_diff_sha256: option_env!("OAK_TRACKED_DIFF").map(String::from),
            profile: env!("OAK_PROFILE").into(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Project {
    elapsed_ms: u64,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome {
    Finished(Analysis),
    Panicked,
    TimedOut,
    Killed { signal: i32 },
    Failed { exit_code: i32 },
    InvalidOutput,
}

impl Outcome {
    fn label(&self) -> &'static str {
        match self {
            Self::Finished(_) => "finished",
            Self::Panicked => "panicked",
            Self::TimedOut => "timed_out",
            Self::Killed { .. } => "killed",
            Self::Failed { .. } => "failed",
            Self::InvalidOutput => "invalid_output",
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Analysis {
    files: BTreeMap<String, ReadStatus>,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReadStatus {
    Read,
    InvalidUtf8,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Diagnostic {
    #[serde(flatten)]
    site: Site,
    message: String,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Site {
    file: String,
    // Half-open byte offsets in the file Oak parsed.
    start: u32,
    end: u32,
    code: String,
}
