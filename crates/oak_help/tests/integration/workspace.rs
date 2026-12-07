//! Help for workspace packages: topic lookup through the indexed saved Rd
//! files, render identities and renders. Tests that render need R on the
//! `PATH`.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use aether_path::FilePath;
use aether_r_process::CancelledError;
use aether_r_process::TimeoutError;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::DbInputs;
use oak_db::OakDatabase;
use oak_db::RBuild;
use oak_help::HelpCache;
use oak_help::HelpCandidate;
use oak_help::HelpJob;
use oak_help::HelpJobId;
use oak_help::HelpLookup;
use oak_help::HelpTarget;
use oak_help::InstalledPackage;
use oak_ide::documentation_target;
use oak_scan::DbScan;
use oak_scan::ScanRequest;
use oak_scan::ScanScheduler;
use oak_scan::list_libraries;
use tempfile::TempDir;

use crate::utils::base_library;
use crate::utils::find_r;
use crate::utils::forward_slashes;
use crate::utils::install_source;
#[cfg(unix)]
use crate::utils::r_with_env;
use crate::utils::run_r;
use crate::utils::staging_dirs;

const BUILT: &str = "R 4.5.1; ; 2026-01-01 00:00:00 UTC; unix";

/// A database over a workspace in `project/` with saved Rd files indexed, and
/// libraries `library/` followed by `extra`, with a help cache in `cache/`.
struct Fixture {
    db: OakDatabase,
    scheduler: ScanScheduler,
    cache: Arc<HelpCache>,
    extra: Vec<PathBuf>,
    dir: TempDir,
}

impl Fixture {
    fn new(extra: &[PathBuf]) -> Self {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        std::fs::create_dir_all(dir.path().join("library")).unwrap();
        let mut scheduler = ScanScheduler::new();
        scheduler.set_index_workspace_rd(true);
        let cache = Arc::new(HelpCache::open_in(dir.path().join("cache")).unwrap());
        let mut fixture = Self {
            db: OakDatabase::new(),
            scheduler,
            cache,
            extra: extra.to_vec(),
            dir,
        };
        fixture.set_library_paths(&[]);
        fixture
    }

    /// Resolve the default environment to `library/`, then `more`, then the
    /// fixture's extra libraries.
    fn set_library_paths(&mut self, more: &[PathBuf]) {
        let mut paths = vec![self.library()];
        paths.extend_from_slice(more);
        paths.extend_from_slice(&self.extra);
        self.db.set_library_paths(&paths);
    }

    /// Replace the cache with one that renders workspace topics with `r`.
    fn with_workspace_r(mut self, r: &Path) -> Self {
        let cache = HelpCache::open_in(self.dir.path().join("cache")).unwrap();
        self.cache = Arc::new(cache.with_workspace_r(r.to_path_buf()));
        self
    }

    fn library_paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.library()];
        paths.extend_from_slice(&self.extra);
        paths
    }

    fn project(&self) -> PathBuf {
        self.dir.path().join("project")
    }

    fn library(&self) -> PathBuf {
        self.dir.path().join("library")
    }

    fn scan(&mut self) {
        let project = self.project();
        let requests = self.scheduler.set_workspace_paths(&mut self.db, &[project]);
        self.drain(requests);
    }

    /// Deliver watched-file notifications for `paths`.
    fn changed(&mut self, paths: &[PathBuf]) {
        let paths = paths
            .iter()
            .map(|path| FilePath::from_path_buf(path.clone()).unwrap())
            .collect();
        let requests = self.scheduler.apply_watcher_events(&mut self.db, paths);
        self.drain(requests);
    }

    fn drain(&mut self, mut requests: Vec<ScanRequest>) {
        while let Some(request) = requests.pop() {
            let completed = request.run();
            requests.extend(self.scheduler.apply_scan_completed(&mut self.db, completed));
        }
    }

    /// Snapshot the documentation target for the last occurrence of
    /// `expression` in a script at the workspace root.
    fn target(&mut self, code: &str, expression: &str) -> HelpTarget {
        let path = FilePath::from_path_buf(self.project().join("script.R")).unwrap();
        let file = self.db.upsert_editor(path, code.to_string());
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

    /// Look up `pkg::alias`.
    fn lookup(&mut self, pkg: &str, alias: &str) -> HelpLookup {
        let target = self.target(&format!("{pkg}::{alias}\n"), &format!("{pkg}::{alias}"));
        self.cache.lookup(&self.db, &target, alias).unwrap()
    }

    fn job(&mut self, pkg: &str, alias: &str) -> HelpJob {
        job(self.lookup(pkg, alias))
    }

    fn id(&mut self, pkg: &str, alias: &str) -> HelpJobId {
        self.job(pkg, alias).id()
    }

    fn html(&mut self, pkg: &str, alias: &str) -> String {
        match self.lookup(pkg, alias) {
            HelpLookup::Html(html) => html,
            lookup => panic!("Expected HTML, got {lookup:?}"),
        }
    }
}

fn job(lookup: HelpLookup) -> HelpJob {
    match lookup {
        HelpLookup::Render(job) => job,
        lookup => panic!("Expected a render job, got {lookup:?}"),
    }
}

