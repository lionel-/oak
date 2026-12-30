//! The names whose match depends on what a forwarded `...` contains.

use rustc_hash::FxHashSet;

use super::expand_dots_where;
use super::match_every_expansion;
use super::ArgumentMap;
use super::ArgumentMatch;
use super::ArgumentSource;
use super::MatchKind;
use super::Signature;
use super::SuppliedArgument;

/// Finds argument names that may select a parameter depending on what a
/// forwarded `...` contains.
///
/// Given `h <- function(width, weight, ...)`, the `w` in `h(w = 10, ...)`
/// selects `weight` if the `...` contains `width`, and `width` if it contains
/// `weight`. [`match_every_expansion()`] leaves such a name
/// [`ArgumentMatch::Unknown`].
///
/// These conditions are necessary but not sufficient. For example, Oak
/// doesn't check whether enough parameters remain for positional arguments.
/// A name can therefore count even when R rejects every expansion.
pub struct DotsDependentNames<'a> {
    signature: &'a Signature,
    supplied: Vec<SuppliedArgument<'a>>,
    sources: Vec<ArgumentSource>,
    /// The matches that hold for every expansion, assuming the wrapper
    /// forwards all the arguments included in `supplied`.
    map: ArgumentMap,
    /// For each parameter of `signature`, the argument with its exact name.
    exact: Vec<Option<usize>>,
    /// For each named argument, how many wrapper parameters the outer `...`
    /// must supply by exact name before the wrapper can forward the argument.
    needed: Vec<usize>,
    /// Whether the outer call splices `...` exactly once. Repeating the
    /// splice would duplicate any exact match needed to free an abbreviation.
    has_one_splice: bool,
    wrapper: Option<Wrapper<'a>>,
    /// R rejects the call whatever the `...` contains.
    is_rejected: bool,
}

struct Wrapper<'a> {
    signature: &'a Signature,
    exact: Vec<Option<usize>>,
    /// Even parameters after `...` take arguments with their exact names.
    kept: FxHashSet<&'a str>,
}

