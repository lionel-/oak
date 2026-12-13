//! Topic lookup for documentation targets. Only the tests that read a cached
//! entry need R, to render it.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::DbInputs;
use oak_db::File;
use oak_db::NamespaceVisibility;
use oak_db::OakDatabase;
use oak_db::RBuild;
use oak_help::HelpCache;
use oak_help::HelpCandidate;
use oak_help::HelpJob;
use oak_help::HelpLookup;
use oak_help::HelpTarget;
use oak_help::InstalledPackage;
use oak_ide::documentation_target;
use oak_ide::namespace_documentation_target;
use oak_scan::DbScan;
use tempfile::TempDir;

use crate::utils::FIXTURE;
use crate::utils::base_library;
use crate::utils::find_r;
use crate::utils::install_fixture;
use crate::utils::rewrite_description;

const BUILT: &str = "R 4.5.1; ; 2026-01-01 00:00:00 UTC; unix";

/// A package installed under `library/` without R.
struct FakePackage<'a> {
    name: &'a str,
    namespace: &'a str,
    /// Contents of `help/AnIndex`, or `None` for a package without `help/`.
    aliases: Option<&'a str>,
}

/// A database over installed packages in `library/` and editor files in
/// `project/`, with a help cache in `cache/`.
struct Fixture {
    db: OakDatabase,
    cache: Arc<HelpCache>,
    dir: TempDir,
}

impl Fixture {
    fn new(packages: &[FakePackage]) -> Self {
        let dir = TempDir::new().unwrap();
        let library = dir.path().join("library");
        for package in packages {
            write_package(&library, package);
        }
        Self::over(dir, &[library])
    }

    fn over(dir: TempDir, libraries: &[PathBuf]) -> Self {
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        let mut db = OakDatabase::new();
        db.set_library_paths(libraries);
        let cache = Arc::new(HelpCache::open_in(dir.path().join("cache")).unwrap());
        Self { db, cache, dir }
    }

    fn library(&self) -> PathBuf {
        self.dir.path().join("library")
    }

    fn open(&mut self, code: &str) -> File {
        let path = FilePath::from_path_buf(self.dir.path().join("project").join("test.R")).unwrap();
        self.db.upsert_editor(path, code.to_string())
    }

    /// Snapshot the documentation target for the last occurrence of
    /// `expression` in `code`, such as `f` or `pkg::f`.
    fn target(&mut self, code: &str, expression: &str) -> HelpTarget {
        let file = self.open(code);
        let start = code.rfind(expression).unwrap();
        let range = TextRange::at(
            TextSize::from(start as u32),
            TextSize::from(expression.len() as u32),
        );
        match documentation_target(&self.db, file, range).page_target() {
            Some(target) => HelpTarget::snapshot(&self.db, target),
            None => panic!("no documentation target for {expression:?} in {code:?}"),
        }
    }

    fn lookup(&mut self, code: &str, expression: &str) -> HelpLookup {
        let target = self.target(code, expression);
        let alias = expression.rsplit("::").next().unwrap();
        self.cache.lookup(&self.db, &target, alias).unwrap()
    }

    fn installed(&self, name: &str) -> InstalledPackage {
        InstalledPackage::new(
            self.library(),
            String::from(name),
            String::from("1.0.0"),
            String::from(BUILT),
        )
        .unwrap()
    }
}

fn write_package(library: &Path, package: &FakePackage) {
    let dir = library.join(package.name);
    write(
        &dir.join("DESCRIPTION"),
        &format!(
            "Package: {name}\nVersion: 1.0.0\nBuilt: {BUILT}\n",
            name = package.name
        ),
    );
    write(&dir.join("NAMESPACE"), package.namespace);
    // The library scanner lists a directory as an installed package only when
    // it has `Meta/package.rds`.
    write(&dir.join("Meta").join("package.rds"), "");
    if let Some(aliases) = package.aliases {
        write(&dir.join("help").join("AnIndex"), aliases);
    }
}

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn job(lookup: HelpLookup) -> HelpJob {
    match lookup {
        HelpLookup::Render(job) => job,
        lookup => panic!("Expected a render job, got {lookup:?}"),
    }
}

