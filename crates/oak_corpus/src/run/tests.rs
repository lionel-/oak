use std::env;
use std::fs;
use std::future::pending;
use std::path::Path;
use std::process;

use clap::Parser;
use tempfile::tempdir;
use tokio::process::Command;

use super::Options;
use super::STDERR_LIMIT;
use super::read_tail;
use super::supervise;
use crate::Command as Cli;
use crate::Outcome;
use crate::Report;

fn options(root: &Path, projects: &[&str]) -> Options {
    let corpus = root.join("corpus");
    for project in projects {
        fs::create_dir_all(corpus.join("set").join(project)).unwrap();
    }
    let Cli::Run(options) = Cli::parse_from([
        "oak_corpus",
        "run",
        corpus.to_str().unwrap(),
        "--library",
        "tests/fixtures/library",
        "--output",
        root.join("report.json").to_str().unwrap(),
        "--jobs",
        "1",
    ]) else {
        panic!("Expected run options");
    };
    options
}

// Re-enter this test as a worker so failure injection doesn't add special
// scripts, environment variables or commands to the real runner.
#[tokio::test]
async fn worker_failures() {
    const MODE: &str = "OAK_CORPUS_TEST_WORKER";
    match env::var(MODE).as_deref() {
        Ok("set/a") => panic!("worker panic"),
        Ok("set/b") => pending::<()>().await,
        Ok("set/c") => process::exit(1),
        Ok("set/d") => process::exit(2),
        _ => {},
    }
    let run = async |projects: &[&str], timeout_seconds| -> Report {
        let dir = tempdir().unwrap();
        let mut options = options(dir.path(), projects);
        options.execution.timeout_seconds = timeout_seconds;
        supervise(options, |_, project| {
            let mut command = Command::new(env::current_exe().unwrap());
            command
                .args(["--exact", "run::tests::worker_failures"])
                .env(MODE, project);
            command
        })
        .await
        .unwrap();
        serde_json::from_slice(&fs::read(dir.path().join("report.json")).unwrap()).unwrap()
    };
    let report = run(&["a", "c", "d"], 30).await;
    assert_eq!(report.projects["set/a"].outcome, Outcome::Panicked);
    assert_eq!(report.projects["set/c"].outcome, Outcome::Failed {
        exit_code: 1
    });
    assert_eq!(report.projects["set/d"].outcome, Outcome::Failed {
        exit_code: 2
    });

    let report = run(&["b"], 1).await;
    assert_eq!(report.execution.timeout_seconds, 1);
    assert_eq!(report.projects["set/b"].outcome, Outcome::TimedOut);
}

#[cfg(unix)]
#[tokio::test]
async fn signal_and_truncated_json_do_not_lose_other_results() {
    let dir = tempdir().unwrap();
    let options = options(dir.path(), &["a", "b", "c"]);
    supervise(options, |_, project| {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(match project {
            "set/a" => "kill -KILL $$",
            "set/b" => r#"printf '{"files":'"#,
            "set/c" => r#"printf '{"files":{},"diagnostics":[]}'"#,
            _ => panic!("Unexpected worker"),
        });
        command
    })
    .await
    .unwrap();
    let report: Report =
        serde_json::from_slice(&fs::read(dir.path().join("report.json")).unwrap()).unwrap();
    assert_eq!(report.projects["set/a"].outcome, Outcome::Killed {
        signal: 9
    });
    assert_eq!(report.projects["set/b"].outcome, Outcome::InvalidOutput);
    assert!(matches!(
        report.projects["set/c"].outcome,
        Outcome::Finished(_)
    ));
}

#[tokio::test]
async fn preflight_errors_start_no_workers() {
    let dir = tempdir().unwrap();
    let facts = dir.path().join("facts.tsv");
    let output = dir.path().join("report.json");
    fs::write(&output, "previous result").unwrap();
    for row in ["no tab", "missing\tname", "base\tname\textra"] {
        fs::write(&facts, row).unwrap();
        let mut options = options(dir.path(), &["one"]);
        options.fixture.exports.push(facts.clone());
        let result = supervise(options, |_, _| panic!("unexpected worker")).await;
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&output).unwrap(), "previous result");
    }
    let mut options = options(dir.path(), &["one"]);
    options.output = dir.path().join("missing/report.json");
    assert!(
        supervise(options, |_, _| panic!("unexpected worker"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn keep_only_the_end_of_worker_stderr() {
    let mut bytes = vec![b'x'; 10 * STDERR_LIMIT];
    bytes.extend_from_slice(b"the last line\n");
    let mut tail = Vec::new();
    read_tail(&bytes[..], &mut tail).await.unwrap();
    assert_eq!(tail, &bytes[bytes.len() - STDERR_LIMIT..]);
}
