//! Rendering into the help cache. Tests that render need R on the `PATH`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aether_r_process::TimeoutError;
use oak_db::RBuild;
use oak_help::AliasIndex;
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::InstalledPackage;
use oak_help::Topic;
use tempfile::TempDir;

use crate::utils::FAIL_LOAD_MARKER;
use crate::utils::FIXTURE;
use crate::utils::base_library;
use crate::utils::find_r;
use crate::utils::install_fixture;
use crate::utils::install_fixture_build;
use crate::utils::installed_package;
use crate::utils::no_r;
use crate::utils::r_path;
#[cfg(unix)]
use crate::utils::r_then_copying;
#[cfg(unix)]
use crate::utils::r_with_env;
use crate::utils::rendered_library_paths;
use crate::utils::rewrite_description;
use crate::utils::staging_dirs;

fn html(topic: Topic) -> String {
    match topic {
        Topic::Html(html) => html,
        topic => panic!("Expected HTML, got {topic:?}"),
    }
}

#[tokio::test]
async fn test_render_base_async_covers_every_alias_stem() {
    let r = find_r();
    let root = TempDir::new().unwrap();
    let cache = Arc::new(HelpCache::open_in(root.path().to_path_buf()).unwrap());

    let library = base_library(&r);
    let base = installed_package(&library.join("base"));
    let job = HelpJob::new(base.clone(), vec![library], Some(RBuild::new(r)));
    let without_r = HelpJob::new(
        base.clone(),
        job.library_paths().to_vec(),
        Some(RBuild::new(no_r())),
    );

    assert!(cache.render_async(&job).await.unwrap());
    assert!(cache.render_async(&without_r).await.unwrap());
    assert!(staging_dirs(root.path()).is_empty());

    let help = cache.get(&base).unwrap();

    let index = AliasIndex::read(&base.dir()).unwrap();
    for stem in index.stems() {
        assert!(matches!(help.topic(stem).unwrap(), Topic::Html(_)));
    }

    // Installed from a platform subdirectory such as `man/unix/Signals.Rd`
    #[cfg(unix)]
    let platform_stem = "Signals";
    #[cfg(windows)]
    let platform_stem = "shell.exec";
    assert_eq!(index.stem(platform_stem), Some(platform_stem));
    assert!(html(help.topic(platform_stem).unwrap()).contains(platform_stem));
}

#[test]
fn test_render_fixture_records_failed_topic() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    let package = install_fixture(&r, library.path());
    let paths = vec![base_library(&r)];

    let help = cache.insert(&r, &package, &paths).unwrap().unwrap();

    assert!(html(help.topic("plain").unwrap()).contains("A topic without render-stage code."));
    assert!(html(help.topic("libs").unwrap()).contains("LIBS|"));
    assert!(html(help.topic("attached").unwrap()).contains("ATTACHED|TRUE|END"));
    assert_eq!(help.topic("broken").unwrap(), Topic::Failed);
    assert_eq!(help.topic("absent").unwrap(), Topic::Unknown);

    // `AnIndex` names the stem of `dots..Rd` as `dots.`
    let index = AliasIndex::read(&package.dir()).unwrap();
    let stem = index.stem("dots").unwrap();
    assert_eq!(stem, "dots.");
    assert!(html(help.topic(stem).unwrap()).contains("A topic in a file whose name has two dots."));
    assert!(staging_dirs(root.path()).is_empty());

    let help = cache.get(&package).unwrap();
    assert_eq!(help.topic("broken").unwrap(), Topic::Failed);
    assert!(matches!(help.topic("plain").unwrap(), Topic::Html(_)));
}

/// Render-stage code could still reach the namespace through `:::` and render
/// degraded output, so its topics fail with the package.
#[test]
fn test_failed_attach_records_render_stage_topics_failed() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    let package = install_fixture(&r, library.path());
    std::fs::write(package.dir().join(FAIL_LOAD_MARKER), "").unwrap();
    let paths = vec![base_library(&r)];

    let help = cache.insert(&r, &package, &paths).unwrap().unwrap();

    assert_eq!(help.topic("attached").unwrap(), Topic::Failed);
    assert_eq!(help.topic("libs").unwrap(), Topic::Failed);
    assert!(html(help.topic("plain").unwrap()).contains("A topic without render-stage code."));
}

