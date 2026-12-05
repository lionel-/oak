use std::fs;
use std::path::Path;
use std::path::PathBuf;

use crate::find_pin;
use crate::installations::strip_verbatim_prefix;
use crate::installations::Installation;
use crate::installations::Installations;
use crate::pins::rig_lock_spec;
use crate::Pin;
use crate::PinSpec;
use crate::PinTool;
use crate::PinWarning;
use crate::ProjectPin;
use crate::RMinor;
use crate::RRange;
use crate::RVersion;
use crate::VersionPin;

fn v(text: &str) -> RVersion {
    RVersion::parse(text).unwrap()
}

fn exact(text: &str) -> PinSpec {
    PinSpec::exact(v(text))
}

fn minor(major: u32, minor: u32) -> PinSpec {
    PinSpec::minor(RMinor::new(major, minor))
}

fn range(text: &str) -> PinSpec {
    PinSpec::Range(RRange::parse(text).unwrap())
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

// Ranges and compatibility

#[test]
fn test_range_bounds() {
    let spec = range(">= 4.5, < 4.7");
    assert!(spec.accepts(v("4.5.0")));
    assert!(spec.accepts(v("4.6.9")));
    assert!(!spec.accepts(v("4.7.0")));
    assert!(!spec.accepts(v("4.4.9")));

    let spec = range("> 4.5.0");
    assert!(!spec.accepts(v("4.5.0")));
    assert!(spec.accepts(v("4.5.1")));

    let spec = range("<= 4.6.0");
    assert!(spec.accepts(v("4.6.0")));
    assert!(!spec.accepts(v("4.6.1")));

    let spec = range("== 4.5.1");
    assert!(spec.accepts(v("4.5.1")));
    assert!(!spec.accepts(v("4.5.2")));
}

// rig compares component vectors, so `4.5` sorts after every `4.4.x` and
// before `4.5.0`, and `4.5.1.1` sorts between `4.5.1` and `4.5.2`.
#[test]
fn test_range_component_precision_matches_rig() {
    let spec = range("> 4.5");
    assert!(spec.accepts(v("4.5.0")));
    assert!(!spec.accepts(v("4.4.9")));

    let spec = range("<= 4.5");
    assert!(!spec.accepts(v("4.5.0")));
    assert!(spec.accepts(v("4.4.9")));

    let spec = range("< 4.5");
    assert!(!spec.accepts(v("4.5.0")));
    assert!(spec.accepts(v("4.4.9")));

    let spec = range("= 4.5");
    assert!(!spec.accepts(v("4.5.0")));
    assert!(!spec.accepts(v("4.5.1")));

    let spec = range(">= 4.5.1.1");
    assert!(!spec.accepts(v("4.5.1")));
    assert!(spec.accepts(v("4.5.2")));

    let spec = range("<= 4.5.1.1");
    assert!(spec.accepts(v("4.5.1")));
    assert!(!spec.accepts(v("4.5.2")));

    let spec = range(">= 4.5-1");
    assert!(spec.accepts(v("4.5.1")));
    assert!(!spec.accepts(v("4.5.0")));
}

#[test]
fn test_range_double_operators() {
    let spec = range(">> 4.5.0");
    assert!(!spec.accepts(v("4.5.0")));
    assert!(spec.accepts(v("4.5.1")));

    let spec = range("<< 4.6.0");
    assert!(spec.accepts(v("4.5.9")));
    assert!(!spec.accepts(v("4.6.0")));

    let spec = range(">> 4.5");
    assert!(spec.accepts(v("4.5.0")));
    assert!(!spec.accepts(v("4.4.9")));
}

#[test]
fn test_range_caret_tilde_and_bare() {
    let caret = range("^4.5");
    assert!(caret.accepts(v("4.9.0")));
    assert!(!caret.accepts(v("5.0.0")));
    assert!(!caret.accepts(v("4.4.0")));

    let bare = range("4.5.1");
    assert!(bare.accepts(v("4.6.0")));
    assert!(!bare.accepts(v("4.5.0")));

    let tilde = range("~4.5.1");
    assert!(tilde.accepts(v("4.5.3")));
    assert!(!tilde.accepts(v("4.5.0")));
    assert!(!tilde.accepts(v("4.6.0")));

    let tilde_major = range("~4");
    assert!(tilde_major.accepts(v("4.9.9")));
    assert!(!tilde_major.accepts(v("5.0.0")));

    let any = range("*");
    assert!(any.accepts(v("3.6.3")));
}

#[test]
fn test_range_rejects_garbage() {
    assert_eq!(RRange::parse(">= release"), None);
    assert_eq!(RRange::parse("!= 4.5"), None);
    // As in rig, `*` and the empty requirement only stand alone.
    assert_eq!(RRange::parse(">= 4.5,"), None);
    assert_eq!(RRange::parse(">= 4.5, *"), None);
    assert!(range("").accepts(v("3.6.3")));
}

#[test]
fn test_compatibility() {
    assert!(minor(4, 5).is_compatible_with(&exact("4.5.1")));
    assert!(!exact("4.5.1").is_compatible_with(&exact("4.5.2")));
    assert!(range(">= 4.5").is_compatible_with(&exact("4.6.0")));
    assert!(!range(">= 4.5, < 4.6").is_compatible_with(&minor(4, 6)));
    assert!(!range(">= 4.6, < 4.5").is_compatible_with(&range("*")));
}

// Pin files

#[test]
fn test_renv_exact() {
    let root = tempfile::tempdir().unwrap();
    let lock = root.path().join("renv.lock");
    write(&lock, r#"{"R": {"Version": "4.4.1", "Repositories": []}}"#);

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found, ProjectPin {
        pin: Pin {
            spec: exact("4.4.1"),
            tool: PinTool::Renv,
            file: lock,
        },
        conflicts: vec![],
    });
}

#[test]
fn test_rv_manifest_minor() {
    let root = tempfile::tempdir().unwrap();
    let manifest = root.path().join("rproject.toml");
    write(&manifest, "[project]\nname = \"p\"\nr_version = \"4.5\"\n");

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.spec, minor(4, 5));
    assert_eq!(found.pin.tool, PinTool::Rv);
    assert_eq!(found.pin.file, manifest);
}