/// Write `contents` with an mtime later than any earlier save, so every save
/// gets a new file revision even when the size is unchanged.
fn save(path: &Path, contents: impl AsRef<[u8]>) {
    static SAVES: AtomicU64 = AtomicU64::new(1);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
    let mtime = SystemTime::now() + Duration::from_secs(SAVES.fetch_add(1, Ordering::Relaxed));
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

/// A workspace package in `dir` exporting `exports`, each defined as a
/// function, with `fields` appended to its `DESCRIPTION`.
fn workspace_package(dir: &Path, name: &str, fields: &str, exports: &[&str]) {
    save(
        &dir.join("DESCRIPTION"),
        format!("Package: {name}\nVersion: 1.0.0\nTitle: Workspace\n{fields}"),
    );
    let namespace: String = exports
        .iter()
        .map(|name| format!("export({name})\n"))
        .collect();
    save(&dir.join("NAMESPACE"), namespace);
    let code: String = exports
        .iter()
        .map(|name| format!("{name} <- function() NULL\n"))
        .collect();
    save(&dir.join("R").join("code.R"), code);
}

fn topic(name: &str, aliases: &[&str], description: &str) -> String {
    let aliases: String = aliases
        .iter()
        .map(|alias| format!("\\alias{{{alias}}}\n"))
        .collect();
    format!("\\name{{{name}}}\n{aliases}\\title{{Topic {name}}}\n\\description{{{description}}}\n")
}

/// A package installed in `library` without R. `fields` are appended to its
/// `DESCRIPTION`, which has `Built` only when `built` is given.
fn fake_installed(
    library: &Path,
    name: &str,
    fields: &str,
    built: Option<&str>,
    namespace: &str,
    aliases: Option<&str>,
) {
    let dir = library.join(name);
    let built = built
        .map(|built| format!("Built: {built}\n"))
        .unwrap_or_default();
    save(
        &dir.join("DESCRIPTION"),
        format!("Package: {name}\nVersion: 1.0.0\n{built}{fields}"),
    );
    save(&dir.join("NAMESPACE"), namespace);
    // The library scanner lists a directory as an installed package only when
    // it has `Meta/package.rds`.
    save(&dir.join("Meta").join("package.rds"), "");
    if let Some(aliases) = aliases {
        save(&dir.join("help").join("AnIndex"), aliases);
    }
}

#[test]
fn test_lookup_workspace_topic_names_render_job() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("checkout");
    workspace_package(&root, "wspkg", "", &["f"]);
    save(&root.join("man").join("f.Rd"), topic("f", &["f"], "F."));
    fixture.scan();

    let target = fixture.target("wspkg::f\n", "wspkg::f");
    let [HelpCandidate::Workspace(candidate)] = target.candidates() else {
        panic!(
            "Expected one workspace candidate, got {:?}",
            target.candidates()
        );
    };
    assert_eq!(candidate.name(), "wspkg");
    assert!(target.candidates()[0].is_current(&fixture.db, target.environment()));

    let job = job(fixture.cache.lookup(&fixture.db, &target, "f").unwrap());
    assert_eq!(job.installed(), None);
    assert_eq!(job.package_name(), "wspkg");
    assert_eq!(job.library_paths(), [fixture.library()]);
    assert!(!fixture.cache.is_cached(&job));
    assert_eq!(job.id(), fixture.id("wspkg", "f"));
    assert_eq!(job.attempt(), fixture.job("wspkg", "f").attempt());
}

#[test]
fn test_lookup_workspace_waits_for_unresolved_environment() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["f", "g"]);
    save(&root.join("man").join("f.Rd"), topic("f", &["f"], "F."));
    fixture.scan();
    let target = fixture.target("wspkg::f\n", "wspkg::f");

    fixture.db.mark_default_environment_unresolved();
    assert_eq!(
        fixture.cache.lookup(&fixture.db, &target, "f").unwrap(),
        HelpLookup::NotReady
    );
    // A topic absent from the package needs no library paths.
    assert_eq!(
        fixture.cache.lookup(&fixture.db, &target, "g").unwrap(),
        HelpLookup::NotDocumented
    );

    fixture.set_library_paths(&[]);
    let job = job(fixture.cache.lookup(&fixture.db, &target, "f").unwrap());
    assert_eq!(job.library_paths(), [fixture.library()]);
}

#[test]
fn test_lookup_workspace_follows_same_size_alias_rename() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["foo", "bar"]);
    let rd = root.join("man").join("topic.Rd");
    save(&rd, topic("topic", &["foo"], "Topic."));
    fixture.scan();
    let before = fixture.id("wspkg", "foo");
    assert_eq!(fixture.lookup("wspkg", "bar"), HelpLookup::NotDocumented);

    save(&rd, topic("topic", &["bar"], "Topic."));
    fixture.changed(&[rd]);

    assert_eq!(fixture.lookup("wspkg", "foo"), HelpLookup::NotDocumented);
    assert_ne!(fixture.id("wspkg", "bar"), before);
}

/// The last topic in pkgload's `rd_files()` order wins: `B.Rd` sorts after
/// `a.Rd` by lowercase name.
#[test]
fn test_lookup_workspace_duplicate_alias_selects_last_topic() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["dup", "onlya", "onlyb"]);
    save(
        &root.join("man").join("a.Rd"),
        topic("a", &["dup", "onlya"], "A."),
    );
    save(
        &root.join("man").join("B.Rd"),
        topic("B", &["dup", "onlyb"], "B."),
    );
    fixture.scan();

    let dup = fixture.id("wspkg", "dup");
    assert_eq!(dup, fixture.id("wspkg", "onlyb"));
    assert_ne!(dup, fixture.id("wspkg", "onlya"));
}