#[test]
fn test_lookup_cache_miss_names_render_job() {
    let mut fixture = Fixture::new(&[FakePackage {
        name: "pkg",
        namespace: "export(f)\n",
        aliases: Some("f\tf-topic\n"),
    }]);

    let target = fixture.target("library(pkg)\nf\n", "f");
    let installed = fixture.installed("pkg");
    assert!(matches!(
        target.candidates(),
        [HelpCandidate::Installed { package, .. }] if *package == installed
    ));
    let job = job(fixture.cache.lookup(&fixture.db, &target, "f").unwrap());

    assert_eq!(job.installed().unwrap(), &fixture.installed("pkg"));
    assert_eq!(job.library_paths(), [fixture.library()]);
}

/// On a cache miss, an unresolved environment gives `NotReady`. Retrying with
/// the same snapshot after resolution gives a job with the resolved paths.
#[test]
fn test_lookup_cache_miss_waits_for_unresolved_environment() {
    let mut fixture = Fixture::new(&[FakePackage {
        name: "pkg",
        namespace: "export(f)\n",
        aliases: Some("f\tf-topic\n"),
    }]);
    let target = fixture.target("library(pkg)\nf\n", "f");

    fixture.db.mark_default_environment_unresolved();
    assert_eq!(target.library_paths(&fixture.db), None);
    assert_eq!(
        fixture.cache.lookup(&fixture.db, &target, "f").unwrap(),
        HelpLookup::NotReady
    );
    // An alias absent from the index needs no library paths.
    assert_eq!(
        fixture.cache.lookup(&fixture.db, &target, "g").unwrap(),
        HelpLookup::NotDocumented
    );

    let library = fixture.library();
    fixture.db.set_library_paths(&[library]);
    let job = job(fixture.cache.lookup(&fixture.db, &target, "f").unwrap());
    assert_eq!(job.installed().unwrap(), &fixture.installed("pkg"));
    assert_eq!(job.library_paths(), [fixture.library()]);
}

/// After an in-place upgrade, a snapshot of the old build can't be served:
/// its cache key names the old build, but the installed index is the new
/// one's.
#[test]
fn test_snapshot_of_upgraded_build_is_not_documented() {
    let mut fixture = Fixture::new(&[FakePackage {
        name: "pkg",
        namespace: "export(f)\n",
        aliases: Some("f\tf\n"),
    }]);
    let target = fixture.target("pkg::f\n", "pkg::f");

    let description = fixture.library().join("pkg").join("DESCRIPTION");
    write(
        &description,
        &format!("Package: pkg\nVersion: 2.0.0\nBuilt: {BUILT}\n"),
    );
    let library = fixture.library();
    fixture.db.set_library_paths(&[library]);
    let package = fixture
        .db
        .default_environment()
        .package_by_name(&fixture.db, "pkg")
        .unwrap();
    let upgraded = InstalledPackage::from_package(&fixture.db, package).unwrap();
    assert_eq!(upgraded.version(), "2.0.0");

    assert_eq!(
        fixture.cache.lookup(&fixture.db, &target, "f").unwrap(),
        HelpLookup::NotDocumented
    );
    let target = fixture.target("pkg::f\n", "pkg::f");
    let job = job(fixture.cache.lookup(&fixture.db, &target, "f").unwrap());
    assert_eq!(job.installed().unwrap(), &upgraded);
}

