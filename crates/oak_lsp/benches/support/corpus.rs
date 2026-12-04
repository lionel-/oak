//! The dplyr corpus fixtures and the session helpers the benchmarks share.
//!
//! The dplyr v1.1.4 corpus contains 109 files and 19k lines under `R/`, and
//! 219 R files in all, counting tests and other scripts outside `R/`.
//! It and its eleven CRAN imports live under `target/bench-fixtures/`, so
//! measured runs neither download packages nor use the machine's R library.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use aether_path::AbsPathBuf;
use aether_path::FilePath;
use anyhow::anyhow;
use oak_db::DbInputs;
use oak_db::OakDatabase;
use oak_lsp::harness::LspHarness;
use oak_lsp::harness::LspSession;
use oak_scan::DbScan;
use oak_scan::ScanScheduler;
use oak_source::SourceCache;
use tokio::runtime::Runtime;

/// dplyr v1.1.4. Cloned by tag and checked against this SHA, so the corpus
/// can't drift under a moved tag.
const DPLYR_URL: &str = "https://github.com/tidyverse/dplyr";
const DPLYR_TAG: &str = "v1.1.4";
const DPLYR_SHA: &str = "74de24448833278fc03c8ba5f455aa7c888295b8";

/// dplyr's `Imports`, excluding the base packages `methods` and `utils`.
/// CRAN archives provide the versions released with dplyr v1.1.4.
const PACKAGES: [(&str, &str); 11] = [
    ("R6", "2.5.1"),
    ("cli", "3.6.1"),
    ("generics", "0.1.3"),
    ("glue", "1.6.2"),
    ("lifecycle", "1.0.4"),
    ("magrittr", "2.0.3"),
    ("pillar", "1.9.0"),
    ("rlang", "1.1.2"),
    ("tibble", "3.2.1"),
    ("tidyselect", "1.2.0"),
    ("vctrs", "0.6.5"),
];

/// All benchmark fixtures under `target/bench-fixtures/`.
pub struct Fixtures {
    pub root: PathBuf,
}

impl Fixtures {
    pub fn new() -> Self {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap_or_else(|| panic!("Can't find the workspace root above the oak_lsp crate"));

        Self {
            root: workspace.join("target").join("bench-fixtures"),
        }
    }

    pub fn dplyr(&self) -> PathBuf {
        self.root.join("dplyr")
    }

    /// Provides `DESCRIPTION`, `NAMESPACE` and `Meta/package.rds` stubs so
    /// package discovery treats cached imports as installed.
    pub fn library(&self) -> PathBuf {
        self.root.join("library")
    }

    fn source_cache(&self) -> PathBuf {
        self.root.join("source")
    }

    pub fn open_source_cache(&self) -> SourceCache {
        match SourceCache::open_in(self.source_cache()) {
            Ok(cache) => cache,
            Err(err) => panic!("Failed to open the fixture source cache: {err:?}"),
        }
    }

    pub fn workspace_folder(&self) -> AbsPathBuf {
        self.absolute_dir(self.dplyr())
    }

    pub fn absolute_dir(&self, dir: PathBuf) -> AbsPathBuf {
        match FilePath::from_path_buf(dir).and_then(|path| path.as_file().cloned()) {
            Some(path) => path,
            None => panic!("The bench fixtures are not under an absolute path"),
        }
    }

    /// Download fixtures before benchmarking so measured runs need no network.
    pub fn populate(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        self.clone_dplyr()?;

        let cache = SourceCache::open_in(self.source_cache())?;
        for (name, version) in PACKAGES {
            let root = match cache.get_cran(name, version) {
                Some(root) => root,
                None => {
                    eprintln!("Downloading {name} {version} from CRAN");
                    cache
                        .insert_cran(name, version)
                        .ok_or_else(|| anyhow!("Can't download {name} {version} from CRAN"))?
                },
            };

            let package = self.library().join(name);
            std::fs::create_dir_all(&package)?;
            for metadata in ["DESCRIPTION", "NAMESPACE"] {
                std::fs::write(package.join(metadata), std::fs::read(root.join(metadata))?)?;
            }
            std::fs::create_dir_all(package.join("Meta"))?;
            std::fs::write(package.join("Meta").join("package.rds"), "")?;
        }

        Ok(())
    }

