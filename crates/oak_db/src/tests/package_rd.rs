use std::fs;
use std::path::Path;

use aether_path::FilePath;
use camino::Utf8PathBuf;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use super::test_db::make_package;
use super::test_db::TestDb;
use crate::test_path::file_path;
use crate::test_path::path_name;
use crate::FileRevision;
use crate::MacroDependencyFields;
use crate::OakDatabase;
use crate::Package;
use crate::PackageFiles;
use crate::RdFile;
use crate::RdTopicLookup;

fn fixture(name: &str) -> Utf8PathBuf {
    file_path(name).as_path().unwrap().to_path_buf()
}

fn rd(name: &str, revision: u128) -> RdFile {
    RdFile {
        path: file_path(&format!("ws/pkg/man/{name}")),
        revision: FileRevision::from(revision),
    }
}

fn package_with_topics(db: &mut TestDb, topics: &[(&str, &str)]) -> Package {
    for (name, contents) in topics {
        db.insert_file(fixture(&format!("ws/pkg/man/{name}")), contents.to_string());
    }
    let (pkg, _) = make_package(db, "pkg", Namespace::default(), &[]);
    let files = topics.iter().map(|(name, _)| rd(name, 1)).collect();
    pkg.set_rd_files(db, files, Vec::new());
    pkg
}

fn topic_name(db: &TestDb, pkg: Package, topic: &str) -> Option<String> {
    match pkg.rd_topic(db, topic) {
        RdTopicLookup::Found(topic) => Some(path_name(&topic.path)),
        RdTopicLookup::NotFound => None,
        RdTopicLookup::Unavailable => panic!("`{topic}` is unavailable"),
    }
}

fn topic_files(db: &TestDb, pkg: Package) -> Vec<RdFile> {
    pkg.rd_topics(db)
        .iter()
        .map(|file| file.file().clone())
        .collect()
}

#[test]
fn test_topics_sort_like_pkgload_rd_files() {
    let mut db = TestDb::new();
    let (pkg, _) = make_package(&mut db, "pkg", Namespace::default(), &[]);
    let files = vec![
        rd("b.Rd", 1),
        rd("a.rd", 1),
        rd("\u{e9}a.Rd", 1),
        rd("A.Rd", 1),
        rd("\u{c9}b.Rd", 1),
        rd("_z.Rd", 1),
    ];
    pkg.set_rd_files(&mut db, files, Vec::new());

    let names: Vec<String> = pkg
        .rd_topics(&db)
        .iter()
        .map(|file| file.path().file_name().unwrap().into_owned())
        .collect();
    // Non-ASCII names are lowercased too, then compared as UTF-8 bytes.
    assert_eq!(names, vec![
        "_z.Rd",
        "A.Rd",
        "a.rd",
        "b.Rd",
        "\u{e9}a.Rd",
        "\u{c9}b.Rd"
    ]);
}

#[test]
fn test_rd_topic_takes_last_alias_match() {
    let mut db = TestDb::new();
    let pkg = package_with_topics(&mut db, &[
        ("b.Rd", "\\alias{shared}\n"),
        ("A.Rd", "\\alias{shared}\\alias{only_a}\n"),
        ("a.Rd", "\\alias{shared}\n"),
    ]);

    // Order is `A.Rd`, `a.Rd`, `b.Rd`.
    assert_eq!(
        topic_name(&db, pkg, "shared"),
        Some(String::from("ws/pkg/man/b.Rd"))
    );
    assert_eq!(
        topic_name(&db, pkg, "only_a"),
        Some(String::from("ws/pkg/man/A.Rd"))
    );
}

#[test]
fn test_rd_topic_falls_back_to_file_name() {
    let mut db = TestDb::new();
    let pkg = package_with_topics(&mut db, &[
        ("foo.Rd", "\\name{foo}\\alias{bar}\n"),
        ("baz.rd", "\\name{baz}\n"),
        ("qux.Rd", "\\alias{foo}\n"),
    ]);

    // An alias wins over a file name.
    assert_eq!(
        topic_name(&db, pkg, "foo"),
        Some(String::from("ws/pkg/man/qux.Rd"))
    );
    assert_eq!(
        topic_name(&db, pkg, "bar"),
        Some(String::from("ws/pkg/man/foo.Rd"))
    );
    // The fallback name is `<topic>.Rd` exactly.
    assert_eq!(topic_name(&db, pkg, "baz"), None);
    assert_eq!(topic_name(&db, pkg, "missing"), None);
}

