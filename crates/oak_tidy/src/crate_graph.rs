//! Checks the workspace's crate graph with `cargo tree`.
//!
//! This keeps the embedded R session out of `oak_lsp` and `legacy_ide` by
//! rejecting `ark`, `harp` and `libr` anywhere in their dependency graphs. It
//! does not prohibit separate R processes. It also keeps `testing` features
//! out of release builds and `tree-sitter` out of `oak_lsp`'s direct
//! dependencies, and both the lazy type layer `oak_semantic` and the report layer
//! `oak_diagnostics` out of the eager layers `oak_index` and `oak_db`.

use std::collections::BTreeSet;
use std::env;
use std::path::PathBuf;
use std::process::Command;

/// `-e all` includes normal, build and dev-dependencies. Selecting both crates
/// checks their own dev-dependencies, which Cargo omits when they are only
/// dependencies of another crate. `--all-features` includes optional
/// dependencies enabled by features such as `testing`. `--target all` includes
/// dependencies for platforms other than the host.
const GRAPH_ARGS: [&str; 6] = ["--locked", "--all-features", "--target", "all", "-e", "all"];

#[test]
fn check_crate_graph() {
    let mut failures = Vec::new();

    check_absent(
        &["oak_lsp", "legacy_ide"],
        &["ark", "harp", "libr"],
        "`ark`, `harp` and `libr` provide the embedded R session.",
        &mut failures,
    );

    // Cargo rejects a cycle of normal dependencies but allows a dev-dependency
    // of `legacy_ide` on `oak_lsp`. The combined graph above has `oak_lsp` as a
    // root whether or not `legacy_ide` depends on it, so only a graph rooted at
    // `legacy_ide` alone can show the edge.
    check_absent(
        &["legacy_ide"],
        &["oak_lsp"],
        "`legacy_ide` sits below `oak_lsp` and must not depend on it, even for tests.",
        &mut failures,
    );

    // Dev-dependencies count too, so tests comparing the scan with the type
    // layer live in `oak_semantic`.
    check_absent(
        &["oak_index", "oak_db"],
        &["oak_semantic"],
        "Eager decisions never read lazy types: `oak_semantic` sits above the semantic index.",
        &mut failures,
    );

    // Tests of rendered reports live in `oak_diagnostics` and build their
    // databases with `oak_db`'s `testing` fixtures.
    check_absent(
        &["oak_index", "oak_db"],
        &["oak_diagnostics"],
        "Analysis records findings without wording: `oak_diagnostics` sits above them.",
        &mut failures,
    );

    check_release_features(&mut failures);
    check_oak_lsp_direct_dependencies(&mut failures);

    if !failures.is_empty() {
        panic!("Crate graph check failed:\n\n{}", failures.join("\n\n"));
    }
}

/// Records a failure, with the inverted tree that explains it, for each crate
/// in `forbidden` that is in the dependency graph of `roots`.
fn check_absent(roots: &[&str], forbidden: &[&str], reason: &str, failures: &mut Vec<String>) {
    let args = graph_args(roots);

    let tree = cargo_tree(&args, &["--prefix", "none", "--format", "{p}"]);
    let packages: BTreeSet<&str> = tree
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();

    for krate in forbidden {
        if !packages.contains(krate) {
            continue;
        }

        let inverted = cargo_tree(&args, &["--invert", krate]);
        failures.push(format!(
            "`{krate}` is in the dependency graph of {}. {reason} Its dependents:\n{inverted}",
            roots.join(" and "),
        ));
    }
}

fn graph_args(roots: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = GRAPH_ARGS.iter().map(|arg| arg.to_string()).collect();
    for root in roots {
        args.push("-p".to_string());
        args.push(root.to_string());
    }
    args
}

/// Records a failure for each workspace crate whose `testing` feature is on in
/// a build of the whole workspace without dev-dependencies, as release
/// workflows run `cargo build --release` on the workspace. A `testing` feature
/// changes server behavior (e.g. `oak_lsp` registers the `ark/testPanic*`
/// methods), so it may only be enabled through dev-dependencies.
fn check_release_features(failures: &mut Vec<String>) {
    let tree = cargo_tree(
        &[
            "--locked",
            "--workspace",
            "-e",
            "normal,build",
            "--target",
            "all",
        ],
        // A tab separates the package from its features because the package's
        // source path may contain spaces
        &["--prefix", "depth", "--format", "{p}\t{f}"],
    );

    let mut members = BTreeSet::new();
    let mut enabled = BTreeSet::new();

    for line in tree.lines() {
        let depth_len = line.chars().take_while(char::is_ascii_digit).count();
        let (depth, node) = line.split_at(depth_len);

        let Some((package, features)) = node.split_once('\t') else {
            continue;
        };
        let Some(name) = package.split_whitespace().next() else {
            continue;
        };

        // With `--workspace`, every member is a root of the tree
        if depth == "0" {
            members.insert(name);
        }

        // Repeated nodes end in ` (*)`
        let features = features.trim_end_matches(" (*)");
        if features.split(',').any(|feature| feature == "testing") {
            enabled.insert(name);
        }
    }

    for name in enabled.intersection(&members) {
        let inverted = cargo_tree(
            &[
                "--locked",
                "--workspace",
                "-e",
                "normal,build,features",
                "--target",
                "all",
            ],
            &["--invert", name],
        );
        failures.push(format!(
            "`{name}` has its `testing` feature enabled in a release build of the workspace. \
             Enable it only through dev-dependencies. Its dependents:\n{inverted}",
        ));
    }
}

/// Records a failure if `tree-sitter` is a direct dependency of `oak_lsp` of
/// any kind (normal, build or dev). Tree-sitter-based features go through
/// `legacy_ide`.
fn check_oak_lsp_direct_dependencies(failures: &mut Vec<String>) {
    let tree = cargo_tree(
        &[
            "--locked",
            "--all-features",
            "--target",
            "all",
            "-e",
            "all",
            "-p",
            "oak_lsp",
        ],
        &["--depth", "1", "--prefix", "depth", "--format", "{p}"],
    );

    let direct = tree
        .lines()
        .filter_map(|line| line.strip_prefix('1'))
        .filter_map(|node| node.split_whitespace().next());

    for name in direct {
        if name == "tree-sitter" {
            failures.push(
                "`tree-sitter` is a direct dependency of `oak_lsp`. \
                 Go through `legacy_ide` for tree-sitter-based features."
                    .to_string(),
            );
        }
    }
}

/// Runs `cargo tree` from the workspace root and returns its stdout. Panics if
/// `cargo` can't run or fails, since the graph can't be checked then.
fn cargo_tree<S: AsRef<str>>(args: &[S], output_args: &[&str]) -> String {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");

    let output = Command::new(&cargo)
        .arg("tree")
        .args(args.iter().map(AsRef::as_ref))
        .args(output_args)
        .current_dir(&workspace_root)
        .output();

    let output = match output {
        Ok(output) => output,
        Err(err) => panic!("Can't run `{}`: {err}", cargo.to_string_lossy()),
    };

    if !output.status.success() {
        panic!(
            "`cargo tree` failed with {}:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    String::from_utf8_lossy(&output.stdout).into_owned()
}