    /// Verify `DPLYR_SHA` because `DPLYR_TAG` can move and existing checkouts
    /// can drift.
    fn clone_dplyr(&self) -> anyhow::Result<()> {
        if !self.dplyr().is_dir() {
            eprintln!("Cloning dplyr {DPLYR_TAG}");
            run_git(&[
                "clone",
                "--filter=blob:none",
                "--single-branch",
                "--branch",
                DPLYR_TAG,
                DPLYR_URL,
                &self.dplyr().to_string_lossy(),
            ])?;
        }

        let head = run_git(&["-C", &self.dplyr().to_string_lossy(), "rev-parse", "HEAD"])?;
        if head.trim() != DPLYR_SHA {
            return Err(anyhow!(
                "{DPLYR_TAG} resolved to {head}, expected {DPLYR_SHA}. Delete {dir} and retry.",
                head = head.trim(),
                dir = self.dplyr().display()
            ));
        }

        Ok(())
    }
}

fn run_git(args: &[&str]) -> anyhow::Result<String> {
    let output = std::process::Command::new("git").args(args).output()?;

    if !output.status.success() {
        return Err(anyhow!(
            "`git {args}` failed: {stderr}",
            args = args.join(" "),
            stderr = String::from_utf8_lossy(&output.stderr)
        ));
    }

    Ok(String::from_utf8(output.stdout)?)
}

/// A harness over the scanned corpus with the fixture imports installed and
/// no editor buffers open. Benchmarks that need session scopes must supply
/// them.
pub fn corpus_harness(fixtures: &Fixtures, cache: &SourceCache) -> anyhow::Result<LspHarness> {
    if !fixtures.dplyr().is_dir() {
        return Err(missing_fixture("the dplyr checkout"));
    }

    let mut db = OakDatabase::new();
    db.set_library_paths(&[fixtures.library()]);
    register_fixture_imports(&mut db, cache)?;
    scan_workspace(&mut db, fixtures.dplyr());

    let mut world = LspHarness::new(db);
    world.set_workspace_folders(vec![fixtures.workspace_folder()]);

    Ok(world)
}

/// The fixture library registers each import as installed. Its sources come
/// from cached CRAN tarballs rather than the machine's R library.
pub fn register_fixture_imports(db: &mut OakDatabase, cache: &SourceCache) -> anyhow::Result<()> {
    for (name, version) in PACKAGES {
        let root = cache
            .get_cran(name, version)
            .ok_or_else(|| missing_fixture(&format!("CRAN sources for {name} {version}")))?;
        let package = db
            .default_environment()
            .package_by_name(db, name)
            .ok_or_else(|| missing_fixture(&format!("library entry for {name}")))?;
        db.set_package_sources(package, &root.join("R"));
    }
    Ok(())
}

pub fn scan_workspace(db: &mut OakDatabase, workspace: PathBuf) {
    let mut scheduler = ScanScheduler::new();
    let requests = scheduler.set_workspace_paths(db, &[workspace]);
    for request in requests {
        let completed = request.run();
        scheduler.apply_scan_completed(db, completed);
    }
}

/// The session's main loop and simulated editor run on the bench thread, as
/// in `#[tokio::test]`. Analysis tasks run on the pool's own threads.
pub fn session_runtime() -> Runtime {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => panic!("Failed to build the session runtime: {err:?}"),
    }
}

/// Time `work`, then settle outside the measurement so leftover work can't
/// overlap the next iteration.
pub fn measure<T>(
    runtime: &Runtime,
    session: &mut LspSession,
    work: impl AsyncFnOnce(&mut LspSession) -> T,
) -> (T, Duration) {
    let start = Instant::now();
    let output = runtime.block_on(work(session));
    let elapsed = start.elapsed();

    runtime.block_on(session.settle());
    (output, elapsed)
}

/// Versions `1..=iters` for successive changes to a document opened at 0.
pub fn document_versions(iters: u64) -> impl Iterator<Item = i32> {
    let Ok(last) = i32::try_from(iters) else {
        panic!("Too many iterations for LSP document versions: {iters}");
    };
    1..=last
}

/// Drop inside the runtime because the simulated editor's peer task belongs
/// to it.
pub fn end_session(runtime: &Runtime, session: LspSession) {
    runtime.block_on(async move { drop(session) });
}

pub fn read_source(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) => panic!("Can't read {path}: {err}", path = path.display()),
    }
}

pub fn missing_fixture(what: &str) -> anyhow::Error {
    anyhow!("Missing {what}. Populate the fixtures with `just bench-fixtures`.")
}