#[test]
fn test_lookup_workspace_falls_back_to_topic_file_name() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["named", "other"]);
    save(
        &root.join("man").join("named.Rd"),
        topic("named", &["other"], "Named."),
    );
    fixture.scan();

    assert_eq!(fixture.id("wspkg", "named"), fixture.id("wspkg", "other"));
}

/// An installed package re-exports a workspace function. The defining
/// workspace package comes first, and lookup falls through to the
/// re-exporter's page while the workspace package has no topic.
#[test]
fn test_lookup_workspace_without_topic_falls_through_to_reexporter() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["f"]);
    save(
        &root.join("man").join("other.Rd"),
        topic("other", &["other"], "Other."),
    );
    let library = fixture.library();
    fake_installed(
        &library,
        "outer",
        "",
        Some(BUILT),
        "importFrom(wspkg, f)\nexport(f)\n",
        Some("f\treexports\n"),
    );
    fixture.set_library_paths(&[]);
    fixture.scan();

    let target = fixture.target("outer::f\n", "outer::f");
    let outer = InstalledPackage::new(
        library,
        String::from("outer"),
        String::from("1.0.0"),
        String::from(BUILT),
    )
    .unwrap();
    assert!(matches!(
        target.candidates(),
        [HelpCandidate::Workspace(wspkg), HelpCandidate::Installed { package: installed, .. }]
            if wspkg.name() == "wspkg" && *installed == outer
    ));
    let reexporter = job(fixture.cache.lookup(&fixture.db, &target, "f").unwrap());
    assert_eq!(reexporter.installed(), Some(&outer));

    let rd = root.join("man").join("f.Rd");
    save(&rd, topic("f", &["f"], "F."));
    fixture.changed(&[rd]);
    let defining = job(fixture.cache.lookup(&fixture.db, &target, "f").unwrap());
    assert_eq!(defining.package_name(), "wspkg");
}

/// A re-export's defining package renders with the R of its own library's
/// home environment, not the importer's.
#[test]
fn test_reexport_renders_with_the_defining_librarys_build() {
    let mut fixture = Fixture::new(&[]);
    let defining = fixture.library();
    let importing = fixture.dir.path().join("importing");
    fake_installed(
        &defining,
        "inner",
        "",
        Some(BUILT),
        "export(f)\n",
        Some("f\tf\n"),
    );
    fake_installed(
        &importing,
        "outer",
        "",
        Some(BUILT),
        "importFrom(inner, f)\nexport(f)\n",
        Some("f\treexports\n"),
    );
    fixture.scan();
    let [project] = <[_; 1]>::try_from(fixture.db.reconcile_environments()).unwrap();
    let default = fixture.db.default_environment();
    fixture.db.resolve_environment(
        default,
        list_libraries(vec![defining.clone()]),
        Some(RBuild::new("defining-R")),
    );
    fixture.db.resolve_environment(
        project,
        list_libraries(vec![importing.clone(), defining.clone()]),
        Some(RBuild::new("importing-R")),
    );
    fixture.changed(&[defining.join("inner"), importing.join("outer")]);

    let target = fixture.target("outer::f\n", "outer::f");
    assert_eq!(target.environment(), project);
    let builds: Vec<_> = target
        .candidates()
        .iter()
        .map(|candidate| (candidate.name(), candidate.r_build(&fixture.db)))
        .collect();
    assert_eq!(builds, [
        ("inner", Some(RBuild::new("defining-R"))),
        ("outer", Some(RBuild::new("importing-R"))),
    ]);
    let job = job(fixture.cache.lookup(&fixture.db, &target, "f").unwrap());
    assert_eq!(job.package_name(), "inner");
    assert_eq!(job.r(), Some(&RBuild::new("defining-R")));
}

/// A workspace package shadows an installed copy of the same name, which
/// lookup never reads.
#[test]
fn test_lookup_workspace_ignores_same_name_installed_copy() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["f", "g"]);
    save(&root.join("man").join("f.Rd"), topic("f", &["f"], "F."));
    let library = fixture.library();
    fake_installed(
        &library,
        "wspkg",
        "",
        Some(BUILT),
        "export(f, g)\n",
        Some("f\tf\ng\tg\n"),
    );
    fixture.set_library_paths(&[]);
    fixture.scan();

    let target = fixture.target("wspkg::g\n", "wspkg::g");
    assert!(matches!(target.candidates(), [HelpCandidate::Workspace(_)]));
    assert_eq!(
        fixture.cache.lookup(&fixture.db, &target, "g").unwrap(),
        HelpLookup::NotDocumented
    );
    let installed = InstalledPackage::new(
        library,
        String::from("wspkg"),
        String::from("1.0.0"),
        String::from(BUILT),
    )
    .unwrap();
    let db = &fixture.db;
    let handle = db
        .library_roots()
        .roots(db)
        .iter()
        .flat_map(|root| root.packages(db))
        .copied()
        .find(|package| package.name(db) == "wspkg")
        .unwrap();
    let candidate = HelpCandidate::Installed {
        package: installed,
        handle,
    };
    assert!(!candidate.is_current(db, target.environment()));
}

