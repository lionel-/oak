use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use crate::spec::PinSpec;
use crate::spec::RRange;
use crate::spec::VersionPin;
use crate::version::parse_version;
use crate::version::ParsedVersion;

const RIG_LOCK: &str = "rproj.lock";
const RIG_MANIFEST: &str = "rproj.toml";
const RV_LOCK: &str = "rv.lock";
const RV_MANIFEST: &str = "rproject.toml";
const RENV_LOCK: &str = "renv.lock";

/// Files that can pin a project's R version, relative to the project
/// directory. A directory holding any of them bounds pin inheritance, see
/// [`find_pin()`].
pub const PIN_FILES: &[&str] = &[RIG_LOCK, RIG_MANIFEST, RV_LOCK, RV_MANIFEST, RENV_LOCK];

/// In precedence order: when tools disagree within one directory, the first
/// wins. Projects usually move from renv to a newer tool, so a leftover
/// `renv.lock` loses to its replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PinTool {
    Rig,
    Rv,
    Renv,
}

impl fmt::Display for PinTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PinTool::Rig => "rig",
            PinTool::Rv => "rv",
            PinTool::Renv => "renv",
        })
    }
}

/// One tool's R version pin and the file it came from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Pin {
    pub spec: PinSpec,
    pub tool: PinTool,
    pub file: PathBuf,
}

/// The pin that applies to an environment, with the pins of other tools in
/// the same directory that no version satisfies together with it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProjectPin {
    pub pin: Pin,
    pub conflicts: Vec<Pin>,
}

/// Find the pin for the environment in `env_dir`, inside workspace root
/// `root`.
///
/// The pin comes from the nearest directory at or above `env_dir`, up to and
/// including `root`, that holds any of [`PIN_FILES`]. That directory bounds
/// the search even when none of its files yields a pin: a nested project
/// with its own `renv.lock` doesn't inherit its parent's R, even if the lock
/// is malformed. Malformed files are logged and contribute no pin, so a
/// malformed lock falls back to the same tool's manifest.
///
/// When `env_dir` isn't inside `root`, only `env_dir` is searched.
pub fn find_pin(env_dir: &Path, root: &Path) -> Option<ProjectPin> {
    let pin_dir = if env_dir.starts_with(root) {
        env_dir
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
            .find(|dir| has_pin_file(dir))?
    } else {
        Some(env_dir).filter(|dir| has_pin_file(dir))?
    };
    directory_pin(pin_dir)
}

fn has_pin_file(dir: &Path) -> bool {
    PIN_FILES.iter().any(|file| dir.join(file).is_file())
}

/// Precedence between tools in one directory: rig, then rv, then renv.
fn directory_pin(dir: &Path) -> Option<ProjectPin> {
    let mut pins = [rig_pin(dir), rv_pin(dir), renv_pin(dir)]
        .into_iter()
        .flatten();

    let pin = pins.next()?;
    let conflicts = pins
        .filter(|other| !pin.spec.is_compatible_with(&other.spec))
        .collect();
    Some(ProjectPin { pin, conflicts })
}

/// The lock records the R version of each target it was solved for. The
/// manifest gives a requirement under `[dependencies]` or a list of versions
/// in `[tool.rig] r-versions`; the list names the versions the project is
/// solved for, so it is preferred over the requirement.
fn rig_pin(dir: &Path) -> Option<Pin> {
    let lock = dir.join(RIG_LOCK);
    if let Some(table) = read_toml(&lock) {
        match rig_lock_spec(&table, std::env::consts::ARCH, std::env::consts::OS) {
            Some(spec) => return Some(pin(spec, PinTool::Rig, lock)),
            None => log::warn!("No R version in `{}`", lock.display()),
        }
    }

    let manifest = dir.join(RIG_MANIFEST);
    let table = read_toml(&manifest)?;
    let spec = rig_manifest_spec(&table, &manifest)?;
    Some(pin(spec, PinTool::Rig, manifest))
}

/// Targets for other platforms are ignored when at least one target fits
/// the host, so a lock solved for macOS and Linux pins each host to its own
/// target's R.
pub(crate) fn rig_lock_spec(table: &toml::Table, arch: &str, os: &str) -> Option<PinSpec> {
    let targets = table.get("targets")?.as_array()?;
    let targets: Vec<(&str, VersionPin)> = targets
        .iter()
        .filter_map(|target| {
            let target = target.as_table()?;
            let version = parse_version(target.get("r_version")?.as_str()?)?;
            let platform = target
                .get("platform")
                .and_then(|platform| platform.as_str())
                .unwrap_or("");
            Some((platform, VersionPin::from_parsed(version)))
        })
        .collect();

    let fits_host = |platform: &str| platform_fits_host(platform, arch, os);
    let any_fits = targets.iter().any(|(platform, _)| fits_host(platform));

    let mut versions: Vec<VersionPin> = Vec::new();
    for (platform, version) in targets {
        if any_fits && !fits_host(platform) {
            continue;
        }
        if !versions.contains(&version) {
            versions.push(version);
        }
    }

    if versions.is_empty() {
        return None;
    }
    Some(PinSpec::OneOf(versions))
}

