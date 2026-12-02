use rustc_hash::FxHashSet;

/// A set of named targets, or all names when a write's targets are unknown.
/// Used for a region's possible writes, vetoed names, `<<-` targets and
/// [`SourcedWrites`](crate::resolver::SourcedWrites).
///
/// The names stay recorded after `insert_all()`, because callers act on
/// each named write even when every name is covered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NameSet {
    names: FxHashSet<String>,
    all: bool,
}

impl NameSet {
    /// Every name.
    pub fn all() -> NameSet {
        NameSet {
            names: FxHashSet::default(),
            all: true,
        }
    }

    pub fn insert(&mut self, name: &str) {
        if !self.names.contains(name) {
            self.names.insert(name.to_string());
        }
    }

    pub fn insert_all(&mut self) {
        self.all = true;
    }

    pub fn contains(&self, name: &str) -> bool {
        self.all || self.names.contains(name)
    }

    /// Whether a write explicitly identifies this name. An unknown target
    /// matters for export completeness, but not for lexical value tracking.
    pub(crate) fn explicitly_contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub fn extend(&mut self, other: NameSet) {
        self.names.extend(other.names);
        self.all |= other.all;
    }

    /// Filter the individually recorded names without changing whether the
    /// set covers all names.
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.names.retain(|name| keep(name));
    }

    pub fn is_all(&self) -> bool {
        self.all
    }

    /// The recorded names, in no particular order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.names.iter().map(String::as_str)
    }
}

impl<'a> FromIterator<&'a str> for NameSet {
    fn from_iter<T: IntoIterator<Item = &'a str>>(iter: T) -> Self {
        NameSet {
            names: iter.into_iter().map(str::to_string).collect(),
            all: false,
        }
    }
}