#[test]
fn test_rd_topic_skips_unreadable_files() {
    let mut db = TestDb::new();
    let (pkg, _) = make_package(&mut db, "pkg", Namespace::default(), &[]);
    pkg.set_rd_files(&mut db, vec![rd("gone.Rd", 1)], Vec::new());

    assert_eq!(pkg.rd_topics(&db)[0].bytes(&db), None);
    assert_eq!(topic_name(&db, pkg, "other"), None);
    assert_eq!(pkg.rd_topic(&db, "gone"), RdTopicLookup::Unavailable);
}

#[test]
fn test_rd_bytes_are_raw() {
    let mut db = TestDb::new();
    let pkg = package_with_topics(&mut db, &[("a.Rd", "\\alias{a}\n")]);
    let bytes = pkg.rd_topics(&db)[0].bytes(&db).unwrap();
    assert_eq!(&*bytes, b"\\alias{a}\n");
}

#[test]
fn test_rd_edit_reparses_only_changed_file() {
    let mut db = TestDb::new();
    let pkg = package_with_topics(&mut db, &[
        ("ta.Rd", "\\alias{a}\n"),
        ("tb.Rd", "\\alias{b}\n"),
        ("tc.Rd", "\\alias{c}\n"),
    ]);
    assert!(topic_name(&db, pkg, "a").is_some());
    assert_eq!(db.executions("rd_contents"), 3);

    // A same-size edit with a new revision. File reads are untracked, so the
    // new revision is what makes the query read again.
    db.insert_file(fixture("ws/pkg/man/tb.Rd"), "\\alias{z}\n".to_string());
    let files = vec![rd("ta.Rd", 1), rd("tb.Rd", 2), rd("tc.Rd", 1)];
    pkg.set_rd_files(&mut db, files, Vec::new());

    assert_eq!(
        topic_name(&db, pkg, "z"),
        Some(String::from("ws/pkg/man/tb.Rd"))
    );
    assert_eq!(topic_name(&db, pkg, "b"), None);
    assert_eq!(db.executions("rd_contents"), 4);
    assert_eq!(db.executions("rd_alias_index"), 2);
}

#[test]
fn test_rd_writes_skip_unchanged_values() {
    let mut db = TestDb::new();
    let pkg = package_with_topics(&mut db, &[("a.Rd", ""), ("b.Rd", "")]);
    let revision = salsa::plumbing::current_revision(&db);

    let files = vec![rd("b.Rd", 1), rd("a.Rd", 1), rd("b.Rd", 1)];
    pkg.set_rd_files(&mut db, files, Vec::new());
    assert_eq!(salsa::plumbing::current_revision(&db), revision);

    pkg.set_rd_files(&mut db, vec![rd("b.Rd", 1)], Vec::new());
    assert_eq!(topic_files(&db, pkg), vec![rd("b.Rd", 1)]);
}

#[test]
fn test_relisted_file_is_read_again() {
    let mut db = TestDb::new();
    let pkg = package_with_topics(&mut db, &[("a.Rd", "\\alias{old}\n")]);
    assert!(topic_name(&db, pkg, "old").is_some());

    // Removed, then listed again with the same revision and new contents.
    pkg.set_rd_files(&mut db, Vec::new(), Vec::new());
    db.insert_file(fixture("ws/pkg/man/a.Rd"), "\\alias{new}\n".to_string());
    pkg.set_rd_files(&mut db, vec![rd("a.Rd", 1)], Vec::new());

    assert_eq!(topic_name(&db, pkg, "old"), None);
    assert_eq!(
        topic_name(&db, pkg, "new"),
        Some(String::from("ws/pkg/man/a.Rd"))
    );
}

#[test]
fn test_rd_macros_are_sorted_by_path_and_separate_from_topics() {
    let mut db = TestDb::new();
    let (pkg, _) = make_package(&mut db, "pkg", Namespace::default(), &[]);
    let man = RdFile {
        path: file_path("ws/pkg/man/macros/m.Rd"),
        revision: FileRevision::from(1),
    };
    let help = RdFile {
        path: file_path("ws/pkg/help/macros/m.Rd"),
        revision: FileRevision::from(1),
    };
    pkg.set_rd_files(&mut db, Vec::new(), vec![man.clone(), help.clone()]);

    let macros: Vec<RdFile> = pkg
        .rd_macros(&db)
        .iter()
        .map(|file| file.file().clone())
        .collect();
    assert_eq!(macros, vec![help, man]);
    assert!(pkg.rd_topics(&db).is_empty());
}

#[test]
fn test_description_snapshot() {
    let text = "Package: pkg\nVersion: 1.0\nRdMacros: Rdpack (>= 0.7), mathjaxr\n";
    let mut db = TestDb::with_files([(fixture("ws/pkg/DESCRIPTION"), text.to_string())]);
    let (pkg, _) = make_package(&mut db, "pkg", Namespace::default(), &[]);
    pkg.set_description_revision(&mut db)
        .to(FileRevision::from(7));

    let snapshot = pkg.description_snapshot(&db).as_ref().unwrap();
    assert_eq!(&*snapshot.text, text);
    assert_eq!(snapshot.description.version, "1.0");
    assert_eq!(
        snapshot.description.rd_macros(),
        Some(vec![String::from("Rdpack"), String::from("mathjaxr")])
    );
}