#[test]
fn test_lookup_skips_removed_workspace_package() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["f"]);
    save(&root.join("man").join("f.Rd"), topic("f", &["f"], "F."));
    fixture.scan();
    let target = fixture.target("wspkg::f\n", "wspkg::f");

    let description = root.join("DESCRIPTION");
    std::fs::remove_file(&description).unwrap();
    fixture.changed(&[description]);

    assert!(!target.candidates()[0].is_current(&fixture.db, target.environment()));
    assert_eq!(
        fixture.cache.lookup(&fixture.db, &target, "f").unwrap(),
        HelpLookup::NotDocumented
    );
}

/// A topic deleted before the watcher reports it stops the search instead of
/// falling through to later candidates.
#[test]
fn test_lookup_unreported_deletion_is_unavailable() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["f"]);
    let rd = root.join("man").join("f.Rd");
    save(&rd, topic("f", &["f"], "F."));
    fixture.scan();

    std::fs::remove_file(&rd).unwrap();
    assert_eq!(fixture.lookup("wspkg", "f"), HelpLookup::Unavailable);

    fixture.changed(&[rd]);
    assert_eq!(fixture.lookup("wspkg", "f"), HelpLookup::NotDocumented);
}

#[test]
fn test_job_id_follows_selected_inputs_only() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["f", "g"]);
    let f = root.join("man").join("f.Rd");
    let g = root.join("man").join("g.Rd");
    let local = root.join("man").join("macros").join("local.Rd");
    save(&f, topic("f", &["f"], "F."));
    save(&g, topic("g", &["g"], "G."));
    save(&local, "\\newcommand{\\localmac}{one}\n");
    fixture.scan();
    let initial = fixture.id("wspkg", "f");

    save(&g, topic("g", &["g"], "Another G."));
    fixture.changed(std::slice::from_ref(&g));
    assert_eq!(fixture.id("wspkg", "f"), initial);

    save(&f, topic("f", &["f"], "F!"));
    fixture.changed(std::slice::from_ref(&f));
    let topic_edit = fixture.id("wspkg", "f");
    assert_ne!(topic_edit, initial);

    save(&local, "\\newcommand{\\localmac}{two}\n");
    fixture.changed(std::slice::from_ref(&local));
    let macro_edit = fixture.id("wspkg", "f");
    assert_ne!(macro_edit, topic_edit);

    let description = root.join("DESCRIPTION");
    save(
        &description,
        "Package: wspkg\nVersion: 1.0.1\nTitle: Workspace\n",
    );
    fixture.changed(std::slice::from_ref(&description));
    let description_edit = fixture.id("wspkg", "f");
    assert_ne!(description_edit, macro_edit);

    let extra = fixture.dir.path().join("extra");
    std::fs::create_dir_all(&extra).unwrap();
    fixture.set_library_paths(&[extra]);
    assert_ne!(fixture.id("wspkg", "f"), description_edit);
}

/// The key follows the staged bytes and their package-relative paths, not
/// file revisions: rewriting identical bytes with a new mtime keeps it, and
/// moving a macro file with the same bytes changes it.
#[test]
fn test_job_id_follows_contents_not_revisions() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["f"]);
    let f = root.join("man").join("f.Rd");
    let man_macro = root.join("man").join("macros").join("local.Rd");
    let help_macro = root.join("help").join("macros").join("local.Rd");
    let description = root.join("DESCRIPTION");
    let macro_text = "\\newcommand{\\localmac}{one}\n";
    save(&f, topic("f", &["f"], "F."));
    save(&man_macro, macro_text);
    fixture.scan();
    let initial = fixture.id("wspkg", "f");

    let rewritten = [f, man_macro.clone(), description];
    for path in &rewritten {
        save(path, std::fs::read(path).unwrap());
    }
    fixture.changed(&rewritten);
    assert_eq!(fixture.id("wspkg", "f"), initial);

    std::fs::remove_file(&man_macro).unwrap();
    save(&help_macro, macro_text);
    fixture.changed(&[man_macro, help_macro]);
    assert_ne!(fixture.id("wspkg", "f"), initial);
}

/// Workspace pages depend on the R that renders them, so a cache renders them
/// only with its workspace R. Without one, it refuses before starting R and
/// caches nothing.
#[tokio::test]
async fn test_render_requires_the_cache_workspace_r() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "", &["f"]);
    save(&root.join("man").join("f.Rd"), topic("f", &["f"], "F."));
    fixture.scan();
    let job = fixture.job("wspkg", "f");

    let err = fixture.cache.render_async(&job).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't render workspace help: the help cache has no workspace R"
    );
    assert!(!fixture.cache.is_cached(&job));
    assert_eq!(fixture.lookup("wspkg", "f"), HelpLookup::Render(job));
}