/// An unreadable index skips its candidate instead of failing the lookup.
#[cfg(unix)]
#[test]
fn test_lookup_unreadable_index_falls_through() {
    use std::os::unix::fs::PermissionsExt;

    let mut fixture = Fixture::new(&[
        FakePackage {
            name: "inner",
            namespace: "export(f)\n",
            aliases: Some("f\tf\n"),
        },
        FakePackage {
            name: "outer",
            namespace: "importFrom(inner, f)\nexport(f)\n",
            aliases: Some("f\treexports\n"),
        },
    ]);
    let index = fixture.library().join("inner").join("help").join("AnIndex");
    std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o000)).unwrap();

    let job = job(fixture.lookup("outer::f\n", "outer::f"));
    assert_eq!(job.installed().unwrap(), &fixture.installed("outer"));
}

#[test]
fn test_lookup_alias_absent_is_not_documented() {
    let mut fixture = Fixture::new(&[FakePackage {
        name: "pkg",
        namespace: "export(f)\n",
        aliases: Some("g\tg\n"),
    }]);

    assert_eq!(
        fixture.lookup("pkg::f\n", "pkg::f"),
        HelpLookup::NotDocumented
    );
}

#[test]
fn test_lookup_empty_or_missing_index_is_not_documented() {
    let mut fixture = Fixture::new(&[
        FakePackage {
            name: "empty",
            namespace: "export(f)\n",
            aliases: Some(""),
        },
        FakePackage {
            name: "missing",
            namespace: "export(f)\n",
            aliases: None,
        },
    ]);

    assert_eq!(
        fixture.lookup("empty::f\n", "empty::f"),
        HelpLookup::NotDocumented
    );
    assert_eq!(
        fixture.lookup("missing::f\n", "missing::f"),
        HelpLookup::NotDocumented
    );
}

#[test]
fn test_lookup_reexport_prefers_defining_package_page() {
    let mut fixture = Fixture::new(&[
        FakePackage {
            name: "inner",
            namespace: "export(f)\n",
            aliases: Some("f\tf\n"),
        },
        FakePackage {
            name: "outer",
            namespace: "importFrom(inner, f)\nexport(f)\n",
            aliases: Some("f\treexports\n"),
        },
    ]);

    let job = job(fixture.lookup("outer::f\n", "outer::f"));
    assert_eq!(job.installed().unwrap(), &fixture.installed("inner"));
}

#[test]
fn test_lookup_reexport_falls_back_to_reexports_page() {
    let mut fixture = Fixture::new(&[
        FakePackage {
            name: "inner",
            namespace: "export(f)\n",
            aliases: Some("g\tg\n"),
        },
        FakePackage {
            name: "outer",
            namespace: "importFrom(inner, f)\nexport(f)\n",
            aliases: Some("f\treexports\n"),
        },
    ]);

    let job = job(fixture.lookup("outer::f\n", "outer::f"));
    assert_eq!(job.installed().unwrap(), &fixture.installed("outer"));
}

/// Before `base`'s sources arrive, an unresolved bare name gets a `base`
/// target. The alias index rejects typos without starting a render.
#[test]
fn test_lookup_base_fallback_checks_index() {
    let mut fixture = Fixture::new(&[FakePackage {
        name: "base",
        namespace: "",
        aliases: Some("mean\tmean\n"),
    }]);

    assert_eq!(fixture.lookup("maen\n", "maen"), HelpLookup::NotDocumented);
    let job = job(fixture.lookup("mean\n", "mean"));
    assert_eq!(job.installed().unwrap(), &fixture.installed("base"));
}

#[test]
fn test_job_id_is_the_build_not_the_location() {
    let package = |library: &str, built: &str| {
        InstalledPackage::new(
            std::env::temp_dir().join(library),
            String::from("pkg"),
            String::from("1.0.0"),
            String::from(built),
        )
        .unwrap()
    };

    let here = HelpJob::new(package("one", BUILT), Vec::new(), None);
    let there = HelpJob::new(package("two", BUILT), vec![std::env::temp_dir()], None);
    let rebuilt = HelpJob::new(package("one", "rebuilt"), Vec::new(), None);

    assert_eq!(here.id(), there.id());
    assert_ne!(here.id(), rebuilt.id());
}

