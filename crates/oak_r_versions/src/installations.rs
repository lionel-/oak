use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use aether_r_process::r_executable;
use aether_r_process::run_text;
use aether_r_process::ResultFile;
use aether_r_process::RunOptions;

use crate::version::RVersion;

/// Limits the probe that asks the server's R for its home when it can't be
/// derived from the executable.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bytes read from the start of `bin/R` to find `R_HOME_DIR`, which R's
/// shell wrapper sets in its first lines, along with any relocatable
/// override that follows.
const SCRIPT_HEAD_BYTES: u64 = 4096;

/// One R installation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Installation {
    executable: PathBuf,
    home: Option<PathBuf>,
    version: Option<RVersion>,
    devel: bool,
    runnable: bool,
    server: bool,
}

impl Installation {
    /// The executable path to use when starting R. The server's R keeps the
    /// path supplied by the host. Other installations prefer the canonical
    /// executable under their `R_HOME`, if it resolves to the same home, to
    /// avoid aliases such as macOS's `R.framework/Resources` or rig's `current`.
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// The canonical `R_HOME`. Only the server's R can lack one.
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// Only the server's R can lack a version, when neither its `R_HOME`
    /// nor a probe yields one.
    pub fn version(&self) -> Option<RVersion> {
        self.version
    }

    /// Whether this is the R the host gave the server.
    pub fn is_server(&self) -> bool {
        self.server
    }

    /// Whether `include/Rversion.h` identifies an R-devel build.
    pub(crate) fn is_devel(&self) -> bool {
        self.devel
    }

    /// False for a recognized binary architecture that differs from the
    /// host's. Unknown architectures and universal binaries count as runnable.
    pub(crate) fn is_runnable(&self) -> bool {
        self.runnable
    }

