use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::UNIX_EPOCH;

use oak_db::OakDatabase;

use super::source_handler::Gate;
use super::utils::test_client;
use super::utils::world_with_source_fetching;
use super::utils::write_sources;
use super::utils::DescriptionWriter;
use crate::handlers::Handlers;
use crate::harness::TestHandlers;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::sidecar::PackageFacts;
use crate::sidecar::SidecarHandler;
use crate::sidecar::SidecarPackage;
use crate::sidecar::SidecarRequest;
use crate::sidecar::SidecarResponse;
use crate::sidecar::SidecarScheduler;
use crate::sources::SourceScheduler;

/// Supplies canned primitive stubs, lazy data names and export names, and
/// records requests. An optional [`Gate`] holds each response so tests can
/// request completions or change the library while a batch is running.
///
/// Lazy data and export names are keyed by package name, so tests can
/// configure packages that are installed after startup and have no `Package`
/// yet. A requested lazy data list defaults to empty, but requested export
/// names default to `None` (unknown), because an empty list would claim the
/// package exports nothing.
pub struct TestSidecarHandler {
    /// Keeps the stub files on disk until the handler is dropped.
    directory: tempfile::TempDir,
    stubs: Vec<(&'static str, &'static str)>,
    /// Behind a `Mutex` so a test can answer differently after an upgrade.
    lazy_data: Mutex<HashMap<String, Vec<String>>>,
    /// Package names for which the handler returns `None`, simulating a
    /// failed lazy data read. Tests can clear failures without replacing
    /// the shared handler.
    failing: Mutex<HashSet<String>>,
    /// Export names by package name. Requested packages missing here get
    /// `None`.
    export_names: Mutex<HashMap<String, Vec<String>>>,
    /// Omit `primitive_stubs` for `base` to simulate failed generation.
    /// Tests can clear the failure without replacing the shared handler.
    fails_stubs: AtomicBool,
    panics: bool,
    gate: Option<Gate>,
    calls: Mutex<Vec<SidecarRequest>>,
}

impl TestSidecarHandler {
    pub fn new(stubs: Vec<(&'static str, &'static str)>) -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
            stubs,
            lazy_data: Mutex::new(HashMap::new()),
            failing: Mutex::default(),
            export_names: Mutex::default(),
            fails_stubs: AtomicBool::new(false),
            panics: false,
            gate: None,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn gated(gate: Gate, stubs: Vec<(&'static str, &'static str)>) -> Self {
        Self {
            gate: Some(gate),
            ..Self::new(stubs)
        }
    }

    /// Panics in [`Self::handle()`] after recording the request.
    pub fn panicking() -> Self {
        Self {
            panics: true,
            ..Self::new(Vec::new())
        }
    }

    /// Answer `names` for package `name` when the request passes its
    /// `Rdata.rds`.
    pub fn with_lazy_data(self, name: &str, names: &[&str]) -> Self {
        self.set_lazy_data(name, names);
        self
    }

    /// Supply `names` for package `name`. A gated request reads these names
    /// after the gate is released, so this can also affect an in-flight batch.
    pub fn set_lazy_data(&self, name: &str, names: &[&str]) {
        let names = names.iter().map(|name| name.to_string()).collect();
        self.lazy_data
            .lock()
            .unwrap()
            .insert(name.to_string(), names);
    }

    /// Return `None` for package `name`'s lazy data request to simulate a
    /// failed read, rather than a successful read with no names.
    pub fn with_failure(self, name: &str) -> Self {
        self.set_lazy_data_failure(name, true);
        self
    }

    /// Control whether package `name`'s lazy data read returns `None`.
    /// Gated requests read this setting after release, so changes can affect
    /// an in-flight batch.
    pub fn set_lazy_data_failure(&self, name: &str, fails: bool) {
        let mut failing = self.failing.lock().unwrap();
        if fails {
            failing.insert(name.to_string());
        } else {
            failing.remove(name);
        }
    }

    /// Answer `names` for package `name` when the request asks for its export
    /// names. Packages not configured here get `None`, simulating a failed
    /// read.
    pub fn with_export_names(self, name: &str, names: &[&str]) -> Self {
        self.set_export_names(name, names);
        self
    }

    pub fn set_export_names(&self, name: &str, names: &[&str]) {
        let names = names.iter().map(|name| name.to_string()).collect();
        self.export_names
            .lock()
            .unwrap()
            .insert(name.to_string(), names);
    }