/// `RdMacros` dependencies are resolved through the library roots only, and
/// their identities enter the key through library watcher updates.
#[test]
fn test_job_id_tracks_installed_macro_dependencies() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "RdMacros: macpkg\n", &["f"]);
    save(&root.join("man").join("f.Rd"), topic("f", &["f"], "F."));
    // A same-name workspace package that R wouldn't read macros from
    let shadow = fixture.project().join("macpkg");
    workspace_package(&shadow, "macpkg", "", &[]);
    fixture.scan();
    let missing = fixture.id("wspkg", "f");

    let library = fixture.library();
    fake_installed(&library, "macpkg", "", Some(BUILT), "", None);
    fixture.changed(&[library.join("macpkg")]);
    let installed = fixture.id("wspkg", "f");
    assert_ne!(installed, missing);

    let shadow_description = shadow.join("DESCRIPTION");
    save(
        &shadow_description,
        "Package: macpkg\nVersion: 9.9.9\nTitle: Shadow\n",
    );
    fixture.changed(&[shadow_description]);
    assert_eq!(fixture.id("wspkg", "f"), installed);

    fake_installed(&library, "macpkg", "", Some("rebuilt"), "", None);
    fixture.changed(&[library.join("macpkg")]);
    let rebuilt = fixture.id("wspkg", "f");
    assert_ne!(rebuilt, installed);

    // Without `Built`, and with a cycle back through both packages
    fake_installed(&library, "macpkg", "RdMacros: macpkg2\n", None, "", None);
    fake_installed(
        &library,
        "macpkg2",
        "RdMacros: macpkg, wspkg\n",
        None,
        "",
        None,
    );
    fixture.changed(&[library.join("macpkg"), library.join("macpkg2")]);
    let cyclic = fixture.id("wspkg", "f");
    assert_ne!(cyclic, rebuilt);

    fake_installed(
        &library,
        "macpkg2",
        "RdMacros: macpkg, wspkg\n",
        Some(BUILT),
        "",
        None,
    );
    fixture.changed(&[library.join("macpkg2")]);
    assert_ne!(fixture.id("wspkg", "f"), cyclic);
}

/// `RdMacros` dependencies whose installed `DESCRIPTION` isn't UTF-8, from a
/// latin1 `Title` and `Author`, key by their `Version`, `Built` and
/// `RdMacros`: a same-version rebuild of the direct or the transitive
/// dependency gives a new key. A dependency whose metadata can't be read
/// stops the search, since the key couldn't follow its reinstalls.
#[test]
fn test_job_id_tracks_non_utf8_macro_dependencies() {
    let mut fixture = Fixture::new(&[]);
    let root = fixture.project().join("wspkg");
    workspace_package(&root, "wspkg", "RdMacros: macpkg\n", &["f"]);
    save(&root.join("man").join("f.Rd"), topic("f", &["f"], "F."));
    let library = fixture.library();
    latin1_installed(&library, "macpkg", "RdMacros: macpkg2\n", Some(BUILT));
    fixture.set_library_paths(&[]);
    fixture.scan();
    let missing = fixture.id("wspkg", "f");

    // Without `Built`
    latin1_installed(&library, "macpkg2", "", None);
    fixture.changed(&[library.join("macpkg2")]);
    let unbuilt = fixture.id("wspkg", "f");
    assert_ne!(unbuilt, missing);

    latin1_installed(&library, "macpkg2", "", Some(BUILT));
    fixture.changed(&[library.join("macpkg2")]);
    let transitive = fixture.id("wspkg", "f");
    assert_ne!(transitive, unbuilt);

    let rebuilt = "R 4.5.1; ; 2026-01-01 00:00:01 UTC; unix";
    latin1_installed(&library, "macpkg2", "", Some(rebuilt));
    fixture.changed(&[library.join("macpkg2")]);
    let rebuilt_transitive = fixture.id("wspkg", "f");
    assert_ne!(rebuilt_transitive, transitive);

    latin1_installed(&library, "macpkg", "RdMacros: macpkg2\n", Some(rebuilt));
    fixture.changed(&[library.join("macpkg")]);
    let rebuilt_direct = fixture.id("wspkg", "f");
    assert_ne!(rebuilt_direct, rebuilt_transitive);

    let description = library.join("macpkg2").join("DESCRIPTION");
    let readable = std::fs::read(&description).unwrap();
    save(&description, b"Package: macpkg2\nVersion: 1.0.\xe9\n");
    fixture.changed(&[library.join("macpkg2")]);
    assert_eq!(fixture.lookup("wspkg", "f"), HelpLookup::Unavailable);

    save(&description, readable);
    fixture.changed(&[library.join("macpkg2")]);
    assert_eq!(fixture.id("wspkg", "f"), rebuilt_direct);
}

/// A package installed like [`fake_installed()`], whose `DESCRIPTION` has a
/// latin1 `Title` and `Author` that aren't UTF-8.
fn latin1_installed(library: &Path, name: &str, fields: &str, built: Option<&str>) {
    fake_installed(library, name, fields, built, "", None);
    let description = library.join(name).join("DESCRIPTION");
    let mut bytes = std::fs::read(&description).unwrap();
    bytes.extend_from_slice(b"Title: Caf\xe9\nAuthor: Jos\xe9\nEncoding: latin1\n");
    save(&description, &bytes);
    assert!(std::str::from_utf8(&std::fs::read(&description).unwrap()).is_err());
}