#[test]
fn test_changed_built_renders_into_new_entry() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    let old = install_fixture(&r, library.path());
    let paths = vec![base_library(&r)];
    cache.insert(&r, &old, &paths).unwrap().unwrap();

    // Simulate a rebuild with a different `Built` value without reinstalling.
    let rebuilt = format!("{} rebuilt", old.built());
    let new = rewrite_description(&old, old.built(), &rebuilt);
    assert_eq!(new.built(), rebuilt);

    assert!(cache.get(&new).is_none());

    let help = cache.insert(&r, &new, &paths).unwrap().unwrap();
    assert!(matches!(help.topic("plain").unwrap(), Topic::Html(_)));

    assert!(cache.get(&old).is_some());
    assert!(cache.get(&new).is_some());
}

#[test]
fn test_upgrade_renders_into_new_entry() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();
    let paths = vec![base_library(&r)];

    let old = install_fixture_build(&r, library.path(), "1.0.0", "Text of the old build.", &[]);
    cache.insert(&r, &old, &paths).unwrap().unwrap();

    let new = install_fixture_build(&r, library.path(), "1.1.0", "Text of the new build.", &[]);
    assert!(cache.get(&new).is_none());
    cache.insert(&r, &new, &paths).unwrap().unwrap();

    let old_help = cache.get(&old).unwrap();
    assert!(html(old_help.topic("plain").unwrap()).contains("Text of the old build."));
    let new_help = cache.get(&new).unwrap();
    assert!(html(new_help.topic("plain").unwrap()).contains("Text of the new build."));
}

#[cfg(unix)]
#[tokio::test]
async fn test_description_changed_during_async_render_leaves_no_entry() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let bin = TempDir::new().unwrap();
    let cache = Arc::new(HelpCache::open_in(root.path().to_path_buf()).unwrap());

    let package = install_fixture(&r, library.path());
    // R produces its output, then a reinstall changes `Built` before the driver
    // publishes it
    let description = package.dir().join("DESCRIPTION");
    let reinstalled = bin.path().join("DESCRIPTION");
    let contents = std::fs::read_to_string(&description).unwrap();
    let rebuilt = format!("{} rebuilt", package.built());
    std::fs::write(&reinstalled, contents.replace(package.built(), &rebuilt)).unwrap();
    let wrapper = r_then_copying(&r, bin.path(), &reinstalled, &description);
    let job = HelpJob::new(
        package.clone(),
        vec![base_library(&r)],
        Some(RBuild::new(wrapper)),
    );

    assert!(!cache.render_async(&job).await.unwrap());
    assert!(cache.get(&package).is_none());
    assert!(staging_dirs(root.path()).is_empty());
}

#[test]
fn test_latin1_description_renders() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    let package = install_fixture(&r, library.path());
    let paths = vec![base_library(&r)];

    // A Latin-1 accent in `Title` makes the file invalid UTF-8
    let description = package.dir().join("DESCRIPTION");
    let contents = std::fs::read(&description).unwrap();
    let contents = String::from_utf8(contents).unwrap();
    let contents = contents
        .replace("Encoding: UTF-8", "Encoding: latin1")
        .into_bytes();
    let title = b"Title: Help Fixture";
    let start = contents
        .windows(title.len())
        .position(|window| window == title)
        .unwrap();
    let mut latin1 = contents[..start + title.len()].to_vec();
    latin1.push(0xe9);
    latin1.extend_from_slice(&contents[start + title.len()..]);
    std::fs::write(&description, latin1).unwrap();

    let help = cache.insert(&r, &package, &paths).unwrap().unwrap();
    assert!(matches!(help.topic("plain").unwrap(), Topic::Html(_)));
}

