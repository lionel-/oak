//! The names whose match depends on what a forwarded `...` contains.

use std::cell::OnceCell;

use rustc_hash::FxHashSet;

use super::expand_dots_where;
use super::match_every_expansion;
use super::ArgumentMap;
use super::ArgumentMatch;
use super::ArgumentSource;
use super::Formal;
use super::MatchKind;
use super::Signature;
use super::SuppliedArgument;

/// Finds names in the outer call that may select a parameter directly or
/// through one wrapper, depending on what the outer `...` contains.
///
/// Given `h <- function(width, weight, ...)`, the `w` in `h(w = 10, ...)`
/// selects `weight` if the `...` contains `width`, and `width` if it contains
/// `weight`. [`match_every_expansion()`] leaves such a name
/// [`ArgumentMatch::Unknown`].
///
/// For `w` to select `width`, no exact name can take `width`, and an
/// exact name must take `weight`. If a wrapper forwards `w`, Oak also
/// checks which arguments must reach the receiver along with `w`.
///
/// These conditions are necessary but not sufficient. For example, Oak
/// doesn't check whether enough parameters remain for positional arguments.
/// A name can therefore count even when R rejects every expansion.
pub struct DotsDependentNames<'w, 'a> {
    arguments: Vec<Argument<'w, 'a>>,
    /// Includes names that the wrapper forwards only under some conditions.
    written: FxHashSet<&'a str>,
    dots: OuterDots<'w>,
    wrapper: Option<&'w DotsWrapper<'w, 'a>>,
}

/// An argument that may reach the function.
struct Argument<'w, 'a> {
    supplied: SuppliedArgument<'a>,
    /// The index in the outer call. `None` when the wrapper writes the argument
    /// in its call to the receiver.
    outer: Option<usize>,
    /// `None` for a direct call or an argument written at the forwarding site.
    forwarded: Option<&'w Forwarded<'a>>,
}

/// Matches the outer call against a wrapper once for all its forwarding sites.
///
/// Given `relay <- function(wider, work, ...) h(...)`, consider
/// `relay(w = 1, wi = 2, ...)`. To forward `wi`, `relay()` needs an exact
/// `wider` in `...`. To forward `w`, it needs both `wider` and `work`.
/// So `wi` reaches `h()` whenever `w` does, but not the other way around.
pub struct DotsWrapper<'w, 'a> {
    outer: &'w [SuppliedArgument<'a>],
    map: ArgumentMap,
    /// The parameter names. Even parameters after `...` take arguments with
    /// their exact names.
    kept: FxHashSet<&'a str>,
    /// Parameters before `...` that no exact name in `outer` has taken.
    free: Vec<&'a str>,
    /// One entry per outer argument. `None` excludes the argument from the
    /// receiver's match, including positional arguments that may be forwarded.
    forwarded: Vec<Option<Forwarded<'a>>>,
    dots: OuterDots<'w>,
}

/// A wrapper can forward an abbreviation only if exact names take every
/// parameter it abbreviates.
struct Forwarded<'a> {
    /// The longest common prefix of the parameter names that the outer `...`
    /// must supply exactly. [`Argument::arrives_with()`] uses it to test
    /// whether another name requires all of them too.
    /// `None` means the wrapper always forwards the argument.
    needed_prefix: Option<&'a str>,
    /// Whether the outer `...` may contain all these names.
    is_possible: OnceCell<bool>,
}

#[derive(Clone, Copy)]
struct OuterDots<'w> {
    /// Whether the outer call splices `...` exactly once. Repeating the
    /// splice would duplicate any exact match needed to free an abbreviation.
    is_spliced_once: bool,
    may_contain: &'w dyn Fn(&str) -> bool,
}