/// An installed entry is keyed by the build alone, but each R gets its own
/// retry budget and a job for another R is another job.
#[test]
fn test_job_r_is_in_the_attempt_but_not_the_id() {
    let package = InstalledPackage::new(
        std::env::temp_dir().join("library"),
        String::from("pkg"),
        String::from("1.0.0"),
        String::from(BUILT),
    )
    .unwrap();
    let job = |r: &str| HelpJob::new(package.clone(), Vec::new(), Some(RBuild::new(r)));
    let pinned = job("pinned-R");
    let other = job("other-R");

    assert_eq!(pinned.id(), other.id());
    assert_ne!(pinned.attempt(), other.attempt());
    assert_ne!(pinned, other);
}

#[tokio::test]
async fn test_lookup_reads_async_rendered_html_and_failed_topics() {
    let r = find_r();
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    install_fixture(&r, &library);

    let mut fixture = Fixture::over(dir, &[library]);
    let file = fixture.open("");
    let package = fixture
        .db
        .default_environment()
        .package_by_name(&fixture.db, FIXTURE)
        .unwrap();
    let Some(target) = namespace_documentation_target(
        &fixture.db,
        file,
        package,
        "plain",
        NamespaceVisibility::Exported,
    ) else {
        panic!("Missing documentation target for plain")
    };
    let target = HelpTarget::snapshot(&fixture.db, &target);

    let job = job(fixture.cache.lookup(&fixture.db, &target, "plain").unwrap());
    let job = HelpJob::new(
        job.installed().unwrap().clone(),
        vec![base_library(&r)],
        Some(RBuild::new(&r)),
    );
    assert!(fixture.cache.render_async(&job).await.unwrap());

    let HelpLookup::Html(html) = fixture.cache.lookup(&fixture.db, &target, "plain").unwrap()
    else {
        panic!("Expected HTML for `plain`");
    };
    assert!(html.contains("A topic without render-stage code."));
    assert_eq!(
        fixture
            .cache
            .lookup(&fixture.db, &target, "broken")
            .unwrap(),
        HelpLookup::Failed
    );
    assert_eq!(
        fixture
            .cache
            .lookup(&fixture.db, &target, "absent")
            .unwrap(),
        HelpLookup::NotDocumented
    );

    // Cached topics are served while the environment is unresolved.
    fixture.db.mark_default_environment_unresolved();
    assert_eq!(target.library_paths(&fixture.db), None);
    let HelpLookup::Html(html) = fixture.cache.lookup(&fixture.db, &target, "plain").unwrap()
    else {
        panic!("Expected HTML for `plain`");
    };
    assert!(html.contains("A topic without render-stage code."));
    assert_eq!(
        fixture
            .cache
            .lookup(&fixture.db, &target, "broken")
            .unwrap(),
        HelpLookup::Failed
    );
}

/// An upgrade that moves an alias to another stem must not serve the old
/// build's page for that stem: `plain` now maps to `libs` in the installed
/// index, and the old entry's `libs` topic describes something else.
#[test]
fn test_lookup_upgrade_moving_alias_serves_no_other_topic() {
    let r = find_r();
    let dir = TempDir::new().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    let installed = install_fixture(&r, &library);

    let mut fixture = Fixture::over(dir, &[library]);
    let target = fixture.target("helpfixture::plain\n", "helpfixture::plain");
    fixture
        .cache
        .insert(&r, &installed, &[base_library(&r)])
        .unwrap()
        .unwrap();

    let index = installed.dir().join("help").join("AnIndex");
    let contents = std::fs::read_to_string(&index).unwrap();
    std::fs::write(&index, contents.replace("plain\tplain", "plain\tlibs")).unwrap();
    rewrite_description(&installed, "Version: 1.0.0", "Version: 2.0.0");

    assert_eq!(
        fixture.cache.lookup(&fixture.db, &target, "plain").unwrap(),
        HelpLookup::NotDocumented
    );
}
