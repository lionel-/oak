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
/// directory. A pin file doesn't make its directory an environment, but a
/// change to one can change the pin of every environment at or below its
/// directory, see [`find_pin()`].
pub const PIN_FILES: &[&str] = &[RIG_LOCK, RIG_MANIFEST, RV_LOCK, RV_MANIFEST, RENV_LOCK];

/// Tool precedence within one directory, from highest to lowest.
/// A rig or rv pin takes priority over a leftover `renv.lock`.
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

/// The chosen pin, and the pins in its directory that disagree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProjectPin {
    pub pin: Pin,
    /// The directory's pins, in tool order, that accept no version in common
    /// with at least one other pin there. May include `pin`. Empty when all
    /// pins agree.
    pub conflicts: Vec<Pin>,
}

/// Find the pin for the environment in `env_dir`, inside workspace root
/// `root`.
///
/// The pin comes from the nearest directory at or above `env_dir`, up to and
/// including `root`, that yields a pin. A directory whose pin files give no
/// pin, such as an `rproj.toml` without an `R` requirement, doesn't hide its
/// parent's pin. Unreadable or malformed files are logged and contribute
/// nothing. For rig and rv, an unusable lock falls back to the tool's
/// manifest.
///
/// When `env_dir` isn't inside `root`, only `env_dir` is searched.
pub fn find_pin(env_dir: &Path, root: &Path) -> Option<ProjectPin> {
    if !env_dir.starts_with(root) {
        return directory_pin(env_dir);
    }
    env_dir
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .find_map(directory_pin)
}

fn directory_pin(dir: &Path) -> Option<ProjectPin> {
    let pins: Vec<Pin> = [rig_pin(dir), rv_pin(dir), renv_pin(dir)]
        .into_iter()
        .flatten()
        .collect();

    let conflicts = pins
        .iter()
        .enumerate()
        .filter(|(index, pin)| {
            pins.iter().enumerate().any(|(other_index, other)| {
                other_index != *index && !pin.spec.is_compatible_with(&other.spec)
            })
        })
        .map(|(_, pin)| pin.clone())
        .collect();
    let pin = pins.into_iter().next()?;
    Some(ProjectPin { pin, conflicts })
}

/// Prefer the lock's target versions over the manifest. In the manifest,
/// prefer `[tool.rig] r-versions` over the `[dependencies] R` requirement
/// because the list names the versions to solve for.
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

/// Prefer target versions for the host platform. If no target fits, keep all
/// target versions rather than discarding the lock's pin.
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

    // As in rig, the detailed form `R = { version = ">= 4.5" }` without a
    // `version` means any version.
    let requirement = table.get("dependencies")?.get("R")?;
    let text = match requirement {
        toml::Value::String(text) => text.as_str(),
        toml::Value::Table(detailed) => match detailed.get("version") {
            None => "*",
            Some(toml::Value::String(text)) => text.as_str(),
            Some(_) => {
                log::warn!("The `R` version in `{}` isn't a string", manifest.display());
                return None;
            },
        },
        _ => {
            log::warn!(
                "The `R` requirement in `{}` isn't a string or a table",
                manifest.display()
            );
            return None;
        },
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

/// `rv.lock` records a minor version. An exact manifest version in that minor
/// refines the pin to a patch release. A manifest version in another minor
/// does not override the lock.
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

/// Missing files are expected. Log other read failures before returning `None`.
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
