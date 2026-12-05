use std::cmp::Ordering;
use std::fmt;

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
/// Follows rig's grammar for `rproj.toml` requirements. A requirement that
/// is empty or `*` accepts every version. Otherwise it is comma-separated
/// pieces that must all hold. Each piece is an operator (`>=`, `>`, `>>`,
/// `<=`, `<`, `<<`, `=`, `==`) followed by a version, `^VERSION`,
/// `~VERSION`, or a bare version meaning `^VERSION`.
///
/// As in rig, versions compare component by component, and a version that
/// is a prefix of another sorts before it. So `4.5` sorts between every
/// `4.4.x` and `4.5.0`: `<= 4.5` excludes `4.5.0`, `> 4.5` includes it, and
/// `= 4.5` matches no installed R.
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
        let trimmed = text.trim();
        if !trimmed.is_empty() && trimmed != "*" {
            for piece in trimmed.split(',') {
                interval = interval.intersection(&parse_requirement(piece.trim())?);
            }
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

/// One comma-separated piece of a requirement.
fn parse_requirement(piece: &str) -> Option<Interval> {
    let (operand, tilde) = if let Some(rest) = piece.strip_prefix('^') {
        (rest, false)
    } else if let Some(rest) = piece.strip_prefix('~') {
        (rest, true)
    } else if piece.starts_with(|first: char| first.is_ascii_digit()) {
        (piece, false)
    } else {
        return parse_comparator(piece);
    };
    let operand = Operand::parse(operand)?;
    let upper = if tilde {
        operand.tilde_bound()
    } else {
        operand.caret_bound()
    };
    Some(Interval {
        low: operand.low_boundary(),
        high: Some(upper.low_boundary()),
    })
}

fn parse_comparator(piece: &str) -> Option<Interval> {
    // Longer operators first, so `>=` and `>>` aren't read as `>`.
    let (operator, rest) = [">=", "<=", "==", "=", ">>", ">", "<<", "<"]
        .into_iter()
        .find_map(|operator| Some((operator, piece.strip_prefix(operator)?)))?;
    let operand = Operand::parse(rest)?;

    let at_least = |low| Interval { low, high: None };
    let below = |high| Interval {
        low: RVersion::new(0, 0, 0),
        high: Some(high),
    };
    Some(match operator {
        ">=" => at_least(operand.low_boundary()),
        ">" | ">>" => at_least(operand.high_boundary()),
        "<=" => below(operand.high_boundary()),
        "<" | "<<" => below(operand.low_boundary()),
        _ => Interval {
            low: operand.low_boundary(),
            high: Some(operand.high_boundary()),
        },
    })
}

/// A requirement's version, with any number of components separated by `.`
/// or `-`, as in R package versions. Compared with an installed `RVersion`,
/// which has three components, as rig compares component vectors.
struct Operand {
    components: Vec<u32>,
}

impl Operand {
    fn parse(text: &str) -> Option<Self> {
        let components: Option<Vec<u32>> = text
            .trim()
            .split(['.', '-'])
            .map(|part| part.parse::<u32>().ok())
            .collect();
        Some(Self {
            components: components?,
        })
    }

    /// The smallest `RVersion` at or above this operand. With three
    /// components it is the operand itself. A shorter operand sorts before
    /// its zero-padded version (`4.5` before `4.5.0`) and a longer one after
    /// its truncation (`4.5.1.1` after `4.5.1`), so neither equals an
    /// `RVersion`.
    fn low_boundary(&self) -> RVersion {
        match self.components.as_slice() {
            [major, minor, patch] => RVersion::new(*major, *minor, *patch),
            [major, minor, patch, ..] => RVersion::new(*major, *minor, *patch).next(),
            [major, minor] => RVersion::new(*major, *minor, 0),
            [major] => RVersion::new(*major, 0, 0),
            [] => RVersion::new(0, 0, 0),
        }
    }

    /// The smallest `RVersion` above this operand.
    fn high_boundary(&self) -> RVersion {
        let low = self.low_boundary();
        if self.components.len() == 3 {
            low.next()
        } else {
            low
        }
    }

    /// Bump the second component, or the first if that's the only one, and
    /// zero the rest: `~4.5.1` and `~4.5` end before `4.6.0` and `4.6`, `~4`
    /// before `5`.
    fn tilde_bound(&self) -> Operand {
        self.bumped(self.components.len().saturating_sub(1).min(1))
    }

    /// Bump the leftmost non-zero component, or the last one if all are zero,
    /// and zero the rest: `^4.5` ends before `5.0`, `^0.5` before `0.6`, and
    /// `^0.0.1` before `0.0.2`.
    fn caret_bound(&self) -> Operand {
        let position = self
            .components
            .iter()
            .position(|component| *component > 0)
            .unwrap_or(self.components.len().saturating_sub(1));
        self.bumped(position)
    }

    fn bumped(&self, position: usize) -> Operand {
        let components = self
            .components
            .iter()
            .enumerate()
            .map(|(index, component)| match index.cmp(&position) {
                Ordering::Less => *component,
                Ordering::Equal => component.saturating_add(1),
                Ordering::Greater => 0,
            })
            .collect();
        Operand { components }
    }
}
