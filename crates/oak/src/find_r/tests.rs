use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;

use super::FoundR;
use super::RSource;
use super::find_r;
use super::first_existing;

#[test]
fn test_option_wins_even_when_missing() {
    let configured = PathBuf::from("/does/not/exist/R");
    assert_eq!(
        find_r(Some(configured.clone())),
        Some(FoundR {
            path: configured,
            source: RSource::Option,
        })
    );
}

#[cfg(unix)]
#[test]
fn test_r_home_comes_before_path() {
    let home = tempfile::tempdir().unwrap();
    let r = write_executable(&home.path().join("bin"), "R");
    let on_path = tempfile::tempdir().unwrap();
    write_executable(on_path.path(), "R");

    // Each test runs in its own process under nextest.
    unsafe {
        std::env::set_var("R_HOME", home.path());
        std::env::set_var("PATH", on_path.path());
    }

    assert_eq!(
        find_r(None),
        Some(FoundR {
            path: r,
            source: RSource::RHome,
        })
    );
}

#[cfg(unix)]
#[test]
fn test_path_is_used_without_r_home() {
    let on_path = tempfile::tempdir().unwrap();
    let r = write_executable(on_path.path(), "R");

    unsafe {
        std::env::remove_var("R_HOME");
        std::env::set_var("PATH", on_path.path());
    }

    assert_eq!(
        find_r(None),
        Some(FoundR {
            path: r,
            source: RSource::Path,
        })
    );
}

#[test]
fn test_first_existing_skips_missing_locations() {
    let dir = tempfile::tempdir().unwrap();
    let present = dir.path().join("R");
    fs::write(&present, "").unwrap();
    let missing = dir.path().join("missing");

    assert_eq!(first_existing(&[&missing, &present]), Some(present));
    assert_eq!(first_existing(&[&missing]), None);
}

#[cfg(unix)]
fn write_executable(dir: &Path, name: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}