    /// An installation that discovery didn't inspect, for tests that inject
    /// an installation list.
    #[cfg(any(test, feature = "testing"))]
    pub fn fake(executable: &str, version: Option<RVersion>, server: bool) -> Self {
        Self {
            executable: PathBuf::from(executable),
            home: None,
            version,
            devel: false,
            runnable: true,
            server,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_devel(mut self) -> Self {
        self.devel = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_foreign_arch(mut self) -> Self {
        self.runnable = false;
        self
    }
}

/// The R installations a project pin can choose from. Discovery always keeps
/// the server's R and deduplicates installations by canonical `R_HOME`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installations {
    server: Installation,
    others: Vec<Installation>,
}

impl Installations {
    /// Find installations from `R_HOME`, the Windows registry (every
    /// registered version), `PATH`, standard install locations, and
    /// per-version install directories (macOS's `R.framework/Versions`,
    /// `/opt/R` on Linux as rig and Posit's builds use, `R\R-*` under Program
    /// Files and the per-user programs directory on Windows).
    ///
    /// Versions come from `<R_HOME>/library/base/DESCRIPTION`. If inspecting
    /// the server's executable fails to identify an installation, ask that R
    /// for its home in a subprocess. Other candidates are never started and
    /// are skipped if their home or version cannot be read.
    pub fn discover(server_r: &Path) -> Self {
        Self::discover_from(&Sources::system(server_r))
    }

    pub(crate) fn discover_from(sources: &Sources) -> Self {
        let server = inspect_server(&sources.server, sources.host_arch);

        let mut seen: HashSet<PathBuf> = server.home.iter().cloned().collect();
        let mut others = Vec::new();

        for candidate in sources.candidates() {
            let Some(installation) = inspect(&candidate, sources.host_arch) else {
                continue;
            };
            let Some(home) = &installation.home else {
                continue;
            };
            if seen.insert(home.clone()) {
                log::trace!(
                    "Found R {version:?} at {executable}",
                    version = installation.version,
                    executable = installation.executable.display()
                );
                others.push(installation);
            }
        }

        Self { server, others }
    }

    /// `server` must be the server's R, see [`Installation::fake()`].
    #[cfg(any(test, feature = "testing"))]
    pub fn from_parts(server: Installation, others: Vec<Installation>) -> Self {
        Self { server, others }
    }

    pub fn server(&self) -> &Installation {
        &self.server
    }

    /// The server's R first, then the others in discovery order.
    pub fn iter(&self) -> impl Iterator<Item = &Installation> {
        std::iter::once(&self.server).chain(self.others.iter())
    }
}

/// Discovery inputs, kept separate so tests can supply fake installation trees.
pub(crate) struct Sources {
    pub(crate) server: PathBuf,
    /// R executables, possibly symlinks or missing.
    pub(crate) executables: Vec<PathBuf>,
    pub(crate) version_dirs: Vec<VersionDir>,
    /// As in `std::env::consts::ARCH`.
    pub(crate) host_arch: &'static str,
}

/// A directory whose entries named `<prefix>*` are installations with their
/// `R_HOME` at `<entry>/<home_subpath>`.
pub(crate) struct VersionDir {
    pub(crate) parent: PathBuf,
    pub(crate) prefix: &'static str,
    pub(crate) home_subpath: &'static str,
}

impl Sources {
    fn system(server: &Path) -> Self {
        let mut executables = Vec::new();

        if let Some(home) = std::env::var_os("R_HOME") {
            executables.extend(r_executable(Path::new(&home)));
        }
        executables.extend(
            registry_homes()
                .iter()
                .filter_map(|home| r_executable(home)),
        );
        if let Ok(on_path) = which::which_all_global("R") {
            executables.extend(on_path);
        }
        executables.extend(STANDARD_LOCATIONS.iter().map(PathBuf::from));

        Self {
            server: server.to_path_buf(),
            executables,
            version_dirs: system_version_dirs(),
            host_arch: std::env::consts::ARCH,
        }
    }

    fn candidates(&self) -> Vec<PathBuf> {
        let mut candidates = self.executables.clone();
        for dir in &self.version_dirs {
            candidates.extend(
                version_dir_homes(dir)
                    .iter()
                    .filter_map(|home| r_executable(home)),
            );
        }
        candidates
    }
}

/// Sorted by name so discovery order, which breaks ties between equal
/// versions, doesn't depend on the file system's listing order.
fn version_dir_homes(dir: &VersionDir) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(&dir.parent) else {
        return Vec::new();
    };
    let mut names: Vec<_> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name())
        .filter(|name| {
            name.to_str()
                .is_some_and(|name| name.starts_with(dir.prefix) && !name.starts_with('.'))
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| dir.parent.join(name).join(dir.home_subpath))
        .collect()
}

/// Where R's own installers, Homebrew and rig put R when it isn't on `PATH`.
/// Editors started from a desktop launcher often get a minimal `PATH`. The
/// macOS framework path is the `Current` version, which the CRAN installer
/// and `rig default` point at.
#[cfg(target_os = "macos")]
pub(crate) const STANDARD_LOCATIONS: &[&str] = &[
    "/Library/Frameworks/R.framework/Resources/bin/R",
    "/opt/homebrew/bin/R",
    "/usr/local/bin/R",
];

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) const STANDARD_LOCATIONS: &[&str] =
    &["/opt/R/current/bin/R", "/usr/bin/R", "/usr/local/bin/R"];

/// Windows uses registry entries for the default installation and
/// [`system_version_dirs()`] for versioned installation directories,
/// so no fixed executable paths are needed here.
#[cfg(windows)]
pub(crate) const STANDARD_LOCATIONS: &[&str] = &[];

#[cfg(target_os = "macos")]
fn system_version_dirs() -> Vec<VersionDir> {
    vec![VersionDir {
        parent: PathBuf::from("/Library/Frameworks/R.framework/Versions"),
        prefix: "",
        home_subpath: "Resources",
    }]
}

#[cfg(all(unix, not(target_os = "macos")))]
fn system_version_dirs() -> Vec<VersionDir> {
    vec![VersionDir {
        parent: PathBuf::from("/opt/R"),
        prefix: "",
        home_subpath: "",
    }]
}

