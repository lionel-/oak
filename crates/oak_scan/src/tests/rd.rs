//! Indexing of saved workspace Rd files by scans and watcher updates.

use std::fs;
use std::path::Path;

use aether_path::FilePath;
use filetime::FileTime;
use oak_db::IndexedRdFile;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::RdTopicLookup;

use crate::scheduler::drain_scheduler;
use crate::tests::default_package;
use crate::tests::is_case_insensitive;
use crate::tests::is_normalization_insensitive;
use crate::DbScan;
use crate::ScanScheduler;

fn write_package(dir: &Path) {
    fs::create_dir_all(dir.join("man")).unwrap();
    fs::write(dir.join("DESCRIPTION"), "Package: pkg\nVersion: 0.0.0\n").unwrap();
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn file_path(path: &Path) -> FilePath {
    FilePath::from_path_buf(path.to_path_buf()).unwrap()
}

fn scheduler(index_rd: bool) -> ScanScheduler {
    let mut scheduler = ScanScheduler::new();
    scheduler.set_index_workspace_rd(index_rd);
    scheduler
}

fn open_workspace(db: &mut OakDatabase, scheduler: &mut ScanScheduler, dir: &Path) {
    let requests = scheduler.set_workspace_paths(db, &[dir.to_path_buf()]);
    drain_scheduler(db, scheduler, requests);
}

fn apply_events(db: &mut OakDatabase, scheduler: &mut ScanScheduler, paths: &[&Path]) {
    let paths = paths.iter().map(|path| file_path(path)).collect();
    let requests = scheduler.apply_watcher_events(db, paths);
    drain_scheduler(db, scheduler, requests);
}

fn pkg(db: &OakDatabase) -> Package {
    default_package(db, "pkg").unwrap()
}

/// File names relative to the package directory.
fn names(files: &[IndexedRdFile], pkg_dir: &Path) -> Vec<String> {
    files
        .iter()
        .map(|file| {
            let path = file.path().as_path().unwrap().as_std_path();
            let relative = path.strip_prefix(pkg_dir).unwrap();
            relative.to_string_lossy().replace('\\', "/")
        })
        .collect()
}

fn topic_names(db: &OakDatabase, pkg_dir: &Path) -> Vec<String> {
    names(pkg(db).rd_topics(db), pkg_dir)
}

fn macro_names(db: &OakDatabase, pkg_dir: &Path) -> Vec<String> {
    names(pkg(db).rd_macros(db), pkg_dir)
}

/// The topic file name documenting `topic`.
fn topic(db: &OakDatabase, topic: &str) -> Option<String> {
    match pkg(db).rd_topic(db, topic) {
        RdTopicLookup::Found(topic) => Some(topic.path.file_name().unwrap().into_owned()),
        RdTopicLookup::NotFound => None,
        RdTopicLookup::Unavailable => panic!("`{topic}` is unavailable"),
    }
}

/// The bytes of the topic documenting `topic`.
fn topic_bytes(db: &OakDatabase, topic: &str) -> Vec<u8> {
    match pkg(db).rd_topic(db, topic) {
        RdTopicLookup::Found(topic) => topic.bytes.to_vec(),
        lookup => panic!("`{topic}` not found: {lookup:?}"),
    }
}

#[test]
fn test_scan_indexes_topics_and_local_macros() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    write(&pkg_dir.join("man/foo.Rd"), "\\alias{foo}\n");
    write(&pkg_dir.join("man/Bar.rd"), "\\alias{bar}\n");
    write(&pkg_dir.join("man/upper.RD"), "\\alias{upper}\n");
    write(&pkg_dir.join("man/notes.txt"), "\\alias{txt}\n");
    write(&pkg_dir.join("man/figures/nested.Rd"), "\\alias{nested}\n");
    write(
        &pkg_dir.join("man/macros/local.Rd"),
        "\\newcommand{\\x}{y}\n",
    );
    write(
        &pkg_dir.join("help/macros/installed.rd"),
        "\\newcommand{\\z}{w}\n",
    );
    write(&pkg_dir.join("help/other.Rd"), "\\alias{help}\n");
    write(&pkg_dir.join("inst/man/inst.Rd"), "\\alias{inst}\n");
    fs::create_dir_all(pkg_dir.join("man/dir.Rd")).unwrap();

    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());

    assert_eq!(topic_names(&db, &pkg_dir), vec![
        "man/Bar.rd",
        "man/foo.Rd",
        "man/upper.RD"
    ]);
    assert_eq!(macro_names(&db, &pkg_dir), vec![
        "help/macros/installed.rd",
        "man/macros/local.Rd"
    ]);
    assert_eq!(topic(&db, "bar"), Some(String::from("Bar.rd")));
    assert_eq!(topic(&db, "nested"), None);
}

