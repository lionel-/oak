use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::process::Output;

use serde_json::Value;
use serde_json::json;
use tempfile::tempdir;

fn runner(corpus: impl AsRef<Path>, output: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oak_corpus"));
    command
        .current_dir("tests/fixtures")
        .arg("run")
        .arg(corpus.as_ref())
        .args([
            "--library",
            "library",
            "--exports",
            "exports.tsv",
            "--lazy-data",
            "lazy-data.tsv",
            "--output",
        ])
        .arg(output);
    command
}

fn run(corpus: impl AsRef<Path>, output: &Path) -> Value {
    assert!(runner(corpus, output).status().unwrap().success());
    read(output)
}

fn read(output: &Path) -> Value {
    serde_json::from_slice(&fs::read(output).unwrap()).unwrap()
}

fn compare(before: &Path, after: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oak_corpus"))
        .current_dir(before.parent().unwrap())
        .env("RUST_LIB_BACKTRACE", "0")
        .arg("compare")
        .arg(before)
        .arg(after)
        .output()
        .unwrap()
}

#[test]
fn controls() {
    let dir = tempdir().unwrap();
    let result = run("controls", &dir.path().join("controls.json"));
    let inputs = &result["observed"];
    assert_eq!(inputs["default_packages"], json!(["base"]));
    assert_eq!(inputs["libraries"][0]["dplyr"]["version"], "1.0");
    let projects = result["projects"].as_object().unwrap();
    assert_eq!(projects.len(), 5);
    for name in ["attach", "capture", "effects", "scope", "write"] {
        let project = &projects[&format!("set/{name}")];
        assert_eq!(project["outcome"], "finished");
        let diagnostics = project["diagnostics"].as_array().unwrap();
        if name != "effects" {
            assert!(diagnostics.is_empty());
            continue;
        }
        // Of these calls, only source triggers the current lint.
        assert_eq!(diagnostics.len(), 1);
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic["code"], "inherited-shadow");
        assert_eq!(diagnostic["file"], "set/effects/h.R");
        assert_eq!(diagnostic["start"], 0);
        assert_eq!(diagnostic["end"], r#"source("more.R")"#.len());
    }
}

#[test]
fn stopping_profile_is_not_run() {
    let dir = tempdir().unwrap();
    let output = dir.path().join("profile.json");
    let marker = dir.path().join("started");
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    // Catch even an R invocation that skips profiles or ignores its exit status.
    #[cfg(unix)]
    for name in ["R", "Rscript"] {
        let path = bin.join(name);
        fs::write(&path, "#!/bin/sh\n: > \"$OAK_R_MARKER\"\nexit 1\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let status = runner("profile", &output)
        .env("R_HOME", dir.path())
        .env("PATH", bin)
        .env("OAK_R_MARKER", &marker)
        .status()
        .unwrap();
    assert!(!marker.exists());
    assert!(status.success());
    let result = read(&output);
    assert!(result["observed"]["files"]["set/stop/.Rprofile"].is_string());
    let project = &result["projects"]["set/stop"];
    assert_eq!(project["outcome"], "finished");
    let diagnostics = project["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["file"], "set/stop/main.R");
    assert_eq!(diagnostics[0]["code"], "uninstalled-package");
}

#[test]
fn compare_self_and_different_build() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("before.json");
    let after = dir.path().join("after.json");
    let mut result = run("controls", &before);
    result["build"]["revision"] = json!("another revision");
    result["requested"]["corpus"] = json!("elsewhere");
    result["projects"]["set/effects"]["elapsed_ms"] = json!(9999);
    fs::write(&after, result.to_string()).unwrap();
    for other in [&before, &after] {
        let output = compare(&before, other);
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn compare_refuses_changed_inputs() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("before.json");
    let after = dir.path().join("after.json");
    let root = dir.path().join("corpus");
    fs::create_dir_all(root.join("set/project")).unwrap();
    for (name, output) in [("a", &before), ("b", &after)] {
        fs::write(root.join("set/project/main.R"), name).unwrap();
        run(&root, output);
    }
    let output = compare(&before, &after);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"Error: Observed inputs differ: file set/project/main.R\n"
    );
}

#[test]
fn compare_refuses_changed_metadata_and_facts() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("before.json");
    let after = dir.path().join("after.json");
    let library = dir.path().join("library");
    let exports = dir.path().join("exports.tsv");
    fs::create_dir_all(library.join("base/Meta")).unwrap();
    fs::write(library.join("base/Meta/package.rds"), "").unwrap();
    fs::write(
        library.join("base/DESCRIPTION"),
        "Package: base\nVersion: 1.0\n",
    )
    .unwrap();
    for (name, output) in [("a", &before), ("b", &after)] {
        fs::write(library.join("base/NAMESPACE"), format!("export({name})\n")).unwrap();
        fs::write(&exports, format!("base\t{name}\n")).unwrap();
        let status = Command::new(env!("CARGO_BIN_EXE_oak_corpus"))
            .args(["run", "tests/fixtures/profile", "--library"])
            .arg(&library)
            .arg("--exports")
            .arg(&exports)
            .arg("--output")
            .arg(output)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let output = compare(&before, &after);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"Error: Observed inputs differ: library 1 package base, export facts\n"
    );
}

#[test]
fn compare_excludes_crashed_project() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("before.json");
    let after = dir.path().join("after.json");
    let mut result = run("controls", &before);
    result["projects"]["set/effects"] = json!({"outcome": "panicked", "elapsed_ms": 1});
    fs::write(&after, result.to_string()).unwrap();
    let output = compare(&after, &after);
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    let output = compare(&after, &before);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        output.stdout,
        b"Outcomes:\nset/effects: panicked -> finished\n"
    );

    result["projects"]["set/attach"]["diagnostics"] = json!([{
        "file": "set/attach/main.R", "start": 0, "end": 14, "code": "another", "message": "added"
    }]);
    fs::write(&after, result.to_string()).unwrap();
    let output = compare(&before, &after);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!(
            "Outcomes:\nset/effects: finished -> panicked\n",
            "another: 0 -> 1\n",
            "+ set/attach/main.R:0..14 another: \"added\"\n",
        )
    );
}