#[test]
fn test_rv_manifest_refines_lock() {
    let root = tempfile::tempdir().unwrap();
    let manifest = root.path().join("rproject.toml");
    write(
        &manifest,
        "[project]\nname = \"p\"\nr_version = \"4.4.1\"\n",
    );
    write(
        &root.path().join("rv.lock"),
        "version = 2\nr_version = \"4.4\"\n",
    );

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.spec, exact("4.4.1"));
    assert_eq!(found.pin.file, manifest);
}

#[test]
fn test_rv_lock_beats_disagreeing_manifest() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("rproject.toml"),
        "[project]\nname = \"p\"\nr_version = \"4.5.1\"\n",
    );
    let lock = root.path().join("rv.lock");
    write(&lock, "version = 2\nr_version = \"4.4\"\n");

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.spec, minor(4, 4));
    assert_eq!(found.pin.file, lock);
}

#[test]
fn test_rig_manifest_range() {
    let root = tempfile::tempdir().unwrap();
    let manifest = root.path().join("rproj.toml");
    write(
        &manifest,
        "[dependencies]\nR = \">= 4.5, < 4.7\"\ndplyr = \"*\"\n",
    );

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.spec, range(">= 4.5, < 4.7"));
    assert_eq!(found.pin.tool, PinTool::Rig);
    assert_eq!(found.pin.file, manifest);
    assert_eq!(found.pin.spec.to_string(), ">= 4.5, < 4.7");
}

#[test]
fn test_rig_manifest_detailed_requirement() {
    let root = tempfile::tempdir().unwrap();
    let manifest = root.path().join("rproj.toml");
    write(&manifest, "[dependencies]\nR = { version = \">= 4.5\" }\n");

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.spec, range(">= 4.5"));
    assert_eq!(found.pin.tool, PinTool::Rig);

    // Without a `version`, rig accepts any R.
    write(&manifest, "[dependencies]\nR = { attach = true }\n");
    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.spec, range("*"));
}

#[test]
fn test_rig_manifest_list_beats_requirement() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("rproj.toml"),
        "[dependencies]\nR = \">= 4.0\"\n\n[tool.rig]\nr-versions = [\"4.5\", \"4.6.1\", \"release\"]\n",
    );

    let found = find_pin(root.path(), root.path()).unwrap();
    let expected = PinSpec::OneOf(vec![
        VersionPin::Minor(RMinor::new(4, 5)),
        VersionPin::Exact(v("4.6.1")),
    ]);
    assert_eq!(found.pin.spec, expected);
    assert_eq!(found.pin.spec.to_string(), "4.5 or 4.6.1");
}