#[test]
fn test_hosts_that_do_not_opt_in_index_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    write(&pkg_dir.join("man/foo.Rd"), "\\alias{foo}\n");
    write(&pkg_dir.join("man/macros/local.Rd"), "");

    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(false);
    assert!(!scheduler.indexes_workspace_rd());
    open_workspace(&mut db, &mut scheduler, tmp.path());
    assert!(pkg(&db).rd_topics(&db).is_empty());

    write(&pkg_dir.join("man/bar.Rd"), "\\alias{bar}\n");
    let revision = salsa::plumbing::current_revision(&db);
    apply_events(&mut db, &mut scheduler, &[
        &pkg_dir.join("man/bar.Rd"),
        &pkg_dir.join("man"),
    ]);
    assert_eq!(salsa::plumbing::current_revision(&db), revision);
    assert!(pkg(&db).rd_topics(&db).is_empty());
    assert!(pkg(&db).rd_macros(&db).is_empty());
}

#[test]
fn test_watcher_creates_edits_and_deletes_topics_and_macros() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());
    assert_eq!(topic(&db, "foo"), None);

    let topic_path = pkg_dir.join("man/foo.Rd");
    let macro_path = pkg_dir.join("man/macros/m.Rd");
    write(&topic_path, "\\alias{foo}\n");
    write(&macro_path, "\\newcommand{\\a}{b}\n");
    filetime::set_file_mtime(&topic_path, FileTime::from_unix_time(1_000, 0)).unwrap();
    apply_events(&mut db, &mut scheduler, &[&topic_path, &macro_path]);
    assert_eq!(topic(&db, "foo"), Some(String::from("foo.Rd")));
    assert_eq!(macro_names(&db, &pkg_dir), vec!["man/macros/m.Rd"]);

    // Same size, new mtime.
    write(&topic_path, "\\alias{fop}\n");
    filetime::set_file_mtime(&topic_path, FileTime::from_unix_time(2_000, 0)).unwrap();
    apply_events(&mut db, &mut scheduler, &[&topic_path]);
    assert_eq!(topic(&db, "fop"), Some(String::from("foo.Rd")));
    assert_eq!(topic_bytes(&db, "fop"), b"\\alias{fop}\n");

    fs::remove_file(&topic_path).unwrap();
    fs::remove_file(&macro_path).unwrap();
    apply_events(&mut db, &mut scheduler, &[&topic_path, &macro_path]);
    assert_eq!(topic(&db, "fop"), None);
    assert!(pkg(&db).rd_topics(&db).is_empty());
    assert!(pkg(&db).rd_macros(&db).is_empty());
}

#[test]
fn test_mixed_case_extensions_follow_the_watcher() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());

    let upper = pkg_dir.join("man/upper.RD");
    let mixed = pkg_dir.join("help/macros/mixed.rD");
    write(&upper, "\\alias{upper}\n");
    write(&mixed, "");
    apply_events(&mut db, &mut scheduler, &[&upper, &mixed]);
    assert_eq!(topic(&db, "upper"), Some(String::from("upper.RD")));
    assert_eq!(macro_names(&db, &pkg_dir), vec!["help/macros/mixed.rD"]);

    fs::remove_file(&upper).unwrap();
    apply_events(&mut db, &mut scheduler, &[&upper]);
    assert_eq!(topic(&db, "upper"), None);
}

#[test]
fn test_stale_case_spelling_is_removed() {
    let tmp = tempfile::tempdir().unwrap();
    if !is_case_insensitive(tmp.path()) {
        return;
    }
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    write(&pkg_dir.join("man/foo.Rd"), "\\alias{foo}\n");
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());

    fs::rename(pkg_dir.join("man/foo.Rd"), pkg_dir.join("man/Foo.Rd")).unwrap();
    apply_events(&mut db, &mut scheduler, &[
        &pkg_dir.join("man/foo.Rd"),
        &pkg_dir.join("man/Foo.Rd"),
    ]);
    assert_eq!(topic_names(&db, &pkg_dir), vec!["man/Foo.Rd"]);
}