impl<'w, 'a> DotsDependentNames<'w, 'a> {
    /// For matches against the outer call's own callee. `outer` includes
    /// the forwarded `...`.
    ///
    /// `may_contain` checks whether the outer `...` may supply an exact name.
    /// It runs only if the other conditions hold.
    pub fn of_outer_call(
        outer: &[SuppliedArgument<'a>],
        may_contain: &'w dyn Fn(&str) -> bool,
    ) -> Self {
        let arguments = outer.iter().enumerate().map(|(index, supplied)| Argument {
            supplied: *supplied,
            outer: Some(index),
            forwarded: None,
        });
        Self::new(
            arguments.collect(),
            OuterDots::new(outer, may_contain),
            None,
        )
    }

    fn new(
        arguments: Vec<Argument<'w, 'a>>,
        dots: OuterDots<'w>,
        wrapper: Option<&'w DotsWrapper<'w, 'a>>,
    ) -> Self {
        let written = arguments.iter().filter_map(Argument::name).collect();
        Self {
            arguments,
            written,
            dots,
            wrapper,
        }
    }

    /// Returns the index and match kind of the outer argument whose name
    /// may select the parameter at `slot` depending on the outer `...`.
    ///
    /// Excludes exact names that always reach the function, since
    /// [`match_every_expansion()`] already identifies them. Returns `None` for
    /// `...`, a slot outside the signature or an unreadable signature
    /// (see [`Signature::is_readable()`]). An unlisted or misread parameter
    /// could match the argument exactly and rule out an abbreviation.
    ///
    /// At most one name qualifies. R rejects two abbreviations that compete for
    /// the same free parameter.
    pub fn possible_match_for(
        &self,
        signature: &Signature,
        slot: usize,
    ) -> Option<(usize, MatchKind)> {
        let parameter = signature.formals().get(slot)?;
        if parameter.is_dots() || !signature.is_readable() {
            return None;
        }
        let parameter = parameter.name();
        let candidate = self.longest_name_for(signature, slot, parameter)?;
        let (outer, name) = (candidate.outer?, candidate.name()?);
        let kind = match name == parameter {
            true => MatchKind::Exact,
            false => MatchKind::Partial,
        };
        let is_ruled_out = match kind {
            MatchKind::Exact => candidate.needed_prefix().is_none(),
            // An exact name takes precedence over an abbreviation. Parameters
            // after `...` accept only exact names.
            _ => {
                self.written.contains(parameter) || signature.dots().is_some_and(|dots| slot > dots)
            },
        };
        if is_ruled_out {
            return None;
        }

        // Match the candidate with the arguments that must arrive with it.
        // Including every argument the wrapper might forward could introduce
        // a duplicate or an unused argument that need not reach this call.
        let supplied: Vec<_> = self
            .arguments
            .iter()
            .filter(|other| other.arrives_with(name))
            .map(|other| other.supplied)
            .collect();
        let map = match_every_expansion(signature, &supplied);
        if map.is_rejected() {
            return None;
        }

        let mut needed = Vec::new();
        if kind == MatchKind::Partial {
            // A name that exactly matches another parameter isn't `Unknown`.
            let abbreviations = supplied.iter().zip(map.arguments()).filter(|pair| {
                matches!(
                    pair,
                    (SuppliedArgument::Named { name, .. }, ArgumentMatch::Unknown)
                        if parameter.starts_with(name)
                )
            });
            if abbreviations.count() != 1 {
                return None;
            }
            // For `w` to select `width`, exact names must take `weight` and
            // every other parameter that `w` abbreviates. A written `weight`
            // arrives whenever `w` does. Otherwise it must come from `...`.
            let others = names_before_dots(signature);
            needed.extend(others.filter(|other| {
                *other != parameter && other.starts_with(name) && !self.written.contains(other)
            }));
        }
        // The exact names that disambiguate the candidate must reach the
        // receiver. Those that let the wrapper forward it must reach the
        // wrapper instead.
        let is_possible = needed.iter().all(|other| self.can_supply(other)) &&
            needed.iter().all(|other| (self.dots.may_contain)(other)) &&
            self.wrapper
                .is_none_or(|wrapper| wrapper.may_forward(outer));
        is_possible.then_some((outer, kind))
    }

    /// The outer argument with the longest name that can match `parameter`,
    /// including an exact match.
    ///
    /// In the example for [`DotsWrapper`], `wi` arrives whenever `w` does.
    /// If both abbreviate `width`, R rejects a match that leaves `width`
    /// free for both. If the longer name is exact, it takes `width` instead.
    /// Either way, the shorter name can't select `width`.
    fn longest_name_for(
        &self,
        signature: &Signature,
        slot: usize,
        parameter: &str,
    ) -> Option<&Argument<'w, 'a>> {
        let may_select = |name: &str| {
            // The exact name of another parameter doesn't abbreviate this one.
            let is_other = || {
                signature
                    .exact_match(name)
                    .is_some_and(|index| index != slot)
            };
            !name.is_empty() && parameter.starts_with(name) && !is_other()
        };
        self.arguments
            .iter()
            .filter(|argument| argument.outer.is_some())
            .filter(|argument| argument.name().is_some_and(may_select))
            .max_by_key(|argument| argument.name().map(str::len))
    }

    /// Whether an exact `name` would escape the wrapper and arrive only once
    /// from the outer `...`. The caller checks whether `...` may contain it.
    fn can_supply(&self, name: &str) -> bool {
        self.dots.is_spliced_once &&
            self.wrapper
                .is_none_or(|wrapper| !wrapper.kept.contains(name))
    }
}

impl<'a> Argument<'_, 'a> {
    fn name(&self) -> Option<&'a str> {
        name_of(&self.supplied)
    }

    /// The prefix from [`Forwarded::needed_prefix`]. `None` also covers
    /// arguments written directly in the call to the receiver.
    fn needed_prefix(&self) -> Option<&'a str> {
        self.forwarded.and_then(|forwarded| forwarded.needed_prefix)
    }

    /// Whether this argument arrives whenever the outer argument `name` does.
    ///
    /// The wrapper can forward `name` only if exact names take every free
    /// parameter that starts with `name`. This also frees this argument if
    /// all the parameters it needs start with `name`.
    ///
    /// In the example for [`DotsWrapper`], `wi` needs `wider`, which starts
    /// with `w`. But `w` needs both `wider` and `work`, whose common prefix
    /// `w` doesn't start with `wi`.
    fn arrives_with(&self, name: &str) -> bool {
        self.needed_prefix()
            .is_none_or(|needed| needed.starts_with(name))
    }
}