#[test]
fn test_rig_lock_beats_manifest() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("rproj.toml"),
        "[dependencies]\nR = \">= 4.6\"\n",
    );
    let lock = root.path().join("rproj.lock");
    write(
        &lock,
        "version = 7\n\n[[targets]]\nr_version = \"4.5.2\"\nplatform = \"source\"\n",
    );

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.spec, exact("4.5.2"));
    assert_eq!(found.pin.file, lock);
}

#[test]
fn test_malformed_rig_lock_falls_back_to_manifest() {
    let root = tempfile::tempdir().unwrap();
    let manifest = root.path().join("rproj.toml");
    write(&manifest, "[dependencies]\nR = \">= 4.6\"\n");
    write(&root.path().join("rproj.lock"), "this is [not toml");

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.spec, range(">= 4.6"));
    assert_eq!(found.pin.file, manifest);
}

#[test]
fn test_rig_lock_targets_for_host() {
    let lock = "version = 7\n\
        [[targets]]\nr_version = \"4.5.2\"\nplatform = \"aarch64-apple-darwin\"\n\
        [[targets]]\nr_version = \"4.5.1\"\nplatform = \"x86_64-unknown-linux-gnu\"\n\
        [[targets]]\nr_version = \"4.6.0\"\nplatform = \"arm64-apple-darwin20\"\n";
    let table: toml::Table = lock.parse().unwrap();

    assert_eq!(
        rig_lock_spec(&table, "aarch64", "macos"),
        Some(PinSpec::OneOf(vec![
            VersionPin::Exact(v("4.5.2")),
            VersionPin::Exact(v("4.6.0")),
        ]))
    );
    assert_eq!(
        rig_lock_spec(&table, "x86_64", "linux"),
        Some(exact("4.5.1"))
    );
    // No target fits, so all of them count.
    assert_eq!(
        rig_lock_spec(&table, "x86_64", "windows"),
        Some(PinSpec::OneOf(vec![
            VersionPin::Exact(v("4.5.2")),
            VersionPin::Exact(v("4.5.1")),
            VersionPin::Exact(v("4.6.0")),
        ]))
    );
}

#[test]
fn test_tool_order_agreeing() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("rproj.lock"),
        "version = 7\n[[targets]]\nr_version = \"4.5.1\"\nplatform = \"source\"\n",
    );
    write(
        &root.path().join("rproject.toml"),
        "[project]\nname = \"p\"\nr_version = \"4.5\"\n",
    );
    write(
        &root.path().join("renv.lock"),
        r#"{"R": {"Version": "4.5.1"}}"#,
    );

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.tool, PinTool::Rig);
    assert_eq!(found.conflicts, vec![]);
}

#[test]
fn test_tool_order_disagreeing() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("rproject.toml"),
        "[project]\nname = \"p\"\nr_version = \"4.6\"\n",
    );
    let renv = root.path().join("renv.lock");
    write(&renv, r#"{"R": {"Version": "4.5.1"}}"#);

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.tool, PinTool::Rv);
    assert_eq!(found.pin.spec, minor(4, 6));
    assert_eq!(found.conflicts, vec![found.pin.clone(), Pin {
        spec: exact("4.5.1"),
        tool: PinTool::Renv,
        file: renv,
    }]);
}

#[test]
fn test_conflict_between_pins_other_than_the_chosen_one() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("rproj.toml"),
        "[dependencies]\nR = \">= 4.3\"\n",
    );
    let rv = root.path().join("rproject.toml");
    write(&rv, "[project]\nname = \"p\"\nr_version = \"4.4\"\n");
    let renv = root.path().join("renv.lock");
    write(&renv, r#"{"R": {"Version": "4.5.2"}}"#);

    let found = find_pin(root.path(), root.path()).unwrap();
    assert_eq!(found.pin.tool, PinTool::Rig);
    assert_eq!(found.conflicts, vec![
        Pin {
            spec: minor(4, 4),
            tool: PinTool::Rv,
            file: rv,
        },
        Pin {
            spec: exact("4.5.2"),
            tool: PinTool::Renv,
            file: renv,
        },
    ]);
}