/// Platforms are target triples such as `aarch64-apple-darwin` or
/// `x86_64-unknown-linux-gnu`. A `source` target fits every host.
fn platform_fits_host(platform: &str, arch: &str, os: &str) -> bool {
    if platform == "source" {
        return true;
    }
    let Some(platform_arch) = platform.split('-').next() else {
        return false;
    };
    let platform_arch = match platform_arch {
        "arm64" => "aarch64",
        other => other,
    };
    let os_fits = match os {
        "macos" => platform.contains("darwin"),
        "windows" => platform.contains("windows") || platform.contains("mingw"),
        other => platform.contains(other),
    };
    platform_arch == arch && os_fits
}

fn rig_manifest_spec(table: &toml::Table, manifest: &Path) -> Option<PinSpec> {
    let listed = table
        .get("tool")
        .and_then(|tool| tool.get("rig"))
        .and_then(|rig| rig.get("r-versions"));
    if let Some(listed) = listed {
        let versions: Option<Vec<VersionPin>> = listed.as_array().map(|versions| {
            versions
                .iter()
                .filter_map(|version| {
                    let text = version.as_str()?;
                    let parsed = parse_version(text);
                    if parsed.is_none() {
                        log::warn!(
                            "Ignoring R version `{text}` in `{}`: only versions like `4.5` or `4.5.1` are supported",
                            manifest.display()
                        );
                    }
                    parsed.map(VersionPin::from_parsed)
                })
                .collect()
        });
        match versions {
            Some(versions) if !versions.is_empty() => return Some(PinSpec::OneOf(versions)),
            _ => log::warn!(
                "No usable `[tool.rig] r-versions` in `{}`",
                manifest.display()
            ),
        }
    }

    let requirement = table.get("dependencies")?.get("R")?;
    let Some(text) = requirement.as_str() else {
        log::warn!(
            "The `R` requirement in `{}` isn't a string",
            manifest.display()
        );
        return None;
    };
    let range = RRange::parse(text);
    if range.is_none() {
        log::warn!(
            "Can't parse the `R` requirement `{text}` in `{}`",
            manifest.display()
        );
    }
    range.map(PinSpec::Range)
}

/// `rv.lock` records only the minor version. A manifest version with a patch
/// in the same minor refines it to that exact version; one in another minor
/// loses to the lock.
fn rv_pin(dir: &Path) -> Option<Pin> {
    let lock = dir.join(RV_LOCK);
    let manifest = dir.join(RV_MANIFEST);

    let manifest_version = read_toml(&manifest).and_then(|table| {
        let version = rv_manifest_version(&table);
        if version.is_none() {
            log::warn!("No `[project] r_version` in `{}`", manifest.display());
        }
        version
    });

    let lock_version = read_toml(&lock).and_then(|table| {
        let version = table
            .get("r_version")
            .and_then(|version| version.as_str())
            .and_then(parse_version);
        if version.is_none() {
            log::warn!("No R version in `{}`", lock.display());
        }
        version
    });

    let (version, file) = match (lock_version, manifest_version) {
        (Some(locked), Some(ParsedVersion::Exact(exact)))
            if VersionPin::from_parsed(locked).minor_version() == exact.minor_version() =>
        {
            (ParsedVersion::Exact(exact), manifest)
        },
        (Some(locked), _) => (locked, lock),
        (None, Some(declared)) => (declared, manifest),
        (None, None) => return None,
    };
    Some(pin(
        PinSpec::OneOf(vec![VersionPin::from_parsed(version)]),
        PinTool::Rv,
        file,
    ))
}

/// rv's own rule: a version with a patch is exact, one without is a minor
/// version.
fn rv_manifest_version(table: &toml::Table) -> Option<ParsedVersion> {
    let version = table.get("project")?.get("r_version")?.as_str()?;
    parse_version(version)
}

fn renv_pin(dir: &Path) -> Option<Pin> {
    let lock = dir.join(RENV_LOCK);
    let contents = read_file(&lock)?;
    let json: serde_json::Value = match serde_json::from_str(&contents) {
        Ok(json) => json,
        Err(err) => {
            log::warn!("Can't parse `{}`: {err}", lock.display());
            return None;
        },
    };
    let version = json
        .get("R")
        .and_then(|r| r.get("Version"))
        .and_then(|version| version.as_str())
        .and_then(parse_version);
    let Some(version) = version else {
        log::warn!("No `R.Version` in `{}`", lock.display());
        return None;
    };
    Some(pin(
        PinSpec::OneOf(vec![VersionPin::from_parsed(version)]),
        PinTool::Renv,
        lock,
    ))
}

fn pin(spec: PinSpec, tool: PinTool, file: PathBuf) -> Pin {
    Pin { spec, tool, file }
}

fn read_toml(path: &Path) -> Option<toml::Table> {
    let contents = read_file(path)?;
    match contents.parse::<toml::Table>() {
        Ok(table) => Some(table),
        Err(err) => {
            log::warn!("Can't parse `{}`: {err}", path.display());
            None
        },
    }
}

/// `None` when the file is absent, or unreadable (logged).
fn read_file(path: &Path) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(contents) => Some(contents),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            log::warn!("Can't read `{}`: {err:?}", path.display());
            None
        },
    }
}
