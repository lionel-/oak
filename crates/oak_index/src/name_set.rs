use rustc_hash::FxHashSet;

/// Names a write may target, plus whether other targets could not be named.
/// Missing targets make the export report incomplete; they do not count as
/// lexical writes to each name in the frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NameSet {
    names: FxHashSet<String>,
    incomplete: bool,
}

impl NameSet {
    /// Unknown targets, with no named targets.
    pub fn incomplete() -> NameSet {
        NameSet {
            names: FxHashSet::default(),
            incomplete: true,
        }
    }

    pub fn insert(&mut self, name: &str) {
        if !self.names.contains(name) {
            self.names.insert(name.to_string());
        }
    }

    pub fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    /// Whether the analysis identified a possible write to this name.
    pub fn has_named_target(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub fn extend(&mut self, other: NameSet) {
        self.names.extend(other.names);
        self.incomplete |= other.incomplete;
    }

    /// Filter the individually recorded names without changing whether other
    /// targets could not be named.
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.names.retain(|name| keep(name));
    }

    pub fn is_incomplete(&self) -> bool {
        self.incomplete
    }

    /// The recorded names, in no particular order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.names.iter().map(String::as_str)
    }

    /// Yields the recorded names in no particular order. Check
    /// [`Self::is_incomplete()`] before consuming the set if unnamed
    /// targets matter.
    pub fn into_names(self) -> impl Iterator<Item = String> {
        self.names.into_iter()
    }
}

impl<'a> FromIterator<&'a str> for NameSet {
    fn from_iter<T: IntoIterator<Item = &'a str>>(iter: T) -> Self {
        NameSet {
            names: iter.into_iter().map(str::to_string).collect(),
            incomplete: false,
        }
    }
}