    /// Omit `primitive_stubs` for `base`'s request to simulate failed stub
    /// generation.
    pub fn with_stub_failure(self) -> Self {
        self.set_stub_failure(true);
        self
    }

    /// Control whether `base`'s response omits `primitive_stubs`.
    /// Gated requests read this setting after release, so changes can affect
    /// an in-flight batch.
    pub fn set_stub_failure(&self, fails: bool) {
        self.fails_stubs.store(fails, Ordering::SeqCst);
    }

    /// Requests passed to `handle()`, in call order.
    pub fn calls(&self) -> &Mutex<Vec<SidecarRequest>> {
        &self.calls
    }
}

impl SidecarHandler for TestSidecarHandler {
    fn handle(&self, request: &SidecarRequest) -> SidecarResponse {
        self.calls.lock().unwrap().push(request.clone());

        if self.panics {
            panic!("Test panic in the sidecar job");
        }

        if let Some(gate) = &self.gate {
            gate.wait();
        }

        let packages = request
            .packages()
            .iter()
            .map(|package| {
                let fails_stubs = self.fails_stubs.load(Ordering::SeqCst);
                let primitive_stubs = (package.has_primitives() && !fails_stubs).then(|| {
                    let directory = self.directory.path().join("primitives");
                    write_sources(&directory, &self.stubs);
                    directory
                });
                PackageFacts {
                    package: package.package(),
                    primitive_stubs,
                    lazy_data: self.lazy_data(package),
                    export_names: self.export_names(package),
                }
            })
            .collect();

        SidecarResponse { packages }
    }
}

impl TestSidecarHandler {
    fn lazy_data(&self, package: &SidecarPackage) -> Option<Vec<String>> {
        // The index is `<library>/<name>/data/Rdata.rds`.
        let name = package
            .lazy_data_file()?
            .parent()?
            .parent()?
            .file_name()?
            .to_str()?;

        if self.failing.lock().unwrap().contains(name) {
            return None;
        }

        let names = self.lazy_data.lock().unwrap();
        Some(names.get(name).cloned().unwrap_or_default())
    }

    fn export_names(&self, package: &SidecarPackage) -> Option<Vec<String>> {
        // The directory is `<library>/<name>`.
        let name = package.export_names_dir()?.file_name()?.to_str()?;
        self.export_names.lock().unwrap().get(name).cloned()
    }
}

/// Disable source fetching so tests can isolate sidecar scheduling.
pub fn sidecar_state(
    db: OakDatabase,
    sidecar: Arc<TestSidecarHandler>,
) -> GlobalState<TestHandlers> {
    sidecar_state_with(TestHandlers, db, sidecar)
}

/// Disable source fetching to isolate sidecar scheduling, using `handlers`
/// as the host.
pub fn sidecar_state_with<H: Handlers>(
    handlers: H,
    db: OakDatabase,
    sidecar: Arc<TestSidecarHandler>,
) -> GlobalState<H> {
    let scheduler = SourceScheduler::new_with_config_resolved(None);
    GlobalState::from_parts(
        handlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(scheduler)
            .with_sidecar_scheduler(SidecarScheduler::new(Some(sidecar))),
    )
}

/// Replace the installation of package `name` under `library`, adding an
/// empty `data/Rdata.rds` when `rdata` is set. Setting the `DESCRIPTION` mtime
/// to `mtime_seconds` after the Unix epoch lets tests control revisions
/// without depending on the filesystem's timestamp resolution.
pub fn install_package(library: &Path, name: &str, mtime_seconds: u64, rdata: bool) {
    let dir = library.join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }

    let mut description = DescriptionWriter::new()
        .package(name)
        .version("0.0.0")
        .built("dummy");
    if name == "base" {
        description = description.field("Priority", "base");
    }
    description.write_installed(&dir);

    if rdata {
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data").join("Rdata.rds"), "").unwrap();
    }

    set_description_mtime(&dir, mtime_seconds);
}

/// Set the `DESCRIPTION` mtime of the package in `dir` to `mtime_seconds`
/// after the Unix epoch, leaving its contents alone.
pub fn set_description_mtime(dir: &Path, mtime_seconds: u64) {
    std::fs::File::options()
        .write(true)
        .open(dir.join("DESCRIPTION"))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(mtime_seconds))
        .unwrap();
}