/// The CRAN installer puts machine-wide installs in `Program Files\R` and
/// per-user installs in `%LOCALAPPDATA%\Programs\R`, one `R-<version>`
/// directory each.
#[cfg(windows)]
fn system_version_dirs() -> Vec<VersionDir> {
    let program_files = std::env::var_os("ProgramFiles").map(|dir| PathBuf::from(dir).join("R"));
    let user_programs =
        std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Programs").join("R"));
    [program_files, user_programs]
        .into_iter()
        .flatten()
        .map(|parent| VersionDir {
            parent,
            prefix: "R-",
            home_subpath: "",
        })
        .collect()
}

#[cfg(not(windows))]
fn registry_homes() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(windows)]
fn registry_homes() -> Vec<PathBuf> {
    crate::windows_registry::r_homes()
}

/// Keep the host's executable path even when inspection and probing fail,
/// so unpinned projects and unmatched pins still have a fallback.
fn inspect_server(server: &Path, host_arch: &'static str) -> Installation {
    let inspected = inspect(server, host_arch).or_else(|| {
        let home = probe_home(server)?;
        installation_at_home(server.to_path_buf(), &home, host_arch)
    });

    match inspected {
        Some(installation) => Installation {
            executable: server.to_path_buf(),
            server: true,
            ..installation
        },
        None => {
            log::warn!(
                "Can't determine the version of R at {server}",
                server = server.display()
            );
            Installation {
                executable: server.to_path_buf(),
                home: None,
                version: None,
                devel: false,
                runnable: true,
                server: true,
            }
        },
    }
}

/// Inspect an executable without starting it. Reject candidates whose home
/// or base version cannot be read.
fn inspect(executable: &Path, host_arch: &'static str) -> Option<Installation> {
    let executable = canonicalize(executable).ok()?;
    let Some(home) = derive_home(&executable) else {
        log::trace!(
            "Skipping R at {executable}: can't find its R_HOME",
            executable = executable.display()
        );
        return None;
    };
    let stable = stable_executable(&home).unwrap_or(executable);
    installation_at_home(stable, &home, host_arch)
}

fn installation_at_home(
    executable: PathBuf,
    home: &Path,
    host_arch: &'static str,
) -> Option<Installation> {
    let version = read_base_version(home)?;
    Some(Installation {
        executable,
        home: Some(home.to_path_buf()),
        version: Some(version),
        devel: is_devel(home),
        runnable: binary_arch(home).is_none_or(|arch| arch.runs_on(host_arch)),
        server: false,
    })
}

/// R's Unix wrapper uses `R_HOME_DIR`, which can point outside the wrapper's
/// own installation, for example to macOS's current framework version.
/// Trust a literal `R_HOME_DIR` rather than the wrapper's location, and
/// reject it if it lacks a base package. A relocatable wrapper's home is
/// derived from its location instead. Without `R_HOME_DIR`, infer the home
/// from the parent of `bin`, allowing an `x64` or `i386` subdirectory on
/// Windows.
fn derive_home(executable: &Path) -> Option<PathBuf> {
    match script_home(executable) {
        ScriptHome::Literal(home) => {
            let home = canonicalize(&home).ok()?;
            return has_base(&home).then_some(home);
        },
        ScriptHome::Relocatable => return relocatable_home(executable),
        ScriptHome::Absent => {},
    }

    let mut bin = executable.parent()?;
    if bin
        .file_name()
        .is_some_and(|name| name == "x64" || name == "i386")
    {
        bin = bin.parent()?;
    }
    if bin.file_name()? != "bin" {
        return None;
    }
    let home = canonicalize(bin.parent()?).ok()?;
    has_base(&home).then_some(home)
}

/// What a wrapper's `R_HOME_DIR` assignments say about its home.
enum ScriptHome {
    /// Not a shell script, or no non-empty assignment.
    Absent,
    /// A single assignment of a literal path.
    Literal(PathBuf),
    /// Several assignments, or one computed by the shell. Posit's portable
    /// builds keep the build-time literal and add a later assignment
    /// computed from the script's location, so the literal can be stale.
    Relocatable,
}