/// Install a package named `macpkg` whose only content is the macro file
/// defining `\depmac` as `text`.
fn install_macro_package(r: &Path, library: &Path, text: &str) {
    let source = TempDir::new().unwrap();
    let source = source.path().join("macpkg");
    save(
        &source.join("DESCRIPTION"),
        "Package: macpkg\nVersion: 1.0.0\nTitle: Macros\nDescription: Macros.\nAuthor: Posit\nMaintainer: Posit <noreply@posit.co>\nLicense: MIT\n",
    );
    save(&source.join("NAMESPACE"), "");
    save(
        &source.join("man").join("macros").join("dep.Rd"),
        format!("\\newcommand{{\\depmac}}{{{text}}}\n"),
    );
    install_source(r, library, &source);
}

/// A fixture rendering with `r`, with R's base library after `library/`, and
/// the workspace package `wspkg` checked out in `project/checkout`.
fn render_fixture(r: &Path, fields: &str) -> (Fixture, PathBuf) {
    let fixture = Fixture::new(&[base_library(r)]).with_workspace_r(r);
    let root = fixture.project().join("checkout");
    save(
        &root.join("DESCRIPTION"),
        format!("Package: wspkg\nVersion: 2.3.4\nTitle: Workspace\n{fields}"),
    );
    save(&root.join("NAMESPACE"), "export(f)\n");
    save(&root.join("R").join("f.R"), "f <- function() NULL\n");
    (fixture, root)
}

#[tokio::test]
async fn test_render_workspace_topic_with_macros_and_working_directory() {
    let r = find_r();
    let (mut fixture, root) = render_fixture(&r, "Encoding: UTF-8\nRdMacros: macpkg\n");
    let library = fixture.library();
    install_macro_package(&r, &library, "INSTALLED-MACRO");
    // An installed copy of the workspace package with another version
    fake_installed(
        &library,
        "wspkg",
        "",
        Some(BUILT),
        "export(f)\n",
        Some("f\tf\n"),
    );
    // A same-name workspace copy of the macro package
    let shadow = fixture.project().join("macpkg");
    workspace_package(&shadow, "macpkg", "", &[]);
    save(
        &shadow.join("man").join("macros").join("dep.Rd"),
        "\\newcommand{\\depmac}{WORKSPACE-MACRO}\n",
    );

    save(
        &root.join("man").join("macros").join("local.Rd"),
        "\\newcommand{\\localmac}{LOCAL-MACRO}\n",
    );
    save(
        &root.join("help").join("macros").join("help.Rd"),
        "\\newcommand{\\helpmac}{HELP-MACRO}\n",
    );
    save(&root.join("inst").join("note.txt"), "RELATIVE-READ\n");
    std::fs::create_dir_all(root.join("man").join("figures")).unwrap();
    save(
        &root.join("man").join("f.Rd"),
        r#"\name{f}
\alias{f}
\title{F topic}
\description{
\localmac{} \helpmac{} \depmac{}
\Sexpr[stage=render,results=text]{readLines("inst/note.txt")}
\Sexpr[stage=render,results=text]{grDevices::pdf(file.path("man", "figures", "generated.pdf")); graphics::plot(1); invisible(grDevices::dev.off()); "FIGURE-WRITTEN"}
}
"#,
    );
    fixture.set_library_paths(&[]);
    fixture.scan();

    let job = fixture.job("wspkg", "f");
    assert_eq!(job.library_paths(), fixture.library_paths());
    assert!(fixture.cache.render_async(&job).await.unwrap());
    assert!(fixture.cache.is_cached(&job));
    assert!(staging_dirs(&fixture.dir.path().join("cache")).is_empty());

    let html = fixture.html("wspkg", "f");
    assert!(html.contains("LOCAL-MACRO"));
    assert!(html.contains("HELP-MACRO"));
    assert!(html.contains("INSTALLED-MACRO"));
    assert!(!html.contains("WORKSPACE-MACRO"));
    assert!(html.contains("RELATIVE-READ"));
    assert!(html.contains("FIGURE-WRITTEN"));
    assert!(
        root.join("man")
            .join("figures")
            .join("generated.pdf")
            .is_file()
    );
    assert!(html.contains("Package <em>wspkg</em> version 2.3.4"));

    // Workspace pages live in the cache instance, not on disk.
    let reopened = HelpCache::open_in(fixture.dir.path().join("cache"))
        .unwrap()
        .with_workspace_r(r.clone());
    assert!(!reopened.is_cached(&job));
    let target = fixture.target("wspkg::f\n", "wspkg::f");
    assert_eq!(
        reopened.lookup(&fixture.db, &target, "f").unwrap(),
        HelpLookup::Render(job)
    );
}

/// Package names can't collide with the files R writes its result to, here
/// for a page and for a render failure.
#[tokio::test]
async fn test_render_package_named_like_result_files() {
    let r = find_r();
    let mut fixture = Fixture::new(&[base_library(&r)]).with_workspace_r(&r);
    let page = fixture.project().join("page");
    workspace_package(&page, "topic.html", "", &["f"]);
    save(
        &page.join("man").join("f.Rd"),
        topic("f", &["f"], "PAGE-TOPIC"),
    );
    let failure = fixture.project().join("failure");
    workspace_package(&failure, "failure.txt", "", &["f"]);
    save(
        &failure.join("man").join("f.Rd"),
        topic(
            "f",
            &["f"],
            r#"\Sexpr[stage=render,results=text]{stop("broken on purpose")}"#,
        ),
    );
    fixture.scan();

    let job = fixture.job("topic.html", "f");
    assert!(fixture.cache.render_async(&job).await.unwrap());
    assert!(fixture.html("topic.html", "f").contains("PAGE-TOPIC"));

    let job = fixture.job("failure.txt", "f");
    assert!(fixture.cache.render_async(&job).await.unwrap());
    assert_eq!(fixture.lookup("failure.txt", "f"), HelpLookup::Failed);
}