impl<'a> DotsDependentNames<'a> {
    /// For a direct call, with a complete `signature` and the `map` from
    /// [`match_every_expansion()`].
    pub fn of_callee(
        signature: &'a Signature,
        supplied: &[SuppliedArgument<'a>],
        map: &ArgumentMap,
    ) -> Self {
        Self {
            signature,
            supplied: supplied.to_vec(),
            sources: (0..supplied.len()).map(ArgumentSource::Outer).collect(),
            map: map.clone(),
            exact: exact_arguments(signature, map),
            needed: vec![0; supplied.len()],
            has_one_splice: count_splices(supplied) == 1,
            wrapper: None,
            is_rejected: map.is_rejected(),
        }
    }

    /// For a call to `wrapper` that may forward arguments to `receiver`.
    /// `outer` holds the arguments to the wrapper and `written` holds those
    /// written in the call to the receiver, including the wrapper's `...`.
    ///
    /// Both signatures must be complete. Both maps come from
    /// [`match_every_expansion()`]. `outer_map` matches `outer` against the
    /// wrapper. `receiver_map` includes only the arguments certain to reach
    /// the receiver.
    pub fn of_receiver(
        wrapper: &'a Signature,
        outer: &[SuppliedArgument<'a>],
        outer_map: &ArgumentMap,
        receiver: &'a Signature,
        written: &[SuppliedArgument<'a>],
        receiver_map: &ArgumentMap,
    ) -> Self {
        let has_one_splice = count_splices(outer) == 1;
        let expanded = expand_dots_where(outer, outer_map, written, |matched| {
            matched == ArgumentMatch::Dots || (has_one_splice && matched.may_be_dots())
        });
        let (sources, supplied): (Vec<_>, Vec<_>) = expanded.into_iter().unzip();
        let wrapper = Wrapper {
            signature: wrapper,
            exact: exact_arguments(wrapper, outer_map),
            kept: wrapper
                .formals()
                .iter()
                .map(|formal| formal.name())
                .collect(),
        };
        let needed = sources
            .iter()
            .zip(&supplied)
            .map(|(source, argument)| match (source, named(argument)) {
                (ArgumentSource::Outer(_), Some(name)) => wrapper.needed_for(name).count(),
                _ => 0,
            })
            .collect();
        let map = match_every_expansion(receiver, &supplied);
        Self {
            signature: receiver,
            exact: exact_arguments(receiver, &map),
            supplied,
            sources,
            map,
            needed,
            has_one_splice,
            wrapper: Some(wrapper),
            is_rejected: outer_map.is_rejected() || receiver_map.is_rejected(),
        }
    }

    /// The argument that may select the parameter at `slot` depending on
    /// the outer `...`. Excludes exact names that always reach the function,
    /// since [`match_every_expansion()`] already identifies them.
    ///
    /// `may_contain` checks whether the outer `...` may supply a required
    /// exact name. It runs only if the other conditions hold.
    ///
    /// At most one argument qualifies. R rejects two abbreviations that
    /// compete for the same free parameter.
    pub fn selecting(
        &self,
        slot: usize,
        may_contain: impl Fn(&str) -> bool,
    ) -> Option<(ArgumentSource, MatchKind)> {
        if self.is_rejected {
            return None;
        }
        let (argument, kind) = match self.exact[slot] {
            Some(argument) if self.needed[argument] == 0 => return None,
            Some(argument) => (argument, MatchKind::Exact),
            None => (self.abbreviation(slot)?, MatchKind::Partial),
        };
        let name = named(&self.supplied[argument])?;
        if self.is_rejected_with(argument, name) {
            return None;
        }

        // For `w` to select `width`, an exact name must take `weight`
        // and every other free parameter that `w` abbreviates.
        let is_partial = kind == MatchKind::Partial;
        let others = || {
            free_formals(self.signature, &self.exact, name)
                .filter(|(index, _)| is_partial && *index != slot)
                .map(|(_, formal)| formal)
        };
        if others().any(|formal| !self.can_supply(formal)) {
            return None;
        }
        // These names must reach the wrapper, not the receiver.
        let for_wrapper = self
            .wrapper
            .iter()
            .filter(|_| self.needed[argument] > 0)
            .flat_map(|wrapper| wrapper.needed_for(name));
        others()
            .chain(for_wrapper)
            .all(may_contain)
            .then_some((self.sources[argument], kind))
    }

    /// The abbreviation that can take the free parameter at `slot`.
    fn abbreviation(&self, slot: usize) -> Option<usize> {
        let formals = self.signature.formals();
        let parameter = formals[slot].name();
        if self.signature.dots().is_some_and(|dots| slot >= dots) {
            return None;
        }
        let abbreviations = || {
            let matches = self.map.arguments().iter().enumerate();
            matches
                .filter(|(_, matched)| **matched == ArgumentMatch::Unknown)
                .filter(|(argument, _)| {
                    named(&self.supplied[*argument]).is_some_and(|name| parameter.starts_with(name))
                })
                .map(|(argument, _)| argument)
        };
        let argument = abbreviations().min_by_key(|argument| self.needed[*argument])?;
        let has_competitor =
            abbreviations().any(|other| other != argument && self.passes_with(other, argument));
        (!has_competitor).then_some(argument)
    }

    /// Whether forwarding `argument` also forwards an unused argument or
    /// a duplicate exact name. Checks only names where one prefixes the other,
    /// as required by [`Self::passes_with()`].
    fn is_rejected_with(&self, argument: usize, name: &str) -> bool {
        let matches = self.map.arguments().iter().enumerate();
        matches
            .filter(|(_, matched)| {
                matches!(
                    matched,
                    ArgumentMatch::Unused | ArgumentMatch::Duplicate { .. }
                )
            })
            .any(|(other, _)| {
                let is_nested = named(&self.supplied[other])
                    .is_some_and(|other| other.starts_with(name) || name.starts_with(other));
                is_nested && self.passes_with(other, argument)
            })
    }

    /// Whether `other` always reaches the receiver when `argument` does.
    /// One name must be a prefix of the other.
    ///
    /// The wrapper forwards an abbreviation only if exact names take every
    /// parameter it abbreviates. The longer name abbreviates a subset of the
    /// shorter one's parameters, so comparing the counts is enough.
    ///
    /// With `function(hab, ...)`, both `h` and `ha` need `hab` and pass
    /// together. With `function(hab, hit, ...)`, `h` also needs `hit`,
    /// so `ha` can pass alone.
    fn passes_with(&self, other: usize, argument: usize) -> bool {
        self.needed[other] <= self.needed[argument]
    }

    fn can_supply(&self, name: &str) -> bool {
        let is_kept = |wrapper: &Wrapper<'_>| wrapper.kept.contains(name);
        self.has_one_splice && !self.wrapper.as_ref().is_some_and(is_kept)
    }
}

impl<'a> Wrapper<'a> {
    /// The wrapper parameters that the outer `...` must supply by exact
    /// name for the wrapper to forward `name`.
    fn needed_for<'b>(&'b self, name: &'b str) -> impl Iterator<Item = &'a str> + use<'a, 'b> {
        free_formals(self.signature, &self.exact, name).map(|(_, formal)| formal)
    }
}

/// The parameters before `...` that `name` abbreviates and no exact name
/// has taken.
fn free_formals<'a, 'b>(
    signature: &'a Signature,
    exact: &'b [Option<usize>],
    name: &'b str,
) -> impl Iterator<Item = (usize, &'a str)> + use<'a, 'b> {
    signature
        .formals()
        .iter()
        .take_while(|formal| !formal.is_dots())
        .map(|formal| formal.name())
        .enumerate()
        .filter(move |(index, formal)| exact[*index].is_none() && formal.starts_with(name))
}

/// For each parameter, the argument with its exact name. In `h(width = , 1)`,
/// [`ArgumentMap::formal_argument()`] gives `1`, but the empty `width`
/// still prevents an abbreviation from matching `width`.
fn exact_arguments(signature: &Signature, map: &ArgumentMap) -> Vec<Option<usize>> {
    let mut exact = vec![None; signature.formals().len()];
    for (argument, matched) in map.arguments().iter().enumerate() {
        if let ArgumentMatch::Formal {
            index,
            kind: MatchKind::Exact,
        } = matched
        {
            exact[*index] = Some(argument);
        }
    }
    exact
}

fn count_splices(supplied: &[SuppliedArgument<'_>]) -> usize {
    let is_dots = |argument: &&SuppliedArgument<'_>| **argument == SuppliedArgument::ForwardedDots;
    supplied.iter().filter(is_dots).count()
}

fn named<'a>(argument: &SuppliedArgument<'a>) -> Option<&'a str> {
    match argument {
        SuppliedArgument::Named { name, .. } => Some(name),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::DotsDependentNames;
    use crate::signature::expand_dots_where;
    use crate::signature::match_every_expansion;
    use crate::signature::match_supplied;
    use crate::signature::ArgumentMatch;
    use crate::signature::ArgumentSource;
    use crate::signature::MatchKind;
    use crate::signature::Signature;
    use crate::signature::SuppliedArgument;

    /// A call to `receiver`, either directly or by `wrapper` with the arguments
    /// `written`.
    struct Route<'a> {
        wrapper: Option<(&'a Signature, &'a [SuppliedArgument<'a>])>,
        receiver: &'a Signature,
    }

    /// The indices of a written argument and of a parameter that it selects by
    /// name.
    type Selected = BTreeSet<(usize, usize)>;

    fn signature(formals: &str) -> Signature {
        Signature::from_names(formals.split_whitespace())
    }

    /// `w=` has a value, `w=?` is empty and `1` is positional.
    fn arguments(written: &str) -> Vec<SuppliedArgument<'_>> {
        let read = |argument| match argument {
            "..." => SuppliedArgument::ForwardedDots,
            "1" => SuppliedArgument::Positional,
            _ => {
                let (name, value) = argument.split_once('=').unwrap();
                SuppliedArgument::Named {
                    name,
                    empty: value == "?",
                }
            },
        };
        written.split_whitespace().map(read).collect()
    }

    impl Route<'_> {
        /// Both the possible matches from [`DotsDependentNames`] and the matches
        /// that hold for every expansion. `absent` lists names excluded from
        /// the outer `...`.
        fn listed(&self, outer: &[SuppliedArgument<'_>], absent: &[&str]) -> Selected {
            let may_contain = |name: &str| !absent.contains(&name);
            let slots = 0..self.receiver.formals().len();
            let mut listed = Selected::new();
            let mut add = |source, slot| {
                if let ArgumentSource::Outer(argument) = source {
                    listed.insert((argument, slot));
                }
            };
            let Some((wrapper, written)) = self.wrapper else {
                let map = match_every_expansion(self.receiver, outer);
                let names = DotsDependentNames::of_callee(self.receiver, outer, &map);
                for slot in slots {
                    if let Some((source, _)) = names.selecting(slot, may_contain) {
                        add(source, slot);
                    }
                }
                listed.extend(self.selected(outer, match_every_expansion));
                return listed;
            };
            let outer_map = match_every_expansion(wrapper, outer);
            let certain = expand_dots_where(outer, &outer_map, written, |matched| {
                matched == ArgumentMatch::Dots
            });
            let certain: Vec<_> = certain.into_iter().map(|(_, argument)| argument).collect();
            let map = match_every_expansion(self.receiver, &certain);
            let names = DotsDependentNames::of_receiver(
                wrapper,
                outer,
                &outer_map,
                self.receiver,
                written,
                &map,
            );
            for slot in slots {
                if let Some((source, _)) = names.selecting(slot, may_contain) {
                    add(source, slot);
                }
            }
            listed.extend(self.selected(outer, match_every_expansion));
            listed
        }

        /// The names of `outer` that select a parameter of the receiver.
        fn selected(
            &self,
            outer: &[SuppliedArgument<'_>],
            matching: fn(&Signature, &[SuppliedArgument<'_>]) -> super::ArgumentMap,
        ) -> Selected {
            let (sources, supplied): (Vec<_>, Vec<_>) = match self.wrapper {
                None => (0..outer.len())
                    .map(ArgumentSource::Outer)
                    .zip(outer.iter().copied())
                    .unzip(),
                Some((wrapper, written)) => {
                    let map = matching(wrapper, outer);
                    if map.is_rejected() {
                        return Selected::new();
                    }
                    let passes = |matched| matched == ArgumentMatch::Dots;
                    expand_dots_where(outer, &map, written, passes)
                        .into_iter()
                        .unzip()
                },
            };
            let map = matching(self.receiver, &supplied);
            if map.is_rejected() {
                return Selected::new();
            }
            let matches = sources.iter().zip(map.arguments());
            matches
                .filter_map(|pair| match pair {
                    (ArgumentSource::Outer(argument), ArgumentMatch::Formal { index, kind })
                        if *kind != MatchKind::Positional =>
                    {
                        Some((*argument, *index))
                    },
                    _ => None,
                })
                .collect()
        }

        /// The names of `outer` that select a parameter if each `...` contains
        /// `contents`.
        fn selected_with(
            &self,
            outer: &[SuppliedArgument<'_>],
            contents: &[SuppliedArgument<'_>],
        ) -> Selected {
            let mut origins = Vec::new();
            let mut full = Vec::new();
            for (index, argument) in outer.iter().enumerate() {
                if *argument == SuppliedArgument::ForwardedDots {
                    origins.extend(contents.iter().map(|_| None));
                    full.extend_from_slice(contents);
                } else {
                    origins.push(Some(index));
                    full.push(*argument);
                }
            }
            self.selected(&full, match_supplied)
                .into_iter()
                .filter_map(|(argument, slot)| Some((origins[argument]?, slot)))
                .collect()
        }
    }

    /// Each row has the wrapper, the arguments it writes, the receiver, the
    /// outer call and the names listed for the receiver's parameters.
    #[test]
    fn names_that_pass_a_wrapper_together() {
        type Case<'a> = (&'a str, &'a str, &'a str, &'a str, &'a [(usize, usize)]);

        let cases: &[Case] = &[
            // Both names need `hab`, so they arrive together and compete.
            ("hab ...", "...", "hac ...", "h= ha= ...", &[]),
            ("hab ...", "...", "hac ...", "ha= h= ...", &[]),
            // With `hab` but not `hit` in `...`, the wrapper keeps `h`
            // for `hit` and forwards `ha`.
            ("hab hit ...", "...", "hac ...", "h= ha= ...", &[(1, 0)]),
            // `wide` arrives with `w` and takes the parameter.
            ("wider ...", "...", "wide ...", "w= wide= ...", &[(1, 0)]),
            ("hab hit ...", "...", "hac ...", "ha= h= ...", &[(0, 0)]),
            // `h` always arrives here.
            ("...", "...", "hac ...", "h= ha= ...", &[]),
            // Whenever `w` reaches the receiver, so does `wide`, which
            // is unused in the first case and a duplicate in the second.
            ("widest ...", "...", "width", "w= wide= ...", &[]),
            ("wider ...", "wide= ...", "wide wb ...", "w= wide= ...", &[]),
            // The receiver or the wrapper rejects the call anyway.
            ("...", "...", "width", "w= size= ...", &[]),
            ("a ...", "...", "width", "a= a= w= ...", &[]),
            // An empty `width` in `...` lets the wrapper forward `w`
            // while `1` supplies the value of `width`.
            ("width ...", "...", "width", "w= 1 ...", &[(0, 0)]),
        ];
        for (wrapper, written, receiver, outer, expected) in cases {
            let (wrapper, receiver) = (signature(wrapper), signature(receiver));
            let written = arguments(written);
            let route = Route {
                wrapper: Some((&wrapper, &written)),
                receiver: &receiver,
            };
            let listed: Vec<_> = route.listed(&arguments(outer), &[]).into_iter().collect();
            assert_eq!((outer, listed.as_slice()), (outer, *expected));
        }
    }

    /// Every match found by expanding `...` on this grid must also appear
    /// in the results without expansion. Extra matches are allowed because
    /// [`DotsDependentNames`] checks only necessary conditions.
    #[test]
    fn no_match_is_missed_on_a_grid() {
        let receivers = [
            "wa",
            "wa ...",
            "wa wb",
            "wa wab ...",
            "wb wa ...",
            "wb ... wa",
            "wab wb x ...",
        ];
        let receivers = receivers.map(signature);
        let wrappers = [
            "...",
            "wa ...",
            "wab ...",
            "wb ...",
            "... wb",
            "wa wb ...",
            "wab wb ...",
        ];
        let wrappers = wrappers.map(signature);
        let sites = ["...", "wa= ...", "w= ...", "... ...", "1 ..."].map(arguments);
        let calls = [
            "w= ...",
            "w=? 1 ...",
            "wa= ...",
            "wab= ...",
            "... w=",
            "... w= ...",
            "wa= ... ...",
            "w= wa= ...",
            "w= wb= ...",
            "wa= ... wab=",
            "w= x= 1 ...",
            "w= wa= wab= ...",
        ];
        let calls = calls.map(arguments);
        let contents: Vec<_> = ["", "wa=", "wa=?"]
            .iter()
            .flat_map(|first| ["", "wab=", "wab=?"].map(|second| format!("{first} {second}")))
            .flat_map(|names| ["", "wb=", "wb=?"].map(|third| format!("{names} {third}")))
            .collect();
        let contents: Vec<_> = contents.iter().map(|names| arguments(names)).collect();

        let routes = wrappers.iter().flat_map(|wrapper| {
            sites
                .iter()
                .map(move |site| Some((wrapper, site.as_slice())))
        });
        let mut found = 0;
        for wrapper in routes.chain([None]) {
            for receiver in &receivers {
                let route = Route { wrapper, receiver };
                for outer in &calls {
                    for absent in [None, Some("wa"), Some("wb")] {
                        let listed = route.listed(outer, absent.as_slice());
                        let is_absent = |argument: &SuppliedArgument<'_>| matches!(argument, SuppliedArgument::Named { name, .. } if absent == Some(*name));
                        for contents in &contents {
                            if contents.iter().any(is_absent) {
                                continue;
                            }
                            let selected = route.selected_with(outer, contents);
                            found += selected.len();
                            let missed: Vec<_> = selected.difference(&listed).collect();
                            assert_eq!(
                                (wrapper, receiver, outer, contents, missed),
                                (wrapper, receiver, outer, contents, Vec::new())
                            );
                        }
                    }
                }
            }
        }
        assert!(found > 0);
    }
}