/// Only unindented assignments count. R's wrapper also assigns `R_HOME_DIR`
/// inside an `if` block that chooses between `lib` and `lib64` while the
/// home is still the configured one, which doesn't change a normal
/// install's home.
fn script_home(executable: &Path) -> ScriptHome {
    let mut head = Vec::new();
    let read =
        File::open(executable).and_then(|file| file.take(SCRIPT_HEAD_BYTES).read_to_end(&mut head));
    if read.is_err() || !head.starts_with(b"#!") {
        return ScriptHome::Absent;
    }
    let head = String::from_utf8_lossy(&head);
    let assignments: Vec<&str> = head
        .lines()
        .filter_map(|line| line.strip_prefix("R_HOME_DIR="))
        .collect();

    let [value] = assignments.as_slice() else {
        return if assignments.is_empty() {
            ScriptHome::Absent
        } else {
            ScriptHome::Relocatable
        };
    };
    let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
    if value.is_empty() {
        ScriptHome::Absent
    } else if value.contains(['$', '`']) {
        ScriptHome::Relocatable
    } else {
        ScriptHome::Literal(PathBuf::from(value))
    }
}

/// Rather than evaluate the shell, try the homes Posit's portable builds
/// compute from the wrapper's resolved location: `<dir>/..` for
/// `<home>/bin/R`, and `<dir>/../lib/R` for the top-level `<prefix>/bin/R`.
fn relocatable_home(executable: &Path) -> Option<PathBuf> {
    let parent = executable.parent()?.parent()?;
    [parent.to_path_buf(), parent.join("lib").join("R")]
        .iter()
        .filter_map(|home| canonicalize(home).ok())
        .find(|home| has_base(home))
}

/// Use the canonical executable under `home` only if its wrapper also selects
/// `home`. A version-specific wrapper can still point at a mutable alias.
fn stable_executable(home: &Path) -> Option<PathBuf> {
    let executable = canonicalize(&r_executable(home)?).ok()?;
    (derive_home(&executable).as_deref() == Some(home)).then_some(executable)
}

/// [`fs::canonicalize()`] without the verbatim prefix it adds on Windows.
/// Canonical paths are used to start R and appear in messages.
fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    let simplified = canonical.to_str().and_then(strip_verbatim_prefix);
    Ok(simplified.map(PathBuf::from).unwrap_or(canonical))
}

/// Turn `\\?\C:\R` into `C:\R` and `\\?\UNC\server\share` into
/// `\\server\share`. Other verbatim paths, such as `\\?\Volume{...}`, have
/// no plain spelling and are left alone.
pub(crate) fn strip_verbatim_prefix(path: &str) -> Option<String> {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{rest}"));
    }
    let rest = path.strip_prefix(r"\\?\")?;
    let mut chars = rest.chars();
    let is_drive = chars
        .next()
        .is_some_and(|drive| drive.is_ascii_alphabetic()) &&
        chars.next() == Some(':');
    is_drive.then(|| rest.to_string())
}

fn base_description(home: &Path) -> PathBuf {
    home.join("library").join("base").join("DESCRIPTION")
}

fn has_base(home: &Path) -> bool {
    base_description(home).is_file()
}

fn read_base_version(home: &Path) -> Option<RVersion> {
    let path = base_description(home);
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) => {
            log::trace!("Can't read {path}: {err:?}", path = path.display());
            return None;
        },
    };
    let version = contents
        .lines()
        .find_map(|line| line.strip_prefix("Version:"))
        .and_then(|version| RVersion::parse(version.trim()));
    if version.is_none() {
        log::warn!("No R version in {path}", path = path.display());
    }
    version
}

/// Read R-devel status from `include/Rversion.h`. If the file is absent,
/// unreadable or has no development marker, treat the build as a release.
fn is_devel(home: &Path) -> bool {
    fs::read_to_string(home.join("include").join("Rversion.h"))
        .is_ok_and(|header| header.contains("R_STATUS \"Under development"))
}

