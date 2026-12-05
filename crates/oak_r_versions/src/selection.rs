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

/// A pin problem to report once per environment and chosen installation.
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
    /// Choose the installation for an environment whose pin is `pin`:
    ///
    /// - A list of versions (a single exact or minor version being the
    ///   common case) matches an installation of one of its exact versions.
    ///   Failing that, it matches the same minor version as any of them, so
    ///   an exact `4.5.1` accepts `4.5.2` when `4.5.1` isn't installed.
    /// - A range matches any installation it accepts.
    /// - Among matches, the server's R wins. Otherwise a release beats an
    ///   R-devel build, then the newest version wins, then discovery order.
    /// - Installations for another architecture don't match, unless they are
    ///   the server's R.
    /// - Without a match, or without a pin, the server's R is used.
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
    // `max_by_key()` returns the last of equal maxima, so reversing makes
    // the earliest discovered win ties.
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
