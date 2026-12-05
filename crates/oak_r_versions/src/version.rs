use std::fmt;

/// An R release version such as `4.5.1`, as recorded in base's `DESCRIPTION`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl RVersion {
    pub fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parse a version with exactly three components.
    pub fn parse(text: &str) -> Option<Self> {
        match parse_version(text)? {
            ParsedVersion::Exact(version) => Some(version),
            ParsedVersion::Minor(_) => None,
        }
    }

    pub fn minor_version(&self) -> RMinor {
        RMinor {
            major: self.major,
            minor: self.minor,
        }
    }

    /// Advance the patch component, saturating at `u32::MAX`. Below that
    /// limit, this converts exclusive lower bounds to inclusive ones, and
    /// inclusive upper bounds to exclusive ones.
    pub(crate) fn next(&self) -> Self {
        Self::new(self.major, self.minor, self.patch.saturating_add(1))
    }
}

impl fmt::Display for RVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// A minor version such as `4.5`, matching every patch release in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RMinor {
    pub major: u32,
    pub minor: u32,
}

impl RMinor {
    pub fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }

    pub(crate) fn first(&self) -> RVersion {
        RVersion::new(self.major, self.minor, 0)
    }

    pub(crate) fn next_first(&self) -> RVersion {
        RVersion::new(self.major, self.minor.saturating_add(1), 0)
    }
}

impl fmt::Display for RMinor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// A version as written in a pin file, keeping whether it named a patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParsedVersion {
    Exact(RVersion),
    Minor(RMinor),
}

/// Accepts `MAJOR.MINOR` and `MAJOR.MINOR.PATCH`. Rejects names such as
/// `release` or `devel`, which need a lookup of current R releases to resolve.
pub(crate) fn parse_version(text: &str) -> Option<ParsedVersion> {
    let mut components = text.trim().split('.').map(|part| part.parse::<u32>());

    let major = components.next()?.ok()?;
    let minor = components.next()?.ok()?;
    let patch = match components.next() {
        None => return Some(ParsedVersion::Minor(RMinor::new(major, minor))),
        Some(patch) => patch.ok()?,
    };
    if components.next().is_some() {
        return None;
    }
    Some(ParsedVersion::Exact(RVersion::new(major, minor, patch)))
}