#[test]
fn compare_matches_by_site_and_preserves_duplicates() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("before.json");
    let after = dir.path().join("after.json");
    let mut result = run("controls", &before);
    let diagnostic = |start, code, message| {
        json!({
            "file": "set/effects/h.R", "start": start, "end": 16, "code": code, "message": message,
        })
    };
    for (path, start, message) in [(&before, 1, "old"), (&after, 2, "new")] {
        result["projects"]["set/effects"]["diagnostics"] = json!([
            diagnostic(0, "first", "unchanged"),
            diagnostic(0, "first", message),
            diagnostic(0, "first", if start == 1 { "aaa" } else { "zzz" }),
            diagnostic(start, "second", "moved"),
        ]);
        fs::write(path, result.to_string()).unwrap();
    }
    let output = compare(&before, &after);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!(
            "first: 3 -> 3\n",
            "second: 1 -> 1\n",
            "~ set/effects/h.R:0..16 first: \"aaa\" -> \"new\"\n",
            "~ set/effects/h.R:0..16 first: \"old\" -> \"zzz\"\n",
            "- set/effects/h.R:1..16 second: \"moved\"\n",
            "+ set/effects/h.R:2..16 second: \"moved\"\n",
        )
    );
}

#[test]
fn compare_execution_and_timeouts() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("before.json");
    let after = dir.path().join("after.json");
    let mut left = run("profile", &before);
    assert!(
        runner("profile", &after)
            .args(["--jobs", "1", "--timeout-seconds", "90"])
            .status()
            .unwrap()
            .success()
    );
    let output = compare(&before, &after);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        output.stdout,
        b"Execution: jobs 4 -> 1, timeout 60s -> 90s\n"
    );
    left["projects"]["set/stop"]["elapsed_ms"] = json!(17);
    fs::write(&before, left.to_string()).unwrap();
    left["projects"]["set/stop"] = json!({"outcome":"timed_out", "elapsed_ms":60001});
    fs::write(&after, left.to_string()).unwrap();
    let output = compare(&before, &after);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        output.stdout,
        b"Outcomes:\nset/stop: finished (17 ms) -> timed_out (60001 ms)\n"
    );
    let output = compare(&after, &after);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        output.stdout,
        b"Outcomes:\nset/stop: timed_out (60001 ms) -> timed_out (60001 ms)\n"
    );
}