#[test]
fn test_nested_inherits_parent_pin() {
    let root = tempfile::tempdir().unwrap();
    let lock = root.path().join("renv.lock");
    write(&lock, r#"{"R": {"Version": "4.4.1"}}"#);
    let nested = root.path().join("analysis").join("deep");
    write(&nested.join(".Renviron"), "");

    let found = find_pin(&nested, root.path()).unwrap();
    assert_eq!(found.pin.file, lock);
}

#[test]
fn test_nested_pin_overrides_parent() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("renv.lock"),
        r#"{"R": {"Version": "4.4.1"}}"#,
    );
    let nested = root.path().join("sub");
    let lock = nested.join("renv.lock");
    write(&lock, r#"{"R": {"Version": "4.5.0"}}"#);

    let found = find_pin(&nested, root.path()).unwrap();
    assert_eq!(found.pin.spec, exact("4.5.0"));
    assert_eq!(found.pin.file, lock);
}

#[test]
fn test_malformed_nested_pin_inherits_parent_pin() {
    let root = tempfile::tempdir().unwrap();
    let lock = root.path().join("renv.lock");
    write(&lock, r#"{"R": {"Version": "4.4.1"}}"#);
    let nested = root.path().join("sub");
    write(&nested.join("renv.lock"), "{ not json");

    let found = find_pin(&nested, root.path()).unwrap();
    assert_eq!(found.pin.file, lock);
}

#[test]
fn test_nested_manifest_without_r_inherits_parent_pin() {
    let root = tempfile::tempdir().unwrap();
    let lock = root.path().join("renv.lock");
    write(&lock, r#"{"R": {"Version": "4.4.1"}}"#);
    let nested = root.path().join("sub");
    write(
        &nested.join("rproj.toml"),
        "[project]\nname = \"sub\"\n\n[dependencies]\ndplyr = \"*\"\n",
    );

    let found = find_pin(&nested, root.path()).unwrap();
    assert_eq!(found.pin.file, lock);
    assert_eq!(found.pin.spec, exact("4.4.1"));
}

#[test]
fn test_scope_stops_at_root() {
    let outer = tempfile::tempdir().unwrap();
    write(
        &outer.path().join("renv.lock"),
        r#"{"R": {"Version": "4.4.1"}}"#,
    );
    let root = outer.path().join("workspace");
    let env_dir = root.join("sub");
    fs::create_dir_all(&env_dir).unwrap();

    assert_eq!(find_pin(&env_dir, &root), None);
    assert_eq!(find_pin(&root, &root), None);
}

// Matching

fn installations(server: (&str, &str), others: &[(&str, &str)]) -> Installations {
    let fake =
        |(name, version): (&str, &str), server| Installation::fake(name, Some(v(version)), server);
    Installations::from_parts(
        fake(server, true),
        others.iter().map(|other| fake(*other, false)).collect(),
    )
}

fn project(spec: PinSpec) -> ProjectPin {
    ProjectPin {
        pin: Pin {
            spec,
            tool: PinTool::Renv,
            file: PathBuf::from("/project/renv.lock"),
        },
        conflicts: vec![],
    }
}

fn chosen(installations: &Installations, spec: PinSpec) -> String {
    let choice = installations.choose(&project(spec));
    assert_eq!(choice.warnings, vec![]);
    choice.installation.executable().display().to_string()
}

#[test]
fn test_exact_preferred_over_newer_patch() {
    let installed = installations(("server", "4.4.1"), &[
        ("a", "4.5.2"),
        ("b", "4.5.1"),
        ("c", "4.5.3"),
    ]);
    assert_eq!(chosen(&installed, exact("4.5.1")), "b");
}

#[test]
fn test_exact_missing_takes_newest_patch() {
    let installed = installations(("server", "4.4.1"), &[("a", "4.5.2"), ("b", "4.5.1")]);
    assert_eq!(chosen(&installed, exact("4.5.0")), "a");
}

#[test]
fn test_server_preferred_among_equal_matches() {
    let installed = installations(("server", "4.5.1"), &[("a", "4.5.1"), ("b", "4.5.2")]);
    assert_eq!(chosen(&installed, exact("4.5.1")), "server");
    assert_eq!(chosen(&installed, minor(4, 5)), "server");
    assert_eq!(chosen(&installed, range(">= 4.4")), "server");
}

#[test]
fn test_minor_without_server_takes_newest_patch() {
    let installed = installations(("server", "4.4.1"), &[("a", "4.5.1"), ("b", "4.5.2")]);
    assert_eq!(chosen(&installed, minor(4, 5)), "b");
}

#[test]
fn test_range_takes_newest_satisfying() {
    let installed = installations(("server", "4.4.1"), &[
        ("a", "4.5.2"),
        ("b", "4.6.1"),
        ("c", "4.7.0"),
    ]);
    assert_eq!(chosen(&installed, range(">= 4.5, < 4.7")), "b");
}

#[test]
fn test_equal_versions_keep_discovery_order() {
    let installed = installations(("server", "4.4.1"), &[("a", "4.5.2"), ("b", "4.5.2")]);
    assert_eq!(chosen(&installed, minor(4, 5)), "a");
}

#[test]
fn test_list_prefers_exact_then_any_minor() {
    let list = PinSpec::OneOf(vec![
        VersionPin::Exact(v("4.5.1")),
        VersionPin::Exact(v("4.6.0")),
    ]);

    let installed = installations(("server", "4.4.1"), &[("a", "4.5.2"), ("b", "4.6.0")]);
    assert_eq!(chosen(&installed, list.clone()), "b");

    let installed = installations(("server", "4.4.1"), &[("a", "4.5.2"), ("b", "4.6.1")]);
    assert_eq!(chosen(&installed, list.clone()), "b");

    let installed = installations(("server", "4.5.2"), &[("b", "4.6.1")]);
    assert_eq!(chosen(&installed, list), "server");
}

#[test]
fn test_list_minor_entry_matches_with_exact_entries() {
    let list = PinSpec::OneOf(vec![
        VersionPin::Minor(RMinor::new(4, 5)),
        VersionPin::Exact(v("4.4.1")),
    ]);

    let installed = installations(("server", "4.5.2"), &[("a", "4.4.1")]);
    assert_eq!(chosen(&installed, list.clone()), "server");

    let installed = installations(("server", "4.3.0"), &[("a", "4.4.1"), ("b", "4.5.2")]);
    assert_eq!(chosen(&installed, list.clone()), "b");

    // The exact entry falls back to another patch of its minor.
    let installed = installations(("server", "4.3.0"), &[("a", "4.4.2")]);
    assert_eq!(chosen(&installed, list), "a");
}

#[test]
fn test_release_beats_devel() {
    let installed =
        Installations::from_parts(Installation::fake("server", Some(v("4.4.1")), true), vec![
            Installation::fake("release", Some(v("4.6.0")), false),
            Installation::fake("devel", Some(v("4.7.0")), false).with_devel(),
        ]);
    assert_eq!(chosen(&installed, range(">= 4.5")), "release");
    assert_eq!(chosen(&installed, exact("4.7.0")), "devel");
}

#[test]
fn test_foreign_arch_never_matches_unless_server() {
    let installed =
        Installations::from_parts(Installation::fake("server", Some(v("4.4.1")), true), vec![
            Installation::fake("x86", Some(v("4.1.2")), false).with_foreign_arch(),
        ]);
    let choice = installed.choose(&project(exact("4.1.2")));
    assert!(choice.installation.is_server());
    assert_eq!(choice.warnings.len(), 1);

    let installed = Installations::from_parts(
        Installation::fake("server", Some(v("4.1.2")), true).with_foreign_arch(),
        vec![],
    );
    assert_eq!(chosen(&installed, exact("4.1.2")), "server");
}

#[test]
fn test_no_match_falls_back_with_warning() {
    let installed = installations(("server", "4.4.1"), &[("a", "4.5.2")]);
    let pin = project(exact("4.3.0"));

    let choice = installed.choose(&pin);
    assert!(choice.installation.is_server());
    assert_eq!(choice.warnings, vec![PinWarning::Unmatched {
        pin: pin.pin.clone(),
        used_version: Some(v("4.4.1")),
        used_executable: PathBuf::from("server"),
    }]);
    assert_eq!(
        choice.warnings[0].to_string(),
        "No installed R matches version 4.3.0 pinned by renv in `/project/renv.lock`. Using R 4.4.1 at `server` instead. Restart the language server after installing a matching R."
    );
}

#[test]
fn test_conflict_is_reported_with_the_choice() {
    let installed = installations(("server", "4.4.1"), &[("a", "4.6.0")]);
    let rv = Pin {
        spec: minor(4, 6),
        tool: PinTool::Rv,
        file: PathBuf::from("/project/rproject.toml"),
    };
    let renv = Pin {
        spec: exact("4.5.1"),
        tool: PinTool::Renv,
        file: PathBuf::from("/project/renv.lock"),
    };
    let pin = ProjectPin {
        pin: rv.clone(),
        conflicts: vec![rv, renv],
    };

    let choice = installed.choose(&pin);
    assert_eq!(choice.installation.executable(), Path::new("a"));
    assert_eq!(choice.warnings, vec![PinWarning::Conflict {
        pin: pin.pin.clone(),
        conflicts: pin.conflicts.clone(),
    }]);
    assert_eq!(
        choice.warnings[0].to_string(),
        "R version pins disagree: rv pins 4.6 in `/project/rproject.toml` and renv pins 4.5.1 in `/project/renv.lock`. Using the rv pin."
    );
}

#[test]
fn test_conflict_message_names_the_chosen_pin_when_it_agrees() {
    let rig = Pin {
        spec: range(">= 4.3"),
        tool: PinTool::Rig,
        file: PathBuf::from("/project/rproj.toml"),
    };
    let warning = PinWarning::Conflict {
        pin: rig,
        conflicts: vec![
            Pin {
                spec: minor(4, 4),
                tool: PinTool::Rv,
                file: PathBuf::from("/project/rproject.toml"),
            },
            Pin {
                spec: exact("4.5.2"),
                tool: PinTool::Renv,
                file: PathBuf::from("/project/renv.lock"),
            },
        ],
    };
    assert_eq!(
        warning.to_string(),
        "R version pins disagree: rv pins 4.4 in `/project/rproject.toml` and renv pins 4.5.2 in `/project/renv.lock`. Using the rig pin, >= 4.3 in `/project/rproj.toml`."
    );
}

// Discovery

#[test]
fn test_strip_verbatim_prefix() {
    assert_eq!(
        strip_verbatim_prefix(r"\\?\C:\Program Files\R\R-4.5.1\bin\R.exe"),
        Some(String::from(r"C:\Program Files\R\R-4.5.1\bin\R.exe"))
    );
    assert_eq!(
        strip_verbatim_prefix(r"\\?\UNC\server\share\R\bin\R.exe"),
        Some(String::from(r"\\server\share\R\bin\R.exe"))
    );
    assert_eq!(strip_verbatim_prefix(r"\\?\Volume{1234}\R"), None);
    assert_eq!(strip_verbatim_prefix(r"C:\R\bin\R.exe"), None);
    assert_eq!(strip_verbatim_prefix("/opt/R/4.5.1/bin/R"), None);
}

#[cfg(unix)]
mod discovery {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::path::PathBuf;

    use super::v;
    use super::write;
    use crate::installations::Installations;
    use crate::installations::Sources;
    use crate::installations::VersionDir;

    const MACH_O_X86_64: [u8; 20] = [
        0xcf, 0xfa, 0xed, 0xfe, 0x07, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    const MACH_O_ARM64: [u8; 20] = [
        0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    /// An R home with a base `DESCRIPTION` and a `bin/R` wrapper whose
    /// `R_HOME_DIR` is `script_home`.
    fn fake_r(home: &Path, version: &str, script_home: &Path) -> PathBuf {
        write(
            &home.join("library").join("base").join("DESCRIPTION"),
            &format!("Package: base\nVersion: {version}\nPriority: base\n"),
        );
        let executable = home.join("bin").join("R");
        write(
            &executable,
            &format!(
                "#!/bin/sh\n# Shell wrapper for R executable.\n\nR_HOME_DIR=\"{}\"\n",
                script_home.display()
            ),
        );
        executable
    }

    fn write_binary(home: &Path, header: [u8; 20]) {
        let exec = home.join("bin").join("exec");
        fs::create_dir_all(&exec).unwrap();
        fs::write(exec.join("R"), header).unwrap();
    }

    fn sources(server: &Path, executables: Vec<PathBuf>, versions: &Path) -> Sources {
        Sources {
            server: server.to_path_buf(),
            executables,
            version_dirs: vec![VersionDir {
                parent: versions.to_path_buf(),
                prefix: "",
                home_subpath: "Resources",
            }],
            host_arch: "aarch64",
        }
    }

    fn summary(installations: &Installations) -> Vec<(PathBuf, Option<String>, bool)> {
        installations
            .iter()
            .map(|installation| {
                (
                    installation.executable().to_path_buf(),
                    installation.version().map(|version| version.to_string()),
                    installation.is_server(),
                )
            })
            .collect()
    }

    #[test]
    fn test_discovery_reads_versions_and_dedupes_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let versions = root.join("Versions");

        let home_44 = versions.join("4.4-arm64").join("Resources");
        let server = fake_r(&home_44, "4.4.1", &home_44);
        let home_45 = versions.join("4.5-arm64").join("Resources");
        let r_45 = fake_r(&home_45, "4.5.2", &home_45);
        symlink(versions.join("4.5-arm64"), versions.join("Current")).unwrap();

        // A `PATH` entry linking to the current version, like `/usr/local/bin/R`.
        let on_path = root.join("usr-local-bin").join("R");
        fs::create_dir_all(on_path.parent().unwrap()).unwrap();
        symlink(versions.join("Current/Resources/bin/R"), &on_path).unwrap();

        let found = Installations::discover_from(&sources(&server, vec![on_path], &versions));
        assert_eq!(summary(&found), vec![
            (server, Some(String::from("4.4.1")), true),
            (r_45, Some(String::from("4.5.2")), false),
        ]);
    }

    #[test]
    fn test_wrapper_pointing_at_current_runs_current() {
        // A CRAN build installed without rig points its wrapper at the
        // framework's `Resources`, which is the `Current` version.
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let framework = root.join("R.framework");
        let versions = framework.join("Versions");

        let home_44 = versions.join("4.4-arm64").join("Resources");
        let server = fake_r(&home_44, "4.4.1", &home_44);
        let home_45 = versions.join("4.5-arm64").join("Resources");
        let r_45 = fake_r(&home_45, "4.5.2", &home_45);
        let home_47 = versions.join("4.7").join("Resources");
        fake_r(&home_47, "4.7.0", &framework.join("Resources"));
        symlink(versions.join("4.5-arm64"), versions.join("Current")).unwrap();
        symlink(
            versions.join("Current/Resources"),
            framework.join("Resources"),
        )
        .unwrap();

        let found = Installations::discover_from(&sources(&server, vec![], &versions));
        assert_eq!(summary(&found), vec![
            (server, Some(String::from("4.4.1")), true),
            (r_45, Some(String::from("4.5.2")), false),
        ]);
    }

    #[test]
    fn test_server_keeps_given_path_and_absorbs_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let versions = root.join("Versions");
        let home = versions.join("4.5-arm64").join("Resources");
        fake_r(&home, "4.5.2", &home);
        symlink(versions.join("4.5-arm64"), versions.join("Current")).unwrap();

        let server = versions.join("Current/Resources/bin/R");
        let found = Installations::discover_from(&sources(&server, vec![], &versions));
        assert_eq!(summary(&found), vec![(
            server,
            Some(String::from("4.5.2")),
            true
        )]);
    }

    #[test]
    fn test_broken_install_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let versions = root.join("Versions");
        let home_44 = versions.join("4.4-arm64").join("Resources");
        let server = fake_r(&home_44, "4.4.1", &home_44);

        // The wrapper points at a home without a base package. Its own
        // directory has one, but R would start from the wrapper's home.
        let broken_home = versions.join("4.6-arm64").join("Resources");
        fs::create_dir_all(&broken_home).unwrap();
        fake_r(
            &versions.join("4.6").join("Resources"),
            "4.6.0",
            &broken_home,
        );

        let found = Installations::discover_from(&sources(&server, vec![], &versions));
        assert_eq!(found.iter().count(), 1);
    }

    #[test]
    fn test_architecture_and_devel_status() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let versions = root.join("Versions");

        let home_44 = versions.join("4.4-arm64").join("Resources");
        let server = fake_r(&home_44, "4.4.1", &home_44);

        let x86 = versions.join("4.3-x86_64").join("Resources");
        fake_r(&x86, "4.3.0", &x86);
        write_binary(&x86, MACH_O_X86_64);

        let arm = versions.join("4.3-arm64").join("Resources");
        let r_arm = fake_r(&arm, "4.3.1", &arm);
        write_binary(&arm, MACH_O_ARM64);

        let devel = versions.join("4.7").join("Resources");
        let r_devel = fake_r(&devel, "4.7.0", &devel);
        write(
            &devel.join("include").join("Rversion.h"),
            "#define R_MAJOR  \"4\"\n#define R_STATUS \"Under development (unstable)\"\n",
        );

        let found = Installations::discover_from(&sources(&server, vec![], &versions));
        let by_version = |version: &str| {
            found
                .iter()
                .find(|installation| installation.version() == Some(v(version)))
                .unwrap()
        };
        assert!(!by_version("4.3.0").is_runnable());
        assert!(by_version("4.3.1").is_runnable());
        assert!(by_version("4.7.0").is_devel());
        assert!(!by_version("4.3.1").is_devel());

        let choose = |spec| {
            found
                .choose(&super::project(spec))
                .installation
                .executable()
                .to_path_buf()
        };
        assert_eq!(choose(super::exact("4.3.0")), r_arm);
        assert_eq!(choose(super::range(">= 4.5")), r_devel);
    }

    /// The wrappers of a relocated Posit portable build under `prefix`. Each
    /// keeps the build-time `R_HOME_DIR`, here `stale_home`, and overrides it
    /// with a path computed from its location.
    fn fake_portable_r(prefix: &Path, version: &str, stale_home: &Path) -> PathBuf {
        let home = prefix.join("lib").join("R");
        write(
            &home.join("library").join("base").join("DESCRIPTION"),
            &format!("Package: base\nVersion: {version}\nPriority: base\n"),
        );
        let wrapper = |override_suffix: &str| {
            format!(
                "#!/bin/bash\n\
                 R_HOME_DIR={stale}\n\
                 if test \"${{R_HOME_DIR}}\" = \"{stale}\"; then\n\
                 \x20 R_HOME_DIR={stale}\n\
                 fi\n\
                 # Override R_HOME_DIR for relocatable installation\n\
                 R_HOME_DIR=\"$(dirname \"$(dirname \"$(readlink -f \"$0\")\")\"){override_suffix}\"\n",
                stale = stale_home.display()
            )
        };
        write(&home.join("bin").join("R"), &wrapper(""));
        let top_level = prefix.join("bin").join("R");
        write(&top_level, &wrapper("/lib/R"));
        top_level
    }

    #[test]
    fn test_portable_build_home_comes_from_its_location() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let versions = root.join("Versions");
        let home_44 = versions.join("4.4-arm64").join("Resources");
        let server = fake_r(&home_44, "4.4.1", &home_44);

        // The stale build-time home is another real installation, which a
        // reader of the first assignment would attribute the build to.
        let prefix = root.join("opt").join("R").join("4.5.1");
        let top_level = fake_portable_r(&prefix, "4.5.1", &home_44);

        let found = Installations::discover_from(&sources(&server, vec![top_level], &versions));
        assert_eq!(summary(&found), vec![
            (server, Some(String::from("4.4.1")), true),
            (
                prefix.join("lib").join("R").join("bin").join("R"),
                Some(String::from("4.5.1")),
                false
            ),
        ]);
    }

    #[test]
    fn test_indented_home_assignments_keep_the_literal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let versions = root.join("Versions");
        let home_44 = versions.join("4.4-arm64").join("Resources");
        let server = fake_r(&home_44, "4.4.1", &home_44);

        // R's own wrapper reassigns `R_HOME_DIR` inside its `lib`/`lib64`
        // block. The executable's directory has no base package, so only
        // the literal identifies the home.
        let home_45 = root.join("usr").join("lib").join("R");
        write(
            &home_45.join("library").join("base").join("DESCRIPTION"),
            "Package: base\nVersion: 4.5.2\nPriority: base\n",
        );
        let executable = root.join("usr").join("bin").join("R");
        write(
            &executable,
            &format!(
                "#!/bin/sh\nR_HOME_DIR={home}\nif test \"${{R_HOME_DIR}}\" = \"{home}\"; then\n     if [ -x \"{home}/bin/exec/R\" ]; then\n        R_HOME_DIR={home}\n     fi\nfi\n",
                home = home_45.display()
            ),
        );

        let found =
            Installations::discover_from(&sources(&server, vec![executable.clone()], &versions));
        assert_eq!(summary(&found), vec![
            (server, Some(String::from("4.4.1")), true),
            (executable, Some(String::from("4.5.2")), false),
        ]);
    }

    #[test]
    fn test_missing_server_is_kept_without_version() {
        let tmp = tempfile::tempdir().unwrap();
        let server = tmp.path().join("missing").join("R");
        let found = Installations::discover_from(&sources(&server, vec![], tmp.path()));
        assert_eq!(summary(&found), vec![(server, None, true)]);
    }
}