impl<'w, 'a> DotsWrapper<'w, 'a> {
    /// `outer` holds the arguments of the call to the wrapper, including the
    /// `...`. See [`DotsDependentNames::of_outer_call()`] for `may_contain`.
    ///
    /// Returns `None` if Oak can establish that R rejects every expansion
    /// of the outer call. No forwarding site can then run.
    ///
    /// Also returns `None` if the wrapper has no `...` or its signature is
    /// unreadable (see [`Signature::is_readable()`]). An unlisted or misread
    /// parameter could keep an argument out of `...`.
    pub fn new(
        signature: &'a Signature,
        outer: &'w [SuppliedArgument<'a>],
        may_contain: &'w dyn Fn(&str) -> bool,
    ) -> Option<Self> {
        if !signature.is_readable() || signature.dots().is_none() {
            return None;
        }
        let map = match_every_expansion(signature, outer);
        if map.is_rejected() {
            return None;
        }
        // In `f(width = , 1, ...)`, the empty `width` rules out a partial
        // match even though `1` can supply its value.
        let taken: FxHashSet<_> = outer.iter().filter_map(name_of).collect();
        let free = names_before_dots(signature).filter(|name| !taken.contains(name));
        let mut wrapper = Self {
            outer,
            map,
            kept: signature.formals().iter().map(Formal::name).collect(),
            free: free.collect(),
            forwarded: Vec::new(),
            dots: OuterDots::new(outer, may_contain),
        };
        // Each splice at each site can reuse the same forwarding conditions.
        let arguments = outer.iter().zip(wrapper.map.arguments());
        wrapper.forwarded = arguments
            .map(|(argument, matched)| wrapper.forwarded(argument, *matched))
            .collect();
        Some(wrapper)
    }

    /// For matches against any receiver at this forwarding site. `site`
    /// holds the arguments written there, including the wrapper's `...`.
    pub fn names_at(&'w self, site: &[SuppliedArgument<'a>]) -> DotsDependentNames<'w, 'a> {
        let expanded = expand_dots_where(self.outer, &self.map, site, ArgumentMatch::may_be_dots);
        let arguments = expanded.into_iter().filter_map(|(source, supplied)| {
            let (outer, forwarded) = match source {
                ArgumentSource::Outer(index) => {
                    (Some(index), Some(self.forwarded[index].as_ref()?))
                },
                ArgumentSource::Receiver(_) => (None, None),
            };
            Some(Argument {
                supplied,
                outer,
                forwarded,
            })
        });
        DotsDependentNames::new(arguments.collect(), self.dots, Some(self))
    }

    fn forwarded(
        &self,
        argument: &SuppliedArgument<'a>,
        matched: ArgumentMatch,
    ) -> Option<Forwarded<'a>> {
        let needed_prefix = match (matched, argument) {
            (ArgumentMatch::Dots, _) => None,
            (ArgumentMatch::Unknown, SuppliedArgument::Named { name, .. })
                if self.dots.is_spliced_once =>
            {
                Some(self.needed_for(name).reduce(common_prefix)?)
            },
            // Whether a positional argument arrives depends on how many
            // parameters are left.
            _ => return None,
        };
        Some(Forwarded {
            needed_prefix,
            is_possible: OnceCell::new(),
        })
    }

    /// The parameters that the outer `...` must supply by exact name for the
    /// wrapper to forward `name`.
    fn needed_for<'b>(&'b self, name: &'b str) -> impl Iterator<Item = &'a str> + use<'a, 'b, 'w> {
        let free = self.free.iter().copied();
        free.filter(move |parameter| parameter.starts_with(name))
    }

    /// Whether the outer `...` may supply each exact name required to forward
    /// the named argument at `index` in the outer call.
    fn may_forward(&self, index: usize) -> bool {
        let (Some(forwarded), Some(name)) = (&self.forwarded[index], name_of(&self.outer[index]))
        else {
            return false;
        };
        *forwarded
            .is_possible
            .get_or_init(|| self.needed_for(name).all(self.dots.may_contain))
    }
}