#[test]
fn test_unsaved_editor_buffer_does_not_affect_index() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    let topic_path = pkg_dir.join("man/foo.Rd");
    write(&topic_path, "\\alias{foo}\n");
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());

    db.upsert_editor(file_path(&topic_path), "\\alias{unsaved}\n".to_string());
    apply_events(&mut db, &mut scheduler, &[&topic_path]);
    assert_eq!(topic(&db, "unsaved"), None);
    assert_eq!(topic(&db, "foo"), Some(String::from("foo.Rd")));

    // Deleting the saved file removes it even though the buffer stays open.
    fs::remove_file(&topic_path).unwrap();
    apply_events(&mut db, &mut scheduler, &[&topic_path]);
    assert_eq!(topic(&db, "foo"), None);
}

#[test]
fn test_directory_events_relist_rd_files() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    write(&pkg_dir.join("man/foo.Rd"), "\\alias{foo}\n");
    write(&pkg_dir.join("man/macros/m.Rd"), "");
    write(&pkg_dir.join("help/macros/h.Rd"), "");
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());

    // The client reports only the removed directory.
    fs::remove_dir_all(pkg_dir.join("help")).unwrap();
    apply_events(&mut db, &mut scheduler, &[&pkg_dir.join("help")]);
    assert_eq!(macro_names(&db, &pkg_dir), vec!["man/macros/m.Rd"]);

    fs::remove_dir_all(pkg_dir.join("man")).unwrap();
    apply_events(&mut db, &mut scheduler, &[&pkg_dir.join("man")]);
    assert!(pkg(&db).rd_topics(&db).is_empty());
    assert!(pkg(&db).rd_macros(&db).is_empty());

    // A restored directory reported without its files.
    write(&pkg_dir.join("man/bar.Rd"), "\\alias{bar}\n");
    write(&pkg_dir.join("man/macros/n.Rd"), "");
    apply_events(&mut db, &mut scheduler, &[&pkg_dir.join("man")]);
    assert_eq!(topic(&db, "bar"), Some(String::from("bar.Rd")));
    assert_eq!(macro_names(&db, &pkg_dir), vec!["man/macros/n.Rd"]);
}

#[test]
fn test_watcher_agrees_with_discovery_on_ignored_files() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    write(&pkg_dir.join("man/.ignore"), "skipped.Rd\n");
    write(&pkg_dir.join("man/foo.Rd"), "\\alias{foo}\n");
    write(&pkg_dir.join("man/skipped.Rd"), "\\alias{skipped}\n");
    write(&pkg_dir.join("man/.hidden.Rd"), "\\alias{hidden}\n");
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());
    assert_eq!(topic_names(&db, &pkg_dir), vec!["man/foo.Rd"]);

    // Events for files that discovery skips don't index them.
    write(&pkg_dir.join("man/skipped.Rd"), "\\alias{skipped2}\n");
    write(&pkg_dir.join("man/.hidden.Rd"), "\\alias{hidden2}\n");
    apply_events(&mut db, &mut scheduler, &[
        &pkg_dir.join("man/skipped.Rd"),
        &pkg_dir.join("man/.hidden.Rd"),
    ]);
    assert_eq!(topic_names(&db, &pkg_dir), vec!["man/foo.Rd"]);
    assert_eq!(topic(&db, "skipped2"), None);

    // A file that is no longer ignored is indexed on its next event.
    write(&pkg_dir.join("man/.ignore"), "");
    apply_events(&mut db, &mut scheduler, &[&pkg_dir.join("man/skipped.Rd")]);
    assert_eq!(topic_names(&db, &pkg_dir), vec![
        "man/foo.Rd",
        "man/skipped.Rd"
    ]);
}

#[test]
fn test_deletion_during_initial_scan_applies_after_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    let topic_path = pkg_dir.join("man/foo.Rd");
    write(&topic_path, "\\alias{foo}\n");
    write(&pkg_dir.join("man/keep.Rd"), "\\alias{keep}\n");

    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    db.upsert_editor(file_path(&topic_path), "\\alias{foo}\n".to_string());

    let mut requests = scheduler.set_workspace_paths(&mut db, &[tmp.path().to_path_buf()]);
    assert_eq!(requests.len(), 1);
    let result = requests.pop().unwrap().run();

    // The scan saw the topic. Its deletion arrives before the result applies.
    fs::remove_file(&topic_path).unwrap();
    let requests = scheduler.apply_watcher_events(&mut db, vec![file_path(&topic_path)]);
    assert!(requests.is_empty());

    let requests = scheduler.apply_scan_completed(&mut db, result);
    assert!(requests.is_empty());
    assert_eq!(topic(&db, "foo"), None);
    assert_eq!(topic(&db, "keep"), Some(String::from("keep.Rd")));
}

