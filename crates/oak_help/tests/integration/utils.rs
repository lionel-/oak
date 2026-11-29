use std::path::Path;
use std::path::PathBuf;

use aether_r_process::RunOptions;
use oak_help::InstalledPackage;
use oak_package_metadata::description::Description;

pub(crate) const FIXTURE: &str = "helpfixture";

/// A file whose presence in the installed fixture's directory makes its
/// `.onLoad()` fail
pub(crate) const FAIL_LOAD_MARKER: &str = "fail-load";

/// On Windows, Git's `which` returns POSIX paths that `Command::new()` cannot
/// resolve. Use `where` for native paths.
pub(crate) fn find_r() -> PathBuf {
    let output = std::process::Command::new(if cfg!(windows) { "where" } else { "which" })
        .arg("R")
        .output()
        .unwrap_or_else(|err| panic!("Failed to find R: {err}"));
    assert!(output.status.success());

    PathBuf::from(
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .lines()
            .next()
            .unwrap(),
    )
}

/// A nonexistent executable path so tests fail if a call tries to start R.
pub(crate) fn no_r() -> PathBuf {
    PathBuf::from("/nonexistent/bin/R")
}

/// Evaluate `code` in R with `--vanilla` and return its stdout.
pub(crate) fn run_r(r: &Path, code: &str) -> String {
    let output = aether_r_process::run_text(r, code, &RunOptions::default()).unwrap();
    if !output.status.success() {
        eprintln!("{}", String::from_utf8_lossy(&output.stderr));
    }
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

/// R's `.Library`, the library of base and recommended packages.
pub(crate) fn base_library(r: &Path) -> PathBuf {
    PathBuf::from(run_r(r, "cat(normalizePath(.Library, '/'))"))
}

pub(crate) fn r_path(r: &Path, path: &Path) -> String {
    run_r(
        r,
        &format!("cat(normalizePath('{}', '/'))", forward_slashes(path)),
    )
}

/// The identity of the package installed at `dir`, read from its `DESCRIPTION`.
pub(crate) fn installed_package(dir: &Path) -> InstalledPackage {
    let contents = std::fs::read_to_string(dir.join("DESCRIPTION")).unwrap();
    let description = Description::parse(&contents).unwrap();
    InstalledPackage::new(
        dir.parent().unwrap().to_path_buf(),
        description.name,
        description.version,
        description.built.unwrap(),
    )
    .unwrap()
}

/// Install the fixture package into `library`.
///
/// - `plain` has no `\Sexpr`.
/// - `libs` prints `.libPaths()` between `LIBS|` and `|END` at render time.
/// - `broken` has a render-stage `\Sexpr` that changes the library paths and
///   the working directory, then fails. It renders before `libs`, which shows
///   whether the paths were restored.
/// - `attached` prints whether the fixture is on the search path between
///   `ATTACHED|` and `|END` at render time.
/// - `dots` lives in `dots..Rd`, whose stem is `dots.`.
///
/// The fixture's `.onLoad()` fails when its installed directory contains
/// [`FAIL_LOAD_MARKER`].
pub(crate) fn install_fixture(r: &Path, library: &Path) -> InstalledPackage {
    install_fixture_build(
        r,
        library,
        "1.0.0",
        "A topic without render-stage code.",
        &[],
    )
}

/// Install a build of the fixture package with this version, this description
/// in its `plain` topic, and extra topics given as Rd file names and contents
pub(crate) fn install_fixture_build(
    r: &Path,
    library: &Path,
    version: &str,
    plain_description: &str,
    extra_topics: &[(&str, &str)],
) -> InstalledPackage {
    let source = tempfile::TempDir::new().unwrap();
    let source = source.path().join(FIXTURE);
    let man = source.join("man");
    std::fs::create_dir_all(&man).unwrap();
    std::fs::create_dir_all(source.join("R")).unwrap();

    std::fs::write(
        source.join("DESCRIPTION"),
        format!(
            "Package: helpfixture
Version: {version}
Title: Help Fixture
Description: Fixture for help rendering tests.
Author: Posit
Maintainer: Posit <noreply@posit.co>
License: MIT
Encoding: UTF-8
"
        ),
    )
    .unwrap();
    std::fs::write(source.join("NAMESPACE"), "export(plain)\n").unwrap();
    std::fs::write(
        source.join("R").join("plain.R"),
        "plain <- function() NULL\n",
    )
    .unwrap();
    std::fs::write(
        source.join("R").join("zzz.R"),
        format!(
            r#".onLoad <- function(libname, pkgname) {{
    if (file.exists(file.path(libname, pkgname, "{FAIL_LOAD_MARKER}"))) {{
        stop("load failed on purpose")
    }}
}}
"#
        ),
    )
    .unwrap();

    std::fs::write(
        man.join("plain.Rd"),
        format!(
            r"\name{{plain}}
\alias{{plain}}
\title{{Plain topic}}
\description{{{plain_description}}}
\usage{{plain()}}
"
        ),
    )
    .unwrap();
    std::fs::write(
        man.join("libs.Rd"),
        r#"\name{libs}
\alias{libs}
\title{Library paths}
\description{\Sexpr[stage=render,results=text]{paste0("LIBS|", paste(.libPaths(), collapse = "|"), "|END")}}
"#,
    )
    .unwrap();
    std::fs::write(
        man.join("broken.Rd"),
        r#"\name{broken}
\alias{broken}
\title{Broken topic}
\description{\Sexpr[stage=render,results=text]{.libPaths(tempdir()); setwd(tempdir()); stop("broken on purpose")}}
"#,
    )
    .unwrap();
    std::fs::write(
        man.join("attached.Rd"),
        r#"\name{attached}
\alias{attached}
\title{Attached}
\description{\Sexpr[stage=render,results=text]{paste0("ATTACHED|", "package:helpfixture" \%in\% search(), "|END")}}
"#,
    )
    .unwrap();
    std::fs::write(
        man.join("dots..Rd"),
        r"\name{dots}
\alias{dots}
\title{Dots topic}
\description{A topic in a file whose name has two dots.}
",
    )
    .unwrap();
    for (file, contents) in extra_topics {
        std::fs::write(man.join(file), contents).unwrap();
    }

    install_source(r, library, &source);

    installed_package(&library.join(FIXTURE))
}