impl<'w> OuterDots<'w> {
    fn new(outer: &[SuppliedArgument<'_>], may_contain: &'w dyn Fn(&str) -> bool) -> Self {
        let is_dots =
            |argument: &&SuppliedArgument<'_>| **argument == SuppliedArgument::ForwardedDots;
        Self {
            is_spliced_once: outer.iter().filter(is_dots).count() == 1,
            may_contain,
        }
    }
}

fn name_of<'a>(argument: &SuppliedArgument<'a>) -> Option<&'a str> {
    match argument {
        SuppliedArgument::Named { name, .. } => Some(name),
        _ => None,
    }
}

fn names_before_dots(signature: &Signature) -> impl Iterator<Item = &str> {
    let formals = signature.formals().iter();
    formals
        .take_while(|formal| !formal.is_dots())
        .map(Formal::name)
}

fn common_prefix<'a>(first: &'a str, second: &str) -> &'a str {
    let characters = first.chars().zip(second.chars());
    let common = characters.take_while(|(first, second)| first == second);
    &first[..common.map(|(first, _)| first.len_utf8()).sum()]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::DotsDependentNames;
    use super::DotsWrapper;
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
            let mut listed = self.selected(outer, match_every_expansion);
            let mut add = |names: DotsDependentNames<'_, '_>| {
                // The slot just past the last parameter must give no match.
                for slot in 0..=self.receiver.formals().len() {
                    if let Some((argument, _)) = names.possible_match_for(self.receiver, slot) {
                        listed.insert((argument, slot));
                    }
                }
            };
            match self.wrapper {
                None => add(DotsDependentNames::of_outer_call(outer, &may_contain)),
                Some((wrapper, written)) => {
                    if let Some(wrapper) = DotsWrapper::new(wrapper, outer, &may_contain) {
                        add(wrapper.names_at(written));
                    }
                },
            }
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
            // `wa` and `wb` can arrive one at a time. Either leaves the other
            // parameter for the `w` written in the call to the receiver.
            ("was wbs ...", "w= ...", "wa wb", "wa= wb= ...", &[
                (0, 0),
                (1, 1),
            ]),
            // The common prefix ends at `a` even though the next UTF-8
            // byte is the same in both names.
            ("a\u{e9} a\u{e8} ...", "...", "ab ...", "a= ...", &[(0, 0)]),
            (
                "\u{e9}ta \u{e9}no ...",
                "...",
                "\u{e9}t ...",
                "\u{e9}= \u{e9}t= ...",
                &[(1, 0)],
            ),
            // An empty name abbreviates nothing.
            ("...", "w= ...", "wa ...", "= ...", &[]),
            // Not even an argument named `...` selects the receiver's `...`.
            ("...a ...", "...", "wa ...", "...= ...", &[]),
            // The name `...` can abbreviate `...a` only before the dots.
            ("...", "...", "...a ...", "...= ...", &[(0, 0)]),
            ("...", "...", "... ...a", "...= ...", &[]),
            // An exact `wa` leaves `w` unused. `wb` matches no parameter.
            ("was wbs ...", "w= ...", "wa", "wa= wb= ...", &[]),
            // The wrapper needs only `was` to forward `wa`, but needs both
            // `was` and `wb` to forward `w`.
            ("wb was ...", "... w=", "w wa", "w= wa= ...", &[(1, 1)]),
            // The receiver matches `w` exactly, even after `...`, so `w`
            // doesn't compete with `wa`.
            ("wb ...", "... w=", "wa ... w", "wa= w= ...", &[(0, 0)]),
            ("wb ...", "... w=", "wab ... w", "wa= w= ...", &[(0, 0)]),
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

    /// An unlisted parameter or one spelled `\x77` could match `w` exactly.
    /// Then `w` neither abbreviates `wa` nor passes through the wrapper.
    #[test]
    fn an_unreadable_signature_matches_nothing() {
        let (outer, site) = (arguments("w= ..."), arguments("..."));
        let may_contain = |_: &str| true;
        let readable = signature("wa ...");
        let forwards_all = signature("...");
        let direct = DotsDependentNames::of_outer_call(&outer, &may_contain);
        let wrapper = DotsWrapper::new(&forwards_all, &outer, &may_contain).unwrap();
        let through = wrapper.names_at(&site);
        for names in [&direct, &through] {
            let partial = Some((0, MatchKind::Partial));
            assert_eq!(names.possible_match_for(&readable, 0), partial);
        }
        let unreadable = [signature("wa ...").into_prefix(), signature(r"wa \x77 ...")];
        for signature in &unreadable {
            for names in [&direct, &through] {
                assert_eq!(names.possible_match_for(signature, 0), None);
            }
            assert!(DotsWrapper::new(signature, &outer, &may_contain).is_none());
        }
    }

    #[test]
    fn a_wrapper_without_dots_forwards_nothing() {
        let (signature, outer) = (signature("widths"), arguments("width= ..."));
        assert!(DotsWrapper::new(&signature, &outer, &|_| true).is_none());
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
            // An exact `w` doesn't abbreviate `wa` or `wab`.
            "w wa",
            "wab ... w",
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
            // Neither `wba` nor `wac` names a parameter of any receiver.
            "wba wac ...",
        ];
        let wrappers = wrappers.map(signature);
        let sites = ["...", "wa= ...", "w= ...", "... ...", "1 ...", "... w="].map(arguments);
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
            // With `wba wac ...`, each name can arrive without the other.
            "wa= wb= ...",
            // The wrapper may take `1` or pass it on.
            "wa= 1 ...",
        ];
        let calls = calls.map(arguments);
        let contents: Vec<_> = ["", "wa=", "wa=?"]
            .iter()
            .flat_map(|first| ["", "wab="].map(|second| format!("{first} {second}")))
            .flat_map(|names| ["", "wb="].map(|third| format!("{names} {third}")))
            .flat_map(|names| ["", "wba=", "wac="].map(|fourth| format!("{names} {fourth}")))
            .collect();
        let contents: Vec<_> = contents.iter().map(|names| arguments(names)).collect();

        check_grid(&receivers, &wrappers, &sites, &calls, &contents, &[
            "wa", "wb",
        ]);
    }

    /// In `h(... = 1, ...)`, the first `...` can abbreviate `...a`.
    /// The second can supply another argument named `...`.
    #[test]
    fn no_match_is_missed_for_an_argument_named_dots() {
        let receivers = ["...a", "...a ...", "... ...a", "...a ...b ..."].map(signature);
        let wrappers = ["...", "...a ...", "...b ...", "... ...a"].map(signature);
        let sites = ["...", "...= ...", "... ...="].map(arguments);
        let calls = ["...= ...", "... ...=", "...a= ...= ...", "...=? 1 ..."].map(arguments);
        let contents = ["", "...a=", "...b=", "...a= ...b=", "...=", "...a= ...="].map(arguments);
        check_grid(&receivers, &wrappers, &sites, &calls, &contents, &[
            "...a", "...b",
        ]);
    }

    /// Checks each receiver directly and through each wrapper at each site.
    /// Each name in `absent` is excluded from the outer `...` in turn.
    fn check_grid(
        receivers: &[Signature],
        wrappers: &[Signature],
        sites: &[Vec<SuppliedArgument<'_>>],
        calls: &[Vec<SuppliedArgument<'_>>],
        contents: &[Vec<SuppliedArgument<'_>>],
        absent: &[&str],
    ) {
        let routes = wrappers.iter().flat_map(|wrapper| {
            sites
                .iter()
                .map(move |site| Some((wrapper, site.as_slice())))
        });
        let mut found = 0;
        for wrapper in routes.chain([None]) {
            for receiver in receivers {
                let route = Route { wrapper, receiver };
                for outer in calls {
                    for absent in absent.iter().copied().map(Some).chain([None]) {
                        let listed = route.listed(outer, absent.as_slice());
                        let is_absent = |argument: &SuppliedArgument<'_>| matches!(argument, SuppliedArgument::Named { name, .. } if absent == Some(*name));
                        for contents in contents {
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