/// `basename()` fails on a non-ASCII topic file name under `LC_ALL=C`. When the
/// package is also installed under `LC_ALL=C`, `AnIndex` holds the name's raw
/// UTF-8 bytes while R marks it as native, which `enc2utf8()` would escape.
#[cfg(unix)]
#[test]
fn test_non_ascii_topic_file_renders_in_c_locale() {
    let r = find_r();
    let bin = TempDir::new().unwrap();
    let wrapper = r_with_env(&r, bin.path(), "LC_ALL=C");

    for installer in [&r, &wrapper] {
        let library = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

        let package = install_fixture_build(
            installer,
            library.path(),
            "1.0.0",
            "A topic without render-stage code.",
            &[(
                "caf\u{e9}.Rd",
                "\\name{cafe}\n\\alias{cafe}\n\\title{Cafe}\n\\description{A topic in a non-ASCII file.}\n",
            )],
        );
        let paths = vec![base_library(&r)];

        let help = cache.insert(&wrapper, &package, &paths).unwrap().unwrap();

        assert!(matches!(help.topic("plain").unwrap(), Topic::Html(_)));
        let index = AliasIndex::read(&package.dir()).unwrap();
        let stem = index.stem("cafe").unwrap();
        assert_eq!(stem, "caf\u{e9}");
        assert!(html(help.topic(stem).unwrap()).contains("A topic in a non-ASCII file."));
    }
}

#[test]
fn test_mismatched_description_leaves_no_entry() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    let installed = install_fixture(&r, library.path());
    let requested = InstalledPackage::new(
        installed.library().to_path_buf(),
        String::from(installed.name()),
        String::from("9.9.9"),
        String::from(installed.built()),
    )
    .unwrap();
    let paths = vec![base_library(&r)];

    assert!(cache.insert(&r, &requested, &paths).unwrap().is_none());
    assert!(cache.get(&requested).is_none());
}

#[test]
fn test_base_package_of_other_location_leaves_no_entry() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    // A copy of `base`'s metadata stands in for another R installation's
    // `base`. R reads `base` from its own `.Library` whatever the library.
    let base = base_library(&r).join("base");
    let other = library.path().join("base");
    std::fs::create_dir_all(other.join("help")).unwrap();
    std::fs::copy(base.join("DESCRIPTION"), other.join("DESCRIPTION")).unwrap();
    std::fs::copy(
        base.join("help").join("AnIndex"),
        other.join("help").join("AnIndex"),
    )
    .unwrap();
    let package = installed_package(&other);
    let paths = vec![base_library(&r)];

    assert!(cache.insert(&r, &package, &paths).unwrap().is_none());
    assert!(cache.get(&package).is_none());
    assert!(staging_dirs(root.path()).is_empty());
}

/// renv's sandbox rebinds `.Library` to a directory of symlinks to the base
/// and recommended packages, so a project's `.libPaths()` ends with the sandbox
/// rather than R's own library.
#[cfg(unix)]
#[test]
fn test_render_with_sandbox_in_place_of_r_library() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let sandbox = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    let package = install_fixture(&r, library.path());
    let base = base_library(&r);
    for entry in std::fs::read_dir(&base).unwrap() {
        let entry = entry.unwrap();
        std::os::unix::fs::symlink(entry.path(), sandbox.path().join(entry.file_name())).unwrap();
    }

    let paths = vec![sandbox.path().to_path_buf()];
    let help = cache.insert(&r, &package, &paths).unwrap().unwrap();

    let rendered = rendered_library_paths(&html(help.topic("libs").unwrap()));
    assert_eq!(rendered, vec![
        r_path(&r, library.path()),
        r_path(&r, sandbox.path()),
        r_path(&r, &base),
    ]);
}