#[test]
fn test_bulk_notifications() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());

    let paths: Vec<_> = (0..300)
        .map(|i| pkg_dir.join(format!("man/topic{i:03}.Rd")))
        .collect();
    for (i, path) in paths.iter().enumerate() {
        write(path, &format!("\\alias{{alias{i}}}\n"));
    }
    let events: Vec<&Path> = paths.iter().map(|path| path.as_path()).collect();
    apply_events(&mut db, &mut scheduler, &events);
    assert_eq!(pkg(&db).rd_topics(&db).len(), 300);
    assert_eq!(topic(&db, "alias299"), Some(String::from("topic299.Rd")));

    // Repeated events for unchanged files write nothing.
    let revision = salsa::plumbing::current_revision(&db);
    apply_events(&mut db, &mut scheduler, &events);
    assert_eq!(salsa::plumbing::current_revision(&db), revision);

    for path in &paths[..200] {
        fs::remove_file(path).unwrap();
    }
    apply_events(&mut db, &mut scheduler, &events);
    assert_eq!(pkg(&db).rd_topics(&db).len(), 100);
    assert_eq!(topic(&db, "alias0"), None);
    assert_eq!(topic(&db, "alias200"), Some(String::from("topic200.Rd")));
}

#[test]
fn test_eviction_clears_rd_files() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    write(&pkg_dir.join("man/foo.Rd"), "\\alias{foo}\n");
    write(&pkg_dir.join("man/macros/m.Rd"), "");
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());
    let package = pkg(&db);

    let requests = scheduler.set_workspace_paths(&mut db, &[]);
    assert!(requests.is_empty());
    assert!(package.rd_topics(&db).is_empty());
    assert!(package.rd_macros(&db).is_empty());
}

#[test]
fn test_topic_bytes_are_the_raw_saved_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    let topic_contents: &[u8] =
        b"\\name{cafe}\r\n\\alias{caf\xe9}\n\\alias{cafe}\n\\description{Caf\xe9 \xff\xfe au lait}\n";
    let macro_contents: &[u8] = b"\\newcommand{\\caf}{Caf\xe9}\n";
    fs::write(pkg_dir.join("man/cafe.Rd"), topic_contents).unwrap();
    fs::create_dir_all(pkg_dir.join("man/macros")).unwrap();
    fs::write(pkg_dir.join("man/macros/m.Rd"), macro_contents).unwrap();

    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());

    assert_eq!(topic_bytes(&db, "cafe"), topic_contents);
    let macro_bytes = pkg(&db).rd_macros(&db)[0].bytes(&db).unwrap();
    assert_eq!(&*macro_bytes, macro_contents);
}

#[test]
fn test_ignore_rules_apply_to_rd_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    write(&pkg_dir.join(".ignore"), "/man/\n");
    write(&tmp.path().join(".ignore"), "pkg/help/\n");
    write(&pkg_dir.join("man/foo.Rd"), "\\alias{foo}\n");
    write(&pkg_dir.join("man/macros/m.Rd"), "");
    write(&pkg_dir.join("help/macros/h.Rd"), "");
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());
    assert!(pkg(&db).rd_topics(&db).is_empty());
    assert!(pkg(&db).rd_macros(&db).is_empty());

    write(&pkg_dir.join("man/bar.Rd"), "\\alias{bar}\n");
    apply_events(&mut db, &mut scheduler, &[
        &pkg_dir.join("man/bar.Rd"),
        &pkg_dir.join("help/macros/h.Rd"),
    ]);
    assert!(pkg(&db).rd_topics(&db).is_empty());
    assert!(pkg(&db).rd_macros(&db).is_empty());

    // Lifting the rules indexes the files on their next event.
    write(&pkg_dir.join(".ignore"), "");
    write(&tmp.path().join(".ignore"), "");
    apply_events(&mut db, &mut scheduler, &[&pkg_dir.join("man/bar.Rd")]);
    assert_eq!(topic_names(&db, &pkg_dir), vec!["man/bar.Rd", "man/foo.Rd"]);
    assert_eq!(macro_names(&db, &pkg_dir), vec![
        "help/macros/h.Rd",
        "man/macros/m.Rd"
    ]);
}

