use std::fmt;
use std::path::PathBuf;

use crate::installations::Installation;
use crate::installations::Installations;
use crate::pins::Pin;
use crate::pins::ProjectPin;
use crate::spec::PinSpec;
use crate::spec::VersionPin;
use crate::version::RVersion;

/// The installation an environment runs, and what to warn the user about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice<'a> {
    pub installation: &'a Installation,
    pub warnings: Vec<PinWarning>,
}

/// A pin mismatch or conflict for the caller to report.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PinWarning {
    /// No installation matches the pin, so the server's R is used.
    Unmatched {
        pin: Pin,
        used_version: Option<RVersion>,
        used_executable: PathBuf,
    },
    /// Other tools in the pin's directory pin versions incompatible with it.
    /// `pin` is the one used.
    Conflict { pin: Pin, others: Vec<Pin> },
}

impl Installations {
    /// Choose an installation for `pin`, or the server's R if no pin is given.
    ///
    /// Installations with unknown versions or recognized foreign architectures
    /// are excluded from matching. The server's R is exempt from the
    /// architecture filter.
    ///
    /// For a version list, first consider matches to any listed exact version.
    /// Only if none match, consider installations with the same major and
    /// minor as any listed version. Thus `4.5.1` can fall back to `4.5.2`.
    /// For a range, consider only installations the range accepts.
    ///
    /// Within the selected group, prefer the server's R, then release builds,
    /// then the newest version, then the earliest in discovery order.
    /// If no installation matches, use the server's R and return a warning.
    /// Conflicting tool pins also produce a warning.
    pub fn choose(&self, pin: Option<&ProjectPin>) -> Choice<'_> {
        let Some(project) = pin else {
            return Choice {
                installation: self.server(),
                warnings: Vec::new(),
            };
        };

        let mut warnings = Vec::new();
        if !project.conflicts.is_empty() {
            warnings.push(PinWarning::Conflict {
                pin: project.pin.clone(),
                others: project.conflicts.clone(),
            });
        }

        let installation = match self.matching(&project.pin.spec) {
            Some(installation) => installation,
            None => {
                let server = self.server();
                warnings.push(PinWarning::Unmatched {
                    pin: project.pin.clone(),
                    used_version: server.version(),
                    used_executable: server.executable().to_path_buf(),
                });
                server
            },
        };

        Choice {
            installation,
            warnings,
        }
    }

    fn matching(&self, spec: &PinSpec) -> Option<&Installation> {
        let eligible = || {
            self.iter().filter_map(|installation| {
                let version = installation.version()?;
                (installation.is_runnable() || installation.is_server())
                    .then_some((installation, version))
            })
        };

        match spec {
            PinSpec::OneOf(versions) => {
                let exact = best(
                    eligible()
                        .filter(|(_, version)| versions.contains(&VersionPin::Exact(*version))),
                );
                exact.or_else(|| {
                    best(eligible().filter(|(_, version)| {
                        versions
                            .iter()
                            .any(|pinned| pinned.minor_version() == version.minor_version())
                    }))
                })
            },
            PinSpec::Range(_) => best(eligible().filter(|(_, version)| spec.accepts(*version))),
        }
    }
}

fn best<'a>(
    candidates: impl Iterator<Item = (&'a Installation, RVersion)>,
) -> Option<&'a Installation> {
    let candidates: Vec<_> = candidates.collect();
    if let Some((server, _)) = candidates
        .iter()
        .find(|(installation, _)| installation.is_server())
    {
        return Some(server);
    }
    // `max_by_key()` keeps the last equal maximum. Reverse discovery order
    // so the earliest discovered installation wins ties.
    candidates
        .iter()
        .rev()
        .max_by_key(|(installation, version)| (!installation.is_devel(), *version))
        .map(|(installation, _)| *installation)
}

impl Choice<'_> {
    pub fn is_server(&self) -> bool {
        self.installation.is_server()
    }
}

impl fmt::Display for PinWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PinWarning::Unmatched {
                pin,
                used_version,
                used_executable,
            } => {
                write!(
                    f,
                    "No installed R matches version {spec} pinned by {tool} in `{file}`. Using ",
                    spec = pin.spec,
                    tool = pin.tool,
                    file = pin.file.display(),
                )?;
                if let Some(version) = used_version {
                    write!(f, "R {version} ")?;
                }
                write!(f, "at `{}` instead.", used_executable.display())
            },
            PinWarning::Conflict { pin, others } => {
                write!(
                    f,
                    "R version pins disagree: {tool} pins {spec} in `{file}`, but",
                    tool = pin.tool,
                    spec = pin.spec,
                    file = pin.file.display(),
                )?;
                for (index, other) in others.iter().enumerate() {
                    if index > 0 {
                        f.write_str(" and")?;
                    }
                    write!(
                        f,
                        " {tool} pins {spec} in `{file}`",
                        tool = other.tool,
                        spec = other.spec,
                        file = other.file.display(),
                    )?;
                }
                write!(f, ". Using the {} pin.", pin.tool)
            },
        }
    }
}