/// Cached render-stage output reflects the publishing render's library paths.
#[test]
fn test_entry_is_shared_across_library_paths() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let one = TempDir::new().unwrap();
    let other = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();

    let package = install_fixture(&r, library.path());
    let base = base_library(&r);
    let paths_one = vec![one.path().to_path_buf(), base.clone()];
    let paths_other = vec![other.path().to_path_buf(), base];

    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();
    cache.insert(&r, &package, &paths_one).unwrap().unwrap();
    drop(cache);

    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    let help = cache.get(&package).unwrap();
    assert!(matches!(help.topic("plain").unwrap(), Topic::Html(_)));
    assert!(matches!(help.topic("libs").unwrap(), Topic::Html(_)));

    let help = cache
        .insert(&no_r(), &package, &paths_other)
        .unwrap()
        .unwrap();

    assert!(matches!(help.topic("plain").unwrap(), Topic::Html(_)));
    assert_eq!(help.topic("broken").unwrap(), Topic::Failed);
    let libs = rendered_library_paths(&html(help.topic("libs").unwrap()));
    assert_eq!(libs[1], r_path(&r, one.path()));
}

#[test]
fn test_cached_build_is_returned_without_alias_index() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    let package = install_fixture(&r, library.path());
    let paths = vec![base_library(&r)];
    cache.insert(&r, &package, &paths).unwrap().unwrap();

    std::fs::remove_file(package.dir().join("help").join("AnIndex")).unwrap();

    let help = cache.insert(&no_r(), &package, &paths).unwrap().unwrap();
    assert!(matches!(help.topic("plain").unwrap(), Topic::Html(_)));
}

#[test]
fn test_render_uses_caller_library_paths_package_library_first() {
    let r = find_r();
    let library = TempDir::new().unwrap();
    let extra = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    let package = install_fixture(&r, library.path());
    let base = base_library(&r);

    // `.libPaths()` would read the brackets as a glob pattern
    let bracketed = extra.path().join("[lib]");
    std::fs::create_dir(&bracketed).unwrap();

    // R appends its `.Library` to paths that don't end with it
    let paths = vec![bracketed.clone(), library.path().to_path_buf()];
    let help = cache.insert(&r, &package, &paths).unwrap().unwrap();

    let rendered = rendered_library_paths(&html(help.topic("libs").unwrap()));
    assert_eq!(rendered, vec![
        r_path(&r, library.path()),
        r_path(&r, &bracketed),
        r_path(&r, &base),
    ]);
}

#[tokio::test]
async fn test_render_async_timeout_leaves_no_entry() {
    let r = find_r();
    let root = TempDir::new().unwrap();
    let library = base_library(&r);
    let package = installed_package(&library.join("base"));
    let job = HelpJob::new(package.clone(), vec![library], Some(RBuild::new(r)));

    let cache = Arc::new(
        HelpCache::open_in(root.path().to_path_buf())
            .unwrap()
            .with_timeout(Duration::from_millis(1)),
    );

    let err = cache.render_async(&job).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<TimeoutError>().unwrap().timeout,
        Duration::from_millis(1)
    );
    assert!(cache.get(&package).is_none());

    // `taskkill` ends R asynchronously while the staging directory is its
    // working directory, so Windows can refuse to remove it in time
    #[cfg(not(windows))]
    assert!(staging_dirs(root.path()).is_empty());
}

#[test]
fn test_package_without_topics_never_starts_r() {
    let library = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let cache = HelpCache::open_in(root.path().to_path_buf()).unwrap();

    // No `help/` directory, as in `translations`.
    let no_help = "nohelp";
    std::fs::create_dir(library.path().join(no_help)).unwrap();

    // An empty index, as in font packages such as `fontBitstreamVera`.
    let empty = FIXTURE;
    let help = library.path().join(empty).join("help");
    std::fs::create_dir_all(&help).unwrap();
    std::fs::write(help.join("AnIndex"), "").unwrap();

    for name in [no_help, empty] {
        let package = InstalledPackage::new(
            library.path().to_path_buf(),
            String::from(name),
            String::from("1.0.0"),
            String::from("R 4.5.2; ; 2026-01-01 00:00:00 UTC; unix"),
        )
        .unwrap();
        let paths: Vec<PathBuf> = Vec::new();
        assert!(cache.insert(&no_r(), &package, &paths).unwrap().is_none());
        assert!(cache.get(&package).is_none());
    }
}
