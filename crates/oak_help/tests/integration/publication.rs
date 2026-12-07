//! Gated subprocesses exercise staging and publication without depending on R.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use oak_db::RBuild;
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::InstalledPackage;
use oak_help::Topic;
use tempfile::TempDir;
use tokio::task::spawn_blocking;
use tokio::time::sleep;
use tokio::time::timeout;

use crate::utils::installed_package;
use crate::utils::staging_dirs;

#[tokio::test]
async fn test_sync_render_preserves_async_winner() {
    check_publication_race(false).await;
}

#[tokio::test]
async fn test_async_render_preserves_sync_winner() {
    check_publication_race(true).await;
}

async fn check_publication_race(sync_wins: bool) {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("cache");
    let sync_cache = Arc::new(
        HelpCache::open_in(root.clone())
            .unwrap()
            .with_timeout(Duration::from_secs(15)),
    );
    let async_cache = Arc::new(HelpCache::open_in(root.clone()).unwrap());
    let package = fake_package(dir.path());
    let sync_r = gated_renderer(dir.path(), "sync");
    let async_r = gated_renderer(dir.path(), "async");
    let job = HelpJob::new(package.clone(), Vec::new(), Some(RBuild::new(async_r)));
    #[expect(
        clippy::disallowed_methods,
        reason = "Awaited like the `tokio::spawn()` handle below, and the test runs without a panic hook"
    )]
    let sync_render = {
        let cache = Arc::clone(&sync_cache);
        let package = package.clone();
        spawn_blocking(move || {
            cache
                .insert(&sync_r, &package, &[])
                .unwrap()
                .unwrap()
                .topic("plain")
                .unwrap()
        })
    };
    wait_for_stage(dir.path(), "sync").await;
    #[expect(
        clippy::disallowed_methods,
        reason = "Awaited like the blocking handle above, and the test runs without a panic hook"
    )]
    let async_render = tokio::spawn(async move {
        assert!(async_cache.render_async(&job).await.unwrap());
        async_cache
            .get(job.installed().unwrap())
            .unwrap()
            .topic("plain")
            .unwrap()
    });
    wait_for_stage(dir.path(), "async").await;

    // Both subprocesses wrote distinct output while neither was allowed to exit.
    assert_eq!(staging_dirs(&root).len(), 2);
    assert!(sync_cache.get(&package).is_none());

    let sync = ("sync", sync_render);
    let asynchronous = ("async", async_render);
    let ((winner, winning_render), (loser, losing_render)) = if sync_wins {
        (sync, asynchronous)
    } else {
        (asynchronous, sync)
    };

    // The winner must publish while the other subprocess is still running.
    std::fs::write(dir.path().join(format!("{winner}.release")), "").unwrap();
    let expected = Topic::Html(String::from(winner));
    assert_eq!(
        timeout(Duration::from_secs(5), winning_render)
            .await
            .unwrap()
            .unwrap(),
        expected
    );
    let remaining = staging_dirs(&root);
    assert_eq!(remaining.len(), 1);
    assert_eq!(
        std::fs::read_to_string(remaining[0].join("1.html")).unwrap(),
        loser
    );

    std::fs::write(dir.path().join(format!("{loser}.release")), "").unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), losing_render)
            .await
            .unwrap()
            .unwrap(),
        expected
    );
    assert_eq!(
        sync_cache.get(&package).unwrap().topic("plain").unwrap(),
        expected
    );
    assert!(staging_dirs(&root).is_empty());
}

#[tokio::test]
async fn test_sync_and_async_render_reject_incomplete_output() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("cache");
    let cache = Arc::new(HelpCache::open_in(root.clone()).unwrap());
    let package = fake_package(dir.path());
    let incomplete = renderer(dir.path().join("incomplete"), "touch manifest.tsv");
    let job = HelpJob::new(package.clone(), Vec::new(), Some(RBuild::new(&incomplete)));
    let expected = "Help render didn't account for topics: plain";

    let err = cache.insert(&incomplete, &package, &[]).unwrap_err();
    assert_eq!(err.to_string(), expected);
    assert!(cache.get(&package).is_none());
    assert!(staging_dirs(&root).is_empty());

    let err = cache.render_async(&job).await.unwrap_err();
    assert_eq!(err.to_string(), expected);
    assert!(cache.get(&package).is_none());
    assert!(staging_dirs(&root).is_empty());
}

/// An installed job without an R build renders with the cache's workspace R,
/// and fails without starting anything when the cache has none.
#[tokio::test]
async fn test_render_without_r_build_uses_the_workspace_r() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("cache");
    let package = fake_package(dir.path());
    let job = HelpJob::new(package.clone(), Vec::new(), None);

    let cache = Arc::new(HelpCache::open_in(root.clone()).unwrap());
    let err = cache.render_async(&job).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't render help for 'fixture': the job has no R build and the help cache has no workspace R"
    );
    assert!(staging_dirs(&root).is_empty());

    let incomplete = renderer(dir.path().join("incomplete"), "touch manifest.tsv");
    let cache = Arc::new(
        HelpCache::open_in(root.clone())
            .unwrap()
            .with_workspace_r(incomplete),
    );
    let err = cache.render_async(&job).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "Help render didn't account for topics: plain"
    );
    assert!(staging_dirs(&root).is_empty());
}

fn fake_package(dir: &Path) -> InstalledPackage {
    let package = dir.join("fixture");
    std::fs::create_dir_all(package.join("help")).unwrap();
    std::fs::write(package.join("help/AnIndex"), "plain\tplain\n").unwrap();
    std::fs::write(
        package.join("DESCRIPTION"),
        "Package: fixture\nVersion: 1.0.0\nBuilt: R 4.5.2; ; 2026-01-01 00:00:00 UTC; unix\n",
    )
    .unwrap();
    installed_package(&package)
}

fn gated_renderer(dir: &Path, name: &str) -> PathBuf {
    // The gates are beside the executable, outside both staging directories.
    renderer(
        dir.join(name),
        &format!(
            r#"gate=$(dirname "$0")/{name}
            printf '%s' {name} >1.html
            printf 'html\tplain\t1.html\n' >manifest.tsv
            touch "$gate.ready"
            while [ ! -f "$gate.release" ]; do sleep 0.01; done
            "#,
        ),
    )
}

fn renderer(path: PathBuf, body: &str) -> PathBuf {
    std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

async fn wait_for_stage(dir: &Path, name: &str) {
    let ready = dir.join(format!("{name}.ready"));
    timeout(Duration::from_secs(5), async {
        while !ready.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