/// Install the source package at `source` into `library`.
pub(crate) fn install_source(r: &Path, library: &Path, source: &Path) {
    run_r(
        r,
        &format!(
            "install.packages('{source}', lib = '{library}', repos = NULL, type = 'source', quiet = TRUE)",
            source = forward_slashes(source),
            library = forward_slashes(library),
        ),
    );
}

/// Use forward slashes so R does not interpret Windows path separators as escapes.
pub(crate) fn forward_slashes(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// The library paths used during rendering, as printed by the fixture's `libs` topic.
pub(crate) fn rendered_library_paths(html: &str) -> Vec<String> {
    let start = html.find("LIBS|").unwrap() + "LIBS|".len();
    let end = start + html[start..].find("|END").unwrap();
    html[start..end].split('|').map(String::from).collect()
}

/// Staging directories left in a cache root
pub(crate) fn staging_dirs(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".staging-")
        })
        .collect()
}

/// Rewrite one field of an installed package's `DESCRIPTION`, standing in for a
/// reinstall, and return the new identity
pub(crate) fn rewrite_description(
    package: &InstalledPackage,
    old: &str,
    new: &str,
) -> InstalledPackage {
    let path = package.dir().join("DESCRIPTION");
    let description = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, description.replace(old, new)).unwrap();
    installed_package(&package.dir())
}

/// An executable that runs R, then copies `from` over `to`, standing in for a
/// reinstall that lands after R produced its output
#[cfg(unix)]
pub(crate) fn r_then_copying(r: &Path, bin: &Path, from: &Path, to: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let wrapper = bin.join("R");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             '{r}' \"$@\"\n\
             status=$?\n\
             cp '{from}' '{to}'\n\
             exit $status\n",
            r = r.display(),
            from = from.display(),
            to = to.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    wrapper
}

/// An executable that runs R with the environment variable `assignment`, such
/// as `LC_ALL=C`
#[cfg(unix)]
pub(crate) fn r_with_env(r: &Path, bin: &Path, assignment: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let wrapper = bin.join("R");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n{assignment} exec '{r}' \"$@\"\n",
            r = r.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    wrapper
}