/// A package whose `DESCRIPTION` holds `bytes` on disk.
fn disk_package(db: &mut OakDatabase, dir: &Path, bytes: &[u8]) -> Package {
    let path = dir.join("DESCRIPTION");
    fs::write(&path, bytes).unwrap();
    Package::new(
        db,
        FilePath::from_path_buf(path).unwrap(),
        String::from("pkg"),
        FileRevision::from(1),
        FileRevision::from(1),
        Some(FileRevision::from(1)),
        Some(Namespace::default()),
        PackageFiles::default(),
        Vec::new(),
    )
}

#[test]
fn test_description_snapshot_reads_utf8_and_rejects_latin1() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = OakDatabase::new();

    let text = "Package: pkg\nTitle: Caf\u{e9}\nVersion: 1.0\nRdMacros: Rdpack\n";
    let pkg = disk_package(&mut db, dir.path(), text.as_bytes());
    let snapshot = pkg.description_snapshot(&db).as_ref().unwrap();
    assert_eq!(&*snapshot.text, text);
    assert_eq!(snapshot.description.fields.get("Title"), Some("Caf\u{e9}"));

    fs::write(
        dir.path().join("DESCRIPTION"),
        b"Package: pkg\nTitle: Caf\xe9\nVersion: 1.0\nRdMacros: Rdpack\n",
    )
    .unwrap();
    pkg.set_description_revision(&mut db)
        .to(FileRevision::from(2));
    assert_eq!(pkg.description_snapshot(&db), &None);
}

#[test]
fn test_macro_dependency_metadata_reads_around_latin1_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = OakDatabase::new();

    let before = b"Package: pkg\nTitle: Caf\xe9\nVersion: 1.0\n\
Author: Jos\xe9,\n  Fran\xe7ois\n\
RdMacros: Rdpack (>= 0.7),\n  mathjaxr\n\
Built: R 4.5.0; ; 2025-01-15 12:34:56 UTC; unix\n";
    let pkg = disk_package(&mut db, dir.path(), before);
    assert_eq!(
        pkg.macro_dependency_metadata(&db),
        &Some(MacroDependencyFields {
            version: String::from("1.0"),
            built: Some(String::from("R 4.5.0; ; 2025-01-15 12:34:56 UTC; unix")),
            rd_macros: vec![String::from("Rdpack"), String::from("mathjaxr")],
        })
    );

    // A reinstall is read once the watcher reports the new revision.
    let after = b"Package: pkg\nTitle: Caf\xe9\nVersion: 1.1\n\
RdMacros: mathjaxr\n\
Built: R 4.5.0; ; 2025-02-01 08:00:00 UTC; unix\n";
    fs::write(dir.path().join("DESCRIPTION"), after).unwrap();
    pkg.set_description_revision(&mut db)
        .to(FileRevision::from(2));
    assert_eq!(
        pkg.macro_dependency_metadata(&db),
        &Some(MacroDependencyFields {
            version: String::from("1.1"),
            built: Some(String::from("R 4.5.0; ; 2025-02-01 08:00:00 UTC; unix")),
            rd_macros: vec![String::from("mathjaxr")],
        })
    );
}

#[test]
fn test_macro_dependency_metadata_distinguishes_absent_fields_from_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = OakDatabase::new();

    let pkg = disk_package(&mut db, dir.path(), b"Package: pkg\nVersion: 1.0\n");
    assert_eq!(
        pkg.macro_dependency_metadata(&db),
        &Some(MacroDependencyFields {
            version: String::from("1.0"),
            built: None,
            rd_macros: Vec::new(),
        })
    );

    let path = dir.path().join("DESCRIPTION");
    fs::write(&path, b"Package: pkg\nTitle: Caf\xe9\n").unwrap();
    pkg.set_description_revision(&mut db)
        .to(FileRevision::from(2));
    assert_eq!(pkg.macro_dependency_metadata(&db), &None);

    fs::write(&path, b"Package: pkg\nVersion: 1.0\nBuilt: R 4.5.0; \xe9\n").unwrap();
    pkg.set_description_revision(&mut db)
        .to(FileRevision::from(3));
    assert_eq!(pkg.macro_dependency_metadata(&db), &None);

    fs::remove_file(&path).unwrap();
    pkg.set_description_revision(&mut db)
        .to(FileRevision::from(4));
    assert_eq!(pkg.macro_dependency_metadata(&db), &None);
}