#[test]
fn test_events_under_other_normalization_update_their_package() {
    // The scan stores the package directory's NFD spelling, and the client
    // reports NFC paths.
    let tmp = tempfile::tempdir().unwrap();
    if !is_normalization_insensitive(tmp.path()) {
        return;
    }
    let pkg_dir = tmp.path().join("cafe\u{301}");
    let nfc_dir = tmp.path().join("caf\u{e9}");
    write_package(&pkg_dir);
    write(&pkg_dir.join("man/keep.Rd"), "\\alias{keep}\n");
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());

    write(&pkg_dir.join("man/foo.Rd"), "\\alias{foo}\n");
    write(&pkg_dir.join("man/macros/m.Rd"), "");
    apply_events(&mut db, &mut scheduler, &[
        &nfc_dir.join("man/foo.Rd"),
        &nfc_dir.join("man/macros/m.Rd"),
    ]);
    assert_eq!(topic_names(&db, &pkg_dir), vec![
        "man/foo.Rd",
        "man/keep.Rd"
    ]);
    assert_eq!(macro_names(&db, &pkg_dir), vec!["man/macros/m.Rd"]);

    // A deleted file still finds its package through the directory.
    fs::remove_file(pkg_dir.join("man/foo.Rd")).unwrap();
    apply_events(&mut db, &mut scheduler, &[&nfc_dir.join("man/foo.Rd")]);
    assert_eq!(topic(&db, "foo"), None);
    assert_eq!(topic_names(&db, &pkg_dir), vec!["man/keep.Rd"]);

    fs::remove_dir_all(pkg_dir.join("man/macros")).unwrap();
    apply_events(&mut db, &mut scheduler, &[&nfc_dir.join("man/macros")]);
    assert!(pkg(&db).rd_macros(&db).is_empty());
}

#[test]
fn test_unreported_save_after_eviction_leaves_topic_unavailable() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    // More topics than the byte cache holds.
    let paths: Vec<_> = (0..140)
        .map(|i| pkg_dir.join(format!("man/topic{i:03}.Rd")))
        .collect();
    for (i, path) in paths.iter().enumerate() {
        write(path, &format!("\\alias{{alias{i}}}\n"));
        filetime::set_file_mtime(path, FileTime::from_unix_time(1_000, 0)).unwrap();
    }
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());

    // Reads every topic, `topic000.Rd` first.
    assert_eq!(topic(&db, "alias139"), Some(String::from("topic139.Rd")));

    // An unrelated edit starts a new revision, which evicts the least recently
    // read bytes. Then a save that the watcher doesn't report.
    db.upsert_editor(
        file_path(&tmp.path().join("script.R")),
        "x <- 1\n".to_string(),
    );
    write(&paths[0], "\\alias{renamed}\n");
    filetime::set_file_mtime(&paths[0], FileTime::from_unix_time(2_000, 0)).unwrap();

    // The stale alias still selects the file, but not with the new bytes.
    assert_eq!(pkg(&db).rd_topic(&db, "alias0"), RdTopicLookup::Unavailable);
    assert_eq!(topic(&db, "renamed"), None);
    assert_eq!(topic_bytes(&db, "alias1"), b"\\alias{alias1}\n");

    apply_events(&mut db, &mut scheduler, &[&paths[0]]);
    assert_eq!(topic(&db, "alias0"), None);
    assert_eq!(topic_bytes(&db, "renamed"), b"\\alias{renamed}\n");
}

#[test]
fn test_recreation_with_restored_mtime_is_read_again() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg_dir = tmp.path().join("pkg");
    write_package(&pkg_dir);
    let topic_path = pkg_dir.join("man/foo.Rd");
    write(&topic_path, "\\alias{old}\n");
    filetime::set_file_mtime(&topic_path, FileTime::from_unix_time(1_000, 0)).unwrap();
    let mut db = OakDatabase::new();
    let mut scheduler = scheduler(true);
    open_workspace(&mut db, &mut scheduler, tmp.path());
    assert_eq!(topic_bytes(&db, "old"), b"\\alias{old}\n");

    fs::remove_file(&topic_path).unwrap();
    apply_events(&mut db, &mut scheduler, &[&topic_path]);
    assert_eq!(topic(&db, "old"), None);

    // Recreated with other contents and the previous mtime, as a checkout
    // that restores mtimes would.
    write(&topic_path, "\\alias{new}\n");
    filetime::set_file_mtime(&topic_path, FileTime::from_unix_time(1_000, 0)).unwrap();
    apply_events(&mut db, &mut scheduler, &[&topic_path]);
    assert_eq!(topic(&db, "old"), None);
    assert_eq!(topic_bytes(&db, "new"), b"\\alias{new}\n");
}
