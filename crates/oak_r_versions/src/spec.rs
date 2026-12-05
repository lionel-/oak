use std::fmt;

use crate::version::parse_version;
use crate::version::ParsedVersion;
use crate::version::RMinor;
use crate::version::RVersion;

/// The R versions a pin accepts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PinSpec {
    /// A list of exact or minor versions. Rig can supply several through
    /// lock targets or `[tool.rig] r-versions`.
    OneOf(Vec<VersionPin>),
    /// A requirement such as rig's `R = ">= 4.5, < 4.7"`.
    Range(RRange),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VersionPin {
    Exact(RVersion),
    Minor(RMinor),
}

impl PinSpec {
    pub fn exact(version: RVersion) -> Self {
        PinSpec::OneOf(vec![VersionPin::Exact(version)])
    }

    pub fn minor(minor: RMinor) -> Self {
        PinSpec::OneOf(vec![VersionPin::Minor(minor)])
    }

    pub fn accepts(&self, version: RVersion) -> bool {
        self.intervals()
            .iter()
            .any(|interval| interval.contains(version))
    }

    /// Whether some version satisfies both pins. Pins from different tools
    /// in one directory that aren't compatible are reported as a
    /// disagreement. `4.5` and `4.5.1` are compatible, `4.5.1` and `4.5.2`
    /// are not.
    pub fn is_compatible_with(&self, other: &PinSpec) -> bool {
        let others = other.intervals();
        self.intervals()
            .iter()
            .any(|interval| others.iter().any(|other| interval.intersects(other)))
    }

    fn intervals(&self) -> Vec<Interval> {
        match self {
            PinSpec::OneOf(versions) => versions.iter().map(VersionPin::interval).collect(),
            PinSpec::Range(range) => vec![range.interval],
        }
    }
}

impl VersionPin {
    pub(crate) fn from_parsed(parsed: ParsedVersion) -> Self {
        match parsed {
            ParsedVersion::Exact(version) => VersionPin::Exact(version),
            ParsedVersion::Minor(minor) => VersionPin::Minor(minor),
        }
    }

    pub fn minor_version(&self) -> RMinor {
        match self {
            VersionPin::Exact(version) => version.minor_version(),
            VersionPin::Minor(minor) => *minor,
        }
    }

    fn interval(&self) -> Interval {
        match self {
            VersionPin::Exact(version) => Interval {
                low: *version,
                high: Some(version.next()),
            },
            VersionPin::Minor(minor) => Interval {
                low: minor.first(),
                high: Some(minor.next_first()),
            },
        }
    }
}

impl fmt::Display for PinSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PinSpec::OneOf(versions) => {
                for (index, version) in versions.iter().enumerate() {
                    if index > 0 {
                        f.write_str(" or ")?;
                    }
                    write!(f, "{version}")?;
                }
                Ok(())
            },
            PinSpec::Range(range) => write!(f, "{range}"),
        }
    }
}

impl fmt::Display for VersionPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VersionPin::Exact(version) => write!(f, "{version}"),
            VersionPin::Minor(minor) => write!(f, "{minor}"),
        }
    }
}

/// A conjunction of comparators, kept with its source text for messages.
///
/// Requirements are comma-separated pieces that must all hold. Each piece
/// is `*`, an operator (`>=`, `>`, `<=`, `<`, `=`, `==`) followed by a version,
/// `^VERSION`, `~VERSION`, or a bare version meaning `^VERSION`.
/// Unlike rig's unpadded component comparisons, these comparisons treat
/// missing components as zero. For example, `= 4.5` means `4.5.0`, and
/// `> 4.5` excludes `4.5.0`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RRange {
    text: String,
    interval: Interval,
}

impl RRange {
    pub fn parse(text: &str) -> Option<Self> {
        let mut interval = Interval {
            low: RVersion::new(0, 0, 0),
            high: None,
        };
        for piece in text.split(',') {
            let piece = piece.trim();
            if piece.is_empty() || piece == "*" {
                continue;
            }
            interval = interval.intersection(&parse_comparator(piece)?);
        }
        Some(Self {
            text: text.trim().to_string(),
            interval,
        })
    }
}

impl fmt::Display for RRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// Versions from `low` up to, but excluding, `high`. An unbounded `high` is
/// `None`. Empty when `high <= low`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Interval {
    low: RVersion,
    high: Option<RVersion>,
}