/// Probe only the server's R, so discovery does not start every candidate.
fn probe_home(server: &Path) -> Option<PathBuf> {
    let result = match ResultFile::new() {
        Ok(result) => result,
        Err(err) => {
            log::warn!("Can't probe R's home: {err:?}");
            return None;
        },
    };
    let options = RunOptions {
        timeout: Some(PROBE_TIMEOUT),
        args: &[result.arg()],
        ..Default::default()
    };
    let script =
        "writeLines(enc2utf8(R.home()), commandArgs(trailingOnly = TRUE)[[1L]], useBytes = TRUE)";
    let output = match run_text(server, script, &options) {
        Ok(output) => output,
        Err(err) => {
            log::warn!(
                "Can't ask R at {server} for its home: {err:?}",
                server = server.display()
            );
            return None;
        },
    };
    if !output.status.success() {
        log::warn!(
            "R at {server} failed to report its home: {status}",
            server = server.display(),
            status = output.status
        );
        return None;
    }
    let home = match result.read() {
        Ok(Some(home)) => home,
        Ok(None) => {
            log::warn!(
                "R at {server} exited without reporting its home",
                server = server.display()
            );
            return None;
        },
        Err(err) => {
            log::warn!(
                "Can't read the home R at {server} reported: {err:?}",
                server = server.display()
            );
            return None;
        },
    };
    canonicalize(Path::new(home.trim())).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinaryArch {
    /// A Mach-O universal binary, assumed to include the host.
    Universal,
    Named(&'static str),
}

impl BinaryArch {
    fn runs_on(&self, host_arch: &str) -> bool {
        match self {
            BinaryArch::Universal => true,
            BinaryArch::Named(arch) => *arch == host_arch,
        }
    }
}

/// The architecture of `<home>/bin/exec/R`, from its Mach-O or ELF header.
/// `None` when unknown, including on Windows, where R has no `bin/exec`.
///
/// Selection excludes recognized foreign architectures, even those that can
/// run through emulation, such as `x86_64` on Apple silicon. The server's R is
/// exempt from that filter.
fn binary_arch(home: &Path) -> Option<BinaryArch> {
    let mut header = [0u8; 20];
    File::open(home.join("bin").join("exec").join("R"))
        .ok()?
        .read_exact(&mut header)
        .ok()?;
    parse_binary_arch(&header)
}

fn parse_binary_arch(header: &[u8; 20]) -> Option<BinaryArch> {
    const MACH_O_64: [u8; 4] = [0xcf, 0xfa, 0xed, 0xfe];
    const MACH_O_FAT: [u8; 4] = [0xca, 0xfe, 0xba, 0xbe];
    const ELF: [u8; 4] = [0x7f, b'E', b'L', b'F'];
    const CPU_TYPE_X86_64: u32 = 0x0100_0007;
    const CPU_TYPE_ARM64: u32 = 0x0100_000c;
    const EM_X86_64: u16 = 0x3e;
    const EM_AARCH64: u16 = 0xb7;
    const ELF_LITTLE_ENDIAN: u8 = 1;

    let magic = [header[0], header[1], header[2], header[3]];
    if magic == MACH_O_FAT {
        return Some(BinaryArch::Universal);
    }
    if magic == MACH_O_64 {
        let cpu = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        return match cpu {
            CPU_TYPE_X86_64 => Some(BinaryArch::Named("x86_64")),
            CPU_TYPE_ARM64 => Some(BinaryArch::Named("aarch64")),
            _ => None,
        };
    }
    if magic == ELF && header[5] == ELF_LITTLE_ENDIAN {
        let machine = u16::from_le_bytes([header[18], header[19]]);
        return match machine {
            EM_X86_64 => Some(BinaryArch::Named("x86_64")),
            EM_AARCH64 => Some(BinaryArch::Named("aarch64")),
            _ => None,
        };
    }
    None
}