/// Build and install stage `\Sexpr`s are left as pkgload's `dev_help()`
/// leaves them with its default `stage = "render"`.
#[tokio::test]
async fn test_render_stage_matches_pkgload() {
    let r = find_r();
    if run_r(&r, "cat(requireNamespace('pkgload', quietly = TRUE))") != "TRUE" {
        eprintln!("Skipping: pkgload isn't installed");
        return;
    }
    let (mut fixture, root) = render_fixture(&r, "");
    let rd = root.join("man").join("f.Rd");
    save(
        &rd,
        r#"\name{f}
\alias{f}
\title{F topic}
\description{
\Sexpr[stage=build,results=text]{paste0("BUILD", "-STAGE")}
\Sexpr[stage=install,results=text]{paste0("INSTALL", "-STAGE")}
\Sexpr[stage=render,results=text]{paste0("RENDER", "-STAGE")}
}
"#,
    );
    fixture.scan();

    let job = fixture.job("wspkg", "f");
    assert!(fixture.cache.render_async(&job).await.unwrap());
    let html = fixture.html("wspkg", "f");

    let out = fixture.dir.path().join("pkgload.html");
    run_r(
        &r,
        &format!(
            "pkgload:::topic_write_html(list(path = '{rd}', pkg = 'wspkg', stage = 'render'), '{out}')",
            rd = forward_slashes(&rd),
            out = forward_slashes(&out),
        ),
    );
    let pkgload = std::fs::read_to_string(&out).unwrap();

    for marker in ["BUILD-STAGE", "INSTALL-STAGE", "RENDER-STAGE"] {
        assert_eq!(html.contains(marker), pkgload.contains(marker));
    }
    assert!(html.contains("RENDER-STAGE"));
}

#[cfg(unix)]
#[tokio::test]
async fn test_render_latin1_topic_under_c_locale() {
    let r = find_r();
    let bin = TempDir::new().unwrap();
    let r_c = r_with_env(&r, bin.path(), "LC_ALL=C");
    let (mut fixture, root) = render_fixture(&r_c, "Encoding: latin1\n");
    let mut rd = topic("f", &["f"], "").into_bytes();
    let description = b"\\description{caf\xe9}\n";
    let end = rd.len() - "\\description{}\n".len();
    rd.truncate(end);
    rd.extend_from_slice(description);
    save(&root.join("man").join("f.Rd"), rd);
    fixture.scan();

    let job = fixture.job("wspkg", "f");
    assert!(fixture.cache.render_async(&job).await.unwrap());
    assert!(fixture.html("wspkg", "f").contains("caf\u{e9}"));
}

#[tokio::test]
async fn test_render_failure_is_cached() {
    let r = find_r();
    let (mut fixture, root) = render_fixture(&r, "");
    save(
        &root.join("man").join("f.Rd"),
        topic(
            "f",
            &["f"],
            r#"\Sexpr[stage=render,results=text]{stop("broken on purpose")}"#,
        ),
    );
    fixture.scan();

    let job = fixture.job("wspkg", "f");
    assert!(fixture.cache.render_async(&job).await.unwrap());
    assert!(fixture.cache.is_cached(&job));
    assert_eq!(fixture.lookup("wspkg", "f"), HelpLookup::Failed);

    // Rewriting the same bytes, as `devtools::document()` does for an
    // unchanged topic, keeps the cached result.
    let rd = root.join("man").join("f.Rd");
    save(&rd, std::fs::read(&rd).unwrap());
    fixture.changed(&[rd]);
    assert_eq!(fixture.lookup("wspkg", "f"), HelpLookup::Failed);
}

#[tokio::test]
async fn test_render_timeout_and_cancellation_are_retryable() {
    let r = find_r();
    let (mut fixture, root) = render_fixture(&r, "");
    save(&root.join("man").join("f.Rd"), topic("f", &["f"], "F."));
    fixture.scan();
    let job = fixture.job("wspkg", "f");
    let cache_root = fixture.dir.path().join("cache");

    let impatient = Arc::new(
        HelpCache::open_in(cache_root.clone())
            .unwrap()
            .with_workspace_r(r.clone())
            .with_timeout(Duration::from_millis(1)),
    );
    let err = impatient.render_async(&job).await.unwrap_err();
    assert!(err.is::<TimeoutError>());
    assert!(!impatient.is_cached(&job));
    assert!(staging_dirs(&cache_root).is_empty());

    let err = fixture
        .cache
        .render_async_until_cancelled(&job, std::future::ready(()))
        .await
        .unwrap_err();
    assert!(err.is::<CancelledError>());
    assert!(!fixture.cache.is_cached(&job));
    assert_eq!(
        fixture.lookup("wspkg", "f"),
        HelpLookup::Render(job.clone())
    );
    assert!(staging_dirs(&cache_root).is_empty());

    assert!(fixture.cache.render_async(&job).await.unwrap());
    assert!(fixture.html("wspkg", "f").contains("F."));
}