impl Interval {
    fn contains(&self, version: RVersion) -> bool {
        version >= self.low && self.high.is_none_or(|high| version < high)
    }

    fn intersection(&self, other: &Interval) -> Interval {
        let high = match (self.high, other.high) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (high, None) | (None, high) => high,
        };
        Interval {
            low: self.low.max(other.low),
            high,
        }
    }

    fn intersects(&self, other: &Interval) -> bool {
        let both = self.intersection(other);
        both.high.is_none_or(|high| both.low < high)
    }
}

fn parse_comparator(piece: &str) -> Option<Interval> {
    let at_least = |low| Interval { low, high: None };
    let below = |high| Interval {
        low: RVersion::new(0, 0, 0),
        high: Some(high),
    };

    // Two-character operators first, so `>=` isn't read as `>`.
    if let Some(rest) = piece.strip_prefix(">=") {
        return Some(at_least(parse_operand(rest)?.padded()));
    }
    if let Some(rest) = piece.strip_prefix("<=") {
        return Some(below(parse_operand(rest)?.padded().next()));
    }
    if let Some(rest) = piece.strip_prefix("==") {
        let version = parse_operand(rest)?.padded();
        return Some(Interval {
            low: version,
            high: Some(version.next()),
        });
    }
    if let Some(rest) = piece.strip_prefix('>') {
        return Some(at_least(parse_operand(rest)?.padded().next()));
    }
    if let Some(rest) = piece.strip_prefix('<') {
        return Some(below(parse_operand(rest)?.padded()));
    }
    if let Some(rest) = piece.strip_prefix('=') {
        let version = parse_operand(rest)?.padded();
        return Some(Interval {
            low: version,
            high: Some(version.next()),
        });
    }
    if let Some(rest) = piece.strip_prefix('~') {
        let operand = parse_operand(rest)?;
        return Some(Interval {
            low: operand.padded(),
            high: Some(operand.tilde_bound()),
        });
    }
    let caret = piece.strip_prefix('^').unwrap_or(piece);
    let operand = parse_operand(caret)?;
    Some(Interval {
        low: operand.padded(),
        high: Some(operand.caret_bound()),
    })
}

/// A comparator's version, which may omit the minor and patch components.
struct Operand {
    major: u32,
    minor: Option<u32>,
    patch: Option<u32>,
}

fn parse_operand(text: &str) -> Option<Operand> {
    let text = text.trim();
    if let Some(parsed) = parse_version(text) {
        return Some(match parsed {
            ParsedVersion::Exact(version) => Operand {
                major: version.major,
                minor: Some(version.minor),
                patch: Some(version.patch),
            },
            ParsedVersion::Minor(minor) => Operand {
                major: minor.major,
                minor: Some(minor.minor),
                patch: None,
            },
        });
    }
    let major = text.parse::<u32>().ok()?;
    Some(Operand {
        major,
        minor: None,
        patch: None,
    })
}

impl Operand {
    fn padded(&self) -> RVersion {
        RVersion::new(self.major, self.minor.unwrap_or(0), self.patch.unwrap_or(0))
    }

    /// The exclusive upper bound is `5.0.0` for `~4` and `4.6.0` for
    /// `~4.5` or `~4.5.1`.
    fn tilde_bound(&self) -> RVersion {
        match self.minor {
            None => RVersion::new(self.major.saturating_add(1), 0, 0),
            Some(minor) => RVersion::new(self.major, minor.saturating_add(1), 0),
        }
    }

    /// The exclusive upper bound is `5.0.0` for `^4.5` and `0.6.0` for
    /// `^0.5`. When leading components are zero, precision matters.
    /// `^0.0` ends at `0.1.0`, but `^0.0.1` ends at `0.0.2`.
    fn caret_bound(&self) -> RVersion {
        let minor = self.minor.unwrap_or(0);
        let patch = self.patch.unwrap_or(0);
        if self.major > 0 || self.minor.is_none() {
            RVersion::new(self.major.saturating_add(1), 0, 0)
        } else if minor > 0 || self.patch.is_none() {
            RVersion::new(0, minor.saturating_add(1), 0)
        } else {
            RVersion::new(0, 0, patch.saturating_add(1))
        }
    }
}