#[test]
fn compare_detects_ignored_file_with_identical_manifest() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("before.json");
    let after = dir.path().join("after.json");
    let corpus = dir.path().join("corpus");
    let project = corpus.join("set/project");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir(dir.path().join(".git")).unwrap();
    fs::write(project.join(".gitignore"), "extra.R\n").unwrap();
    fs::write(project.join("extra.R"), "library(missing)\n").unwrap();
    fs::write(project.join("main.R"), "library(another)\n").unwrap();
    run(&corpus, &before);
    // An ancestor .ignore can override the project's .gitignore without
    // changing any bytes inside the corpus.
    fs::write(dir.path().join(".ignore"), "!extra.R\n").unwrap();
    run(&corpus, &after);
    let output = compare(&before, &after);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        output.stdout,
        b"Analyzed files:\nset/project: set/project/extra.R: not analyzed -> read\n"
    );
}

#[test]
fn invalid_utf8_is_not_an_empty_script() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("before.json");
    let after = dir.path().join("after.json");
    let corpus = dir.path().join("corpus");
    let project = corpus.join("set/project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("latin.R"), b"library(missing) # \xff\n").unwrap();
    fs::write(project.join("empty.R"), "").unwrap();
    let output = runner(&corpus, &before).output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        b"1 projects\nfinished: 1\nFiles read as empty (invalid UTF-8): 1\n"
    );
    let mut report = read(&before);
    let files = &mut report["projects"]["set/project"]["files"];
    assert_eq!(
        *files,
        json!({"set/project/empty.R":"read", "set/project/latin.R":"invalid_utf8"})
    );
    files["set/project/latin.R"] = json!("read");
    fs::write(&after, report.to_string()).unwrap();
    let output = compare(&before, &after);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        output.stdout,
        b"Analyzed files:\nset/project: set/project/latin.R: invalid UTF-8 -> read\n"
    );
}

#[test]
fn compare_rejects_bad_reports() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("before.json");
    let after = dir.path().join("after.json");
    let mut result = run("profile", &before);
    assert_eq!(compare(&before, &after).status.code(), Some(2));
    result["projects"] = json!({});
    fs::write(&after, result.to_string()).unwrap();
    assert_eq!(compare(&before, &after).status.code(), Some(2));
    let mut result = read(&before);
    result["observed_sha256"] = json!("bad");
    fs::write(&after, result.to_string()).unwrap();
    assert_eq!(compare(&before, &after).status.code(), Some(2));
}

#[cfg(unix)]
#[test]
fn reject_corpus_and_library_links_but_not_unrelated_package_links() {
    let dir = tempdir().unwrap();
    let library = dir.path().join("library");
    let package = library.join("example");
    let output = dir.path().join("report.json");
    let run_library = || {
        runner("profile", &output)
            .arg("--library")
            .arg(&library)
            .output()
            .unwrap()
    };
    fs::create_dir(&library).unwrap();
    symlink(dir.path(), &package).unwrap();
    assert!(!run_library().status.success());
    fs::remove_file(&package).unwrap();
    fs::create_dir_all(package.join("Meta")).unwrap();
    fs::write(
        package.join("DESCRIPTION"),
        "Package: example\nVersion: 1\n",
    )
    .unwrap();
    fs::write(package.join("Meta/package.rds"), "").unwrap();
    symlink(dir.path(), package.join("doc")).unwrap();
    assert!(run_library().status.success());
    symlink(package.join("DESCRIPTION"), package.join("NAMESPACE")).unwrap();
    assert!(!run_library().status.success());
    let corpus = dir.path().join("corpus");
    fs::create_dir_all(corpus.join("set/project")).unwrap();
    symlink(dir.path(), corpus.join("set/project/link")).unwrap();
    assert!(!runner(&corpus, &output).output().unwrap().status.success());
}

#[test]
fn drain_large_worker_stdout() {
    let dir = tempdir().unwrap();
    let corpus = dir.path().join("corpus");
    fs::create_dir_all(corpus.join("set/project")).unwrap();
    let text = (0..600)
        .map(|index| format!("library(missing{index})\n"))
        .collect::<String>();
    fs::write(corpus.join("set/project/main.R"), text).unwrap();
    let output = dir.path().join("report.json");
    let report = run(corpus, &output);
    let diagnostics = &report["projects"]["set/project"]["diagnostics"];
    assert_eq!(diagnostics.as_array().unwrap().len(), 600);
    assert!(serde_json::to_vec(diagnostics).unwrap().len() > 64 * 1024);
}