/// Saves that land after lookup don't reach the job: R renders the bytes the
/// key was derived from, and once the watcher reports the saves, lookup asks
/// for a new render instead of serving the older page.
#[tokio::test]
async fn test_render_uses_job_snapshot_not_later_saves() {
    let r = find_r();
    let (mut fixture, root) = render_fixture(&r, "");
    let rd = root.join("man").join("f.Rd");
    let local = root.join("man").join("macros").join("local.Rd");
    let description = root.join("DESCRIPTION");
    save(&rd, topic("f", &["f"], "OLD-TOPIC \\localmac{}"));
    save(&local, "\\newcommand{\\localmac}{OLD-MACRO}\n");
    fixture.scan();
    let job = fixture.job("wspkg", "f");

    save(&rd, topic("f", &["f"], "NEW-TOPIC \\localmac{}"));
    save(&local, "\\newcommand{\\localmac}{NEW-MACRO}\n");
    save(
        &description,
        "Package: wspkg\nVersion: 9.0.0\nTitle: Workspace\n",
    );
    assert!(fixture.cache.render_async(&job).await.unwrap());

    let html = fixture.html("wspkg", "f");
    assert!(html.contains("OLD-TOPIC"));
    assert!(html.contains("OLD-MACRO"));
    assert!(html.contains("version 2.3.4"));

    fixture.changed(&[rd, local, description]);
    let current = fixture.job("wspkg", "f");
    assert_ne!(current.id(), job.id());
    assert!(fixture.cache.render_async(&current).await.unwrap());
    let html = fixture.html("wspkg", "f");
    assert!(html.contains("NEW-TOPIC"));
    assert!(html.contains("NEW-MACRO"));
    assert!(html.contains("version 9.0.0"));
}

/// R changes a transitive dependency declaration during the render, after
/// a preflight check would already have seen the expected build.
#[tokio::test]
async fn test_macro_dependency_changes_during_render() {
    let r = find_r();
    let (mut fixture, root) = render_fixture(&r, "RdMacros: macpkg\n");
    install_macro_package(&r, &fixture.library(), "INSTALLED-MACRO");
    save(
        &root.join("man").join("f.Rd"),
        topic(
            "f",
            &["f"],
            r#"\Sexpr[stage=render,results=text]{cat("RdMacros: otherpkg\n", file=system.file("DESCRIPTION", package="macpkg"), append=TRUE); "rendered"}"#,
        ),
    );
    fixture.scan();
    let job = fixture.job("wspkg", "f");
    assert!(!fixture.cache.render_async(&job).await.unwrap());
    assert!(!fixture.cache.is_cached(&job));
}

/// A missing `RdMacros` package that gets installed, then rebuilt, gives a new
/// key and a page using its current macros each time.
#[tokio::test]
async fn test_render_follows_macro_dependency_installs() {
    let r = find_r();
    let (mut fixture, root) = render_fixture(&r, "RdMacros: macpkg\n");
    save(
        &root.join("man").join("f.Rd"),
        topic("f", &["f"], "Macro: \\depmac{}"),
    );
    fixture.scan();

    let missing = fixture.job("wspkg", "f");
    assert!(fixture.cache.render_async(&missing).await.unwrap());
    let page = fixture.lookup("wspkg", "f");
    assert!(!matches!(page, HelpLookup::Render(_)));
    assert!(!format!("{page:?}").contains("INSTALLED-MACRO"));

    let library = fixture.library();
    install_macro_package(&r, &library, "INSTALLED-MACRO");
    fixture.changed(&[library.join("macpkg")]);
    let installed = fixture.job("wspkg", "f");
    assert_ne!(installed.id(), missing.id());

    let backup = TempDir::new_in(library.parent().unwrap()).unwrap();
    let package = library.join("macpkg");
    std::fs::rename(&package, backup.path().join("macpkg")).unwrap();
    install_macro_package(&r, &library, "REBUILT-MACRO");
    // A reinstall within the same second as the first keeps `Built`.
    let description = library.join("macpkg").join("DESCRIPTION");
    let contents = std::fs::read_to_string(&description).unwrap();
    let contents = contents
        .lines()
        .map(|line| match line.starts_with("Built:") {
            true => format!("Built: {BUILT}"),
            false => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    save(&description, contents + "\n");
    fixture.changed(&[library.join("macpkg")]);
    let rebuilt = fixture.job("wspkg", "f");
    assert_ne!(rebuilt.id(), installed.id());
    assert!(!fixture.cache.render_async(&installed).await.unwrap());
    assert!(fixture.cache.render_async(&rebuilt).await.unwrap());
    assert!(fixture.html("wspkg", "f").contains("REBUILT-MACRO"));

    std::fs::remove_dir_all(&package).unwrap();
    std::fs::rename(backup.path().join("macpkg"), &package).unwrap();
    fixture.changed(&[package]);
    let restored = fixture.job("wspkg", "f");
    assert_eq!(restored.id(), installed.id());
    assert!(fixture.cache.render_async(&restored).await.unwrap());
    assert!(fixture.html("wspkg", "f").contains("INSTALLED-MACRO"));
}
