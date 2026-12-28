//! The argument names to edit when a parameter is renamed, and the calls that
//! prevent the rename.

use std::cell::OnceCell;

use aether_syntax::AnyRArgumentName;
use aether_syntax::RCall;
use anyhow::anyhow;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::identifier::is_dot_dot_n;
use oak_core::identifier::RName;
use oak_core::syntax_ext::RCallExt;
use oak_db::workspace_files;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::FunctionId;
use oak_db::Scope;
use oak_semantic::replacement::replacement;
use oak_semantic::replacement::Replacement;
use oak_semantic::signature::is_uncertain_name;
use oak_semantic::signature::match_every_expansion;
use oak_semantic::signature::match_supplied;
use oak_semantic::signature::ArgumentMap;
use oak_semantic::signature::ArgumentMatch;
use oak_semantic::signature::ArgumentSource;
use oak_semantic::signature::CallArguments;
use oak_semantic::signature::MatchKind;
use oak_semantic::signature::Signature;
use oak_semantic::signature::SuppliedArgument;
use oak_types::ForwardedCall;
use oak_types::ForwardingLookup;
use oak_types::ForwardingSite;
use oak_types::ReceiverMatch;
use oak_types::SemanticModel;
use oak_types::Substitution;
use oak_types::Type;
use oak_types::Unresolved;
use oak_types::WrapperMatch;

use crate::name_resolution::candidate_functions;
use crate::rename::site_location;
use crate::rename::write_location;
use crate::FileRange;

/// The signatures before and after renaming one parameter. Oak checks calls
/// that may run this function against both signatures. Apart from expanding
/// an abbreviation of the renamed parameter, every argument must match as
/// before, even in calls Oak can't edit. This includes the arguments that
/// reach the function through the `...` of one wrapper.
pub(crate) struct ParameterRename<'a, 'db> {
    db: &'db dyn Db,
    owner: FunctionId<'db>,
    old: &'db str,
    new: &'a str,
    before: &'db Signature,
    after: Signature,
    /// The renamed formal.
    slot: usize,
    /// Checking whether the owner forwards its caller's arguments requires
    /// searching the calls in its frame. Skip that search unless a call needs
    /// an edit.
    forwards: OnceCell<bool>,
    /// Shared by all the calls, so that each wrapper is searched only once.
    forwarding: ForwardingLookup<'db>,
}

impl<'a, 'db> ParameterRename<'a, 'db> {
    /// `None` when the parameter keeps its name. An error when the definition
    /// alone, whatever its callers, shows that the new name fails or can't be
    /// checked.
    pub(crate) fn new(
        db: &'db dyn Db,
        parameter: Definition<'db>,
        new_name: &'a RName,
    ) -> anyhow::Result<Option<Self>> {
        let old = parameter.name(db).text(db).as_str();
        let new = new_name.semantic();
        // With an escape in `old`, equal texts are different names: the new
        // `\x77idth` is that text, but `` `\x77idth` `` in the source is `width`.
        if old == new && !is_uncertain_name(old) {
            return Ok(None);
        }
        let location = write_location(db, parameter);
        let refuse = |reason: String| Err(anyhow!("Can't rename `{old}` to `{new}`: {reason}"));

        for name in [old, new] {
            if name == "..." || is_dot_dot_n(name) {
                return refuse(format!(
                    "`{name}` has a special meaning as the name of the parameter at {location}."
                ));
            }
        }
        if is_uncertain_name(old) {
            return refuse(format!(
                "Oak can't tell how R reads the name of the parameter at {location}."
            ));
        }
        let Some(owner) = parameter.file(db).function(db, parameter.scope(db)) else {
            return refuse(format!(
                "Oak can't find the function of the parameter at {location}."
            ));
        };
        let before = owner.signature(db);
        if !before.is_complete() {
            return refuse(format!(
                "Oak can't read all the parameters of the function of the parameter at {location}."
            ));
        }
        for sibling in before.formals() {
            let sibling = sibling.name();
            if sibling == new {
                return refuse(format!(
                    "the function of the parameter at {location} already has a parameter `{new}`."
                ));
            }
            if is_uncertain_name(sibling) {
                return refuse(format!(
                    "the function of the parameter at {location} has a parameter `{sibling}`. Oak can't tell how R reads that name, so the names could clash."
                ));
            }
        }
        let Some((slot, after)) = rename_only_formal(before, old, new) else {
            return refuse(format!(
                "the function of the parameter at {location} doesn't have exactly one parameter `{old}`."
            ));
        };
        // `h(x) <- v` supplies `value` by name, and the index records no call
        // to `h<-` there.
        if let Some(setter) = owner.replacement_binding(db) {
            let name = setter.name(db).text(db);
            let location = write_location(db, setter);
            return refuse(format!(
                "`{name}` at {location} is a replacement function, and Oak doesn't check the assignments that call it."
            ));
        }

        Ok(Some(Self {
            db,
            owner,
            old,
            new,
            before,
            after,
            slot,
            forwards: OnceCell::new(),
            forwarding: ForwardingLookup::new(db),
        }))
    }

    /// Whether the call needs a head lookup. Only a full or abbreviated form
    /// of the old or new parameter name can need an edit or gain or lose a
    /// match. R matches by position last, so unchanged named matches also
    /// preserve positional matches.
    ///
    /// With `relay <- function(...) h(w = 3, ...)` and parameters `width` and
    /// `weight` in `h()`, `relay(weight = 20)` leaves only `width` for `w` to
    /// match. The filter skips `relay(weight = 20)` when renaming `width` to
    /// `size`. If the wrapper is in the workspace, checking `h(w = 3, ...)`
    /// itself catches the change in what `w` can match.
    ///
    /// The filter isn't exact if the wrapper is in an installed package,
    /// because [`Self::affected_calls()`] doesn't check the calls inside it.
    /// `relay(weight = 20)` and `relay(20)` are then skipped, although they can
    /// match differently after the rename.
    ///
    /// Keep calls with unreadable arguments because we can't rule out such a
    /// name. Treat forwarded `...` as empty, just as the matcher does.
    ///
    /// This skips `h(1, ...)` even if `...` could supply a named argument
    /// that matches differently after the rename.
    pub(crate) fn may_affect(&self, call: &RCall) -> bool {
        let Some(arguments) = CallArguments::new(call) else {
            return true;
        };
        arguments.has_syntax_error() ||
            arguments
                .supplied()
                .iter()
                .any(|argument| self.may_name_parameter(argument))
    }

    fn may_name_parameter(&self, argument: &SuppliedArgument) -> bool {
        match argument {
            SuppliedArgument::Positional | SuppliedArgument::ForwardedDots => false,
            SuppliedArgument::Named { name, .. } => {
                is_uncertain_name(name) || self.old.starts_with(name) || self.new.starts_with(name)
            },
            SuppliedArgument::UnreadableName | SuppliedArgument::Malformed => true,
        }
    }

    /// Yields the range of each argument name to replace or the reason a call
    /// prevents the rename, in file URL order and then source order. Skips
    /// calls that can stay as written.
    ///
    /// Only calls accepted by `keep` need a head lookup. Stopping at the first
    /// reason skips the remaining lookups.
    pub(crate) fn affected_calls<'s>(
        &'s self,
        keep: &'s dyn Fn(&RCall) -> bool,
    ) -> impl Iterator<Item = Result<FileRange, String>> + use<'s, 'a, 'db> {
        let db = self.db;
        let mut files = workspace_files(db).clone();
        files.sort_by_cached_key(|file| file.path(db).to_url().to_string());
        files.into_iter().flat_map(move |file| {
            let model = SemanticModel::new(db, file);
            file.analyzed_calls(db, keep)
                .filter_map(move |(scope, call)| {
                    let head = model.call_head_type(scope, &call);
                    self.affected_name(file, scope, &call, head).transpose()
                })
                .map(move |name| name.map(|range| FileRange { file, range }))
        })
    }

    /// The argument name to edit in `call`, `None` when the call can stay as
    /// written, or a reason that prevents the rename. The call may run the
    /// owner, a wrapper that passes arguments on to the owner, or either one
    /// as in `f <- if (k) h else relay`. So a call that is fine for the owner
    /// can still break through the wrapper.
    fn affected_name(
        &self,
        file: File,
        scope: Scope<'db>,
        call: &RCall,
        head: Type<'db>,
    ) -> Result<Option<TextRange>, String> {
        let direct = match self.may_call_owner(head) {
            true => self.check_call(file, call, head)?,
            false => None,
        };
        let edited = direct.map(|(index, _)| index);
        let forwarded = self.check_forwarded_call(file, scope, call, edited)?;
        Ok(direct.map(|(_, name)| name).or(forwarded))
    }

    /// Whether the type of a call's head includes the owner, or a shipped
    /// declaration that can stand for it. The arguments then match against the
    /// owner's own signature.
    ///
    /// Two workspace copies of `withr` share one shipped declaration, so a call
    /// of one copy can refuse a rename in the other.
    fn may_call_owner(&self, head: Type<'db>) -> bool {
        candidate_functions(self.db, &head).any(|function| {
            function == self.owner || function.real_functions(self.db).contains(&self.owner)
        })
    }

    /// Check a call that may run the owner. Return the index of the argument to
    /// edit with the range of its name, `None` when the call can stay as
    /// written, or a reason that prevents the rename.
    fn check_call(
        &self,
        file: File,
        call: &RCall,
        head: Type<'db>,
    ) -> Result<Option<(usize, TextRange)>, String> {
        let arguments = self.readable_arguments(file, call)?;
        let supplied = arguments.supplied();
        let location = |index| self.argument_location(file, call, &arguments, index);

        let relevant = supplied
            .iter()
            .enumerate()
            .find_map(|(index, argument)| match argument {
                SuppliedArgument::Named { name, .. } if self.may_name_parameter(argument) => {
                    Some(format!("`{name} =` at {}", location(index)))
                },
                _ => None,
            });
        // `match_supplied()` sees only the written arguments. A pipe or
        // replacement assignment can supply others implicitly.
        if let Some(argument) = &relevant {
            if call.is_piped() {
                return Err(format!(
                    "{argument} is in a pipe stage, which can receive arguments that aren't written in the call."
                ));
            }
            match replacement(call) {
                None => {},
                Some(Replacement::Possible) => {
                    return Err(possible_replacement(argument));
                },
                Some(Replacement::Setter | Replacement::GetterAndSetter | Replacement::Fails) => {
                    return Err(format!(
                        "{argument} is in the target of an assignment, which Oak doesn't check."
                    ));
                },
            }
        }

        // Both matches assume `...` is empty. Say "could" because a
        // forwarded name can match a parameter exactly before R tries
        // to match a written abbreviation.
        let modal = match supplied.contains(&SuppliedArgument::ForwardedDots) {
            true => "could",
            false => "would",
        };
        let before = match_supplied(self.before, &supplied);
        let edited = self.argument_to_edit(head, &supplied, &before);
        let mut renamed = supplied.clone();
        if let Some(SuppliedArgument::Named { name, .. }) =
            edited.and_then(|index| renamed.get_mut(index))
        {
            *name = self.new;
        }
        // `ArgumentMap` counts the formals an ambiguous name could match.
        // Without an edit, only the renamed formal can enter or leave that
        // set, so the count suffices. We never edit an ambiguous call.
        let expected = match edited {
            Some(index) => before.with_exact_match(index),
            None => before.clone(),
        };
        let after = match_supplied(&self.after, &renamed);
        if expected != after {
            return Err(self
                .changed_name(&supplied, &expected, &after, modal, location)
                .unwrap_or_else(|| {
                    format!(
                        "the call at {} {modal} match its arguments differently.",
                        self.call_location(file, call)
                    )
                }));
        }
        if relevant.is_some() && before.is_rejected() {
            return Err(format!(
                "R rejects the arguments of the call at {}, so Oak can't check it.",
                self.call_location(file, call)
            ));
        }

        let Some(index) = edited.filter(|&index| supplied[index] != renamed[index]) else {
            return Ok(None);
        };
        let name = editable_name(&arguments, index, location)?;
        Ok(Some((index, name)))
    }

    /// The written arguments of a call, or a reason to refuse if Oak can't read
    /// them all. Use this only after establishing that the call may supply
    /// arguments to the owner. An unreadable argument elsewhere isn't a reason
    /// to refuse.
    fn readable_arguments(&self, file: File, call: &RCall) -> Result<CallArguments, String> {
        let arguments = CallArguments::new(call).filter(|arguments| !arguments.has_syntax_error());
        let Some(arguments) = arguments else {
            return Err(format!(
                "Oak can't read the arguments of the call at {}.",
                self.call_location(file, call)
            ));
        };
        let Some(index) = arguments.first_unreadable() else {
            return Ok(arguments);
        };
        let location = self.argument_location(file, call, &arguments, index);
        Err(match arguments.supplied()[index] {
            // R rejects `"" = 1`, but the parser and the matcher accept it.
            SuppliedArgument::Named { name: "", .. } => {
                format!("the argument at {location} has an empty name.")
            },
            SuppliedArgument::Named { name, .. } => {
                format!("Oak can't tell how R reads the argument name `{name}` at {location}.")
            },
            _ => format!("Oak can't read the argument at {location}."),
        })
    }

    /// Check a call that may run a wrapper of the owner, such as
    /// `relay(width = 10)` with `relay <- function(...) h(...)`. Return the
    /// range of the name to edit in this call, `None` when the call can stay as
    /// written, or a reason that prevents the rename. `edited` is the argument
    /// that [`Self::check_call()`] edits in the same call.
    ///
    /// Refuse if a known match with the owner would change, or if Oak knows
    /// that a relevant name may reach the owner but can't check it. An unknown
    /// destination alone isn't a reason to refuse.
    fn check_forwarded_call(
        &self,
        file: File,
        scope: Scope<'db>,
        call: &RCall,
        edited: Option<usize>,
    ) -> Result<Option<TextRange>, String> {
        let answer = self.forwarding.follow(scope, call);
        // With an implicit input or another possible binding of `...`, Oak
        // can't establish which arguments reach the owner. That alone isn't a
        // reason to refuse.
        let is_opaque = |unresolved: &[Unresolved]| {
            unresolved
                .iter()
                .any(|reason| matches!(reason, Unresolved::ImplicitInput | Unresolved::DotsBinding))
        };
        let sites: Vec<_> = answer
            .sites()
            .filter(|site| site.receivers().contains(&self.owner))
            .filter(|site| !is_opaque(site.unresolved()))
            .collect();
        let Some(site) = sites.first() else {
            return Ok(None);
        };
        if is_opaque(answer.unresolved()) {
            return Ok(None);
        }
        let written = self.readable_arguments(file, call)?;
        if answer
            .unresolved()
            .contains(&Unresolved::PossibleReplacement)
        {
            let supplied = written.supplied();
            let mut wrappers: Vec<_> = sites.iter().map(|site| site.wrapper()).collect();
            wrappers.dedup();
            let relevant = wrappers
                .iter()
                .find_map(|wrapper| {
                    let signature = wrapper.signature(self.db);
                    let matched = signature
                        .is_readable()
                        .then(|| match_every_expansion(signature, &supplied));
                    self.possibly_forwarded(matched.as_ref(), &supplied)
                })
                .and_then(|index| self.describe_name(file, &written, &supplied, index));
            return match relevant {
                Some(argument) => Err(possible_replacement(&argument)),
                None => Ok(None),
            };
        }
        let Some(arguments) = answer.arguments() else {
            return Ok(None);
        };
        let supplied = arguments.supplied();

        if answer.unresolved().contains(&Unresolved::TooManyArguments) {
            let relevant = supplied
                .iter()
                .position(|argument| self.may_name_parameter(argument))
                .and_then(|index| self.describe_name(file, arguments, &supplied, index));
            return match relevant {
                Some(argument) => Err(format!(
                    "Oak can't check {argument} because there are too many arguments and parameters to match in the calls that may get it, such as the one at {}.",
                    self.site_location(site)
                )),
                None => Ok(None),
            };
        }

        let before = answer.matches();
        for site in sites {
            if let Some((index, reason)) = self.unreadable_forwarding(site, &before, &supplied) {
                let argument = self.describe_name(file, arguments, &supplied, index);
                if let Some(argument) = argument {
                    return Err(format!("Oak can't check {argument} because {reason}."));
                }
            }
        }

        let rejected = self
            .owner_matches(&before)
            .filter(|matched| matched.arguments.is_rejected());
        for matched in rejected {
            let relevant = self
                .relevant_source(matched, &supplied)
                .and_then(|index| self.describe_name(file, arguments, &supplied, index));
            if let Some(argument) = relevant {
                return Err(format!(
                    "R rejects the arguments of the call at {} when it passes on {argument}, so Oak can't check it.",
                    self.site_location(matched.site)
                ));
            }
        }

        // If `check_call()` already edits a name, this call runs only the owner,
        // which can pass its `...` to itself. The matches must then hold with
        // that edit, because one written call can't take two different ones.
        if edited.is_none() {
            if let Some(index) = self.forwarded_argument_to_edit(&answer, &before) {
                if matches!(supplied[index], SuppliedArgument::Named { name, .. } if name == self.new)
                {
                    return Ok(None);
                }
                let location = |index| self.argument_location(file, call, arguments, index);
                return editable_name(arguments, index, location).map(Some);
            }
        }

        let names = edited.map(|index| (index, self.new));
        let after = answer.matches_with(Substitution {
            names: names.as_slice(),
            signature: Some((self.owner, &self.after)),
        });
        // Both answers list the same receivers. Only a changed match of the
        // wrapper could remove one. The wrapper's signature or arguments change
        // only if it is the owner, and `check_call()` has compared that match.
        let pairs = self.owner_matches(&before).zip(self.owner_matches(&after));
        for (before, after) in pairs {
            if let Some(reason) =
                self.changed_forwarding(file, call, arguments, &supplied, before, after)
            {
                return Err(reason);
            }
        }
        Ok(None)
    }

    /// A relevant argument of a readable outer call, and why Oak can't check
    /// it at `site`.
    fn unreadable_forwarding(
        &self,
        site: &ForwardingSite<'db>,
        matches: &[WrapperMatch<'_, 'db>],
        supplied: &[SuppliedArgument],
    ) -> Option<(usize, String)> {
        let problem = if !site.wrapper().signature(self.db).is_readable() {
            "it can't read all the parameters of the function that makes the call at"
        } else if site.unresolved().contains(&Unresolved::UnreadableArguments) {
            "it can't read the other arguments of the call at"
        } else if site.unresolved().contains(&Unresolved::PossibleReplacement) {
            "an assignment may modify the result of the call at"
        } else {
            return None;
        };
        let matched = matches
            .iter()
            .find(|matched| matched.wrapper == site.wrapper())
            .map(|matched| &matched.arguments);
        if matched.is_some_and(ArgumentMap::is_rejected) {
            return None;
        }
        let index = self.possibly_forwarded(matched, supplied)?;
        Some((index, format!("{problem} {}", self.site_location(site))))
    }

    /// The index in the outer call of the first argument that has a relevant
    /// name and that a wrapper may pass on. The argument must match the wrapper's
    /// `...`. If Oak can't read the wrapper's parameters, `matched` is `None` and
    /// any relevant name may reach the owner.
    fn possibly_forwarded(
        &self,
        matched: Option<&ArgumentMap>,
        supplied: &[SuppliedArgument],
    ) -> Option<usize> {
        supplied.iter().enumerate().position(|(index, argument)| {
            self.may_name_parameter(argument) &&
                matched.is_none_or(|matched| matched.arguments()[index] == ArgumentMatch::Dots)
        })
    }

    /// The matches with the owner, in the order of the calls that make them.
    fn owner_matches<'m, 's>(
        &'m self,
        matches: &'m [WrapperMatch<'s, 'db>],
    ) -> impl Iterator<Item = &'m ReceiverMatch<'s, 'db>> {
        matches
            .iter()
            .flat_map(|wrapper| &wrapper.receivers)
            .filter(|matched| matched.receiver == self.owner)
    }

    /// The index in the outer call of an argument that reaches the owner and
    /// whose name may concern the renamed parameter.
    fn relevant_source(
        &self,
        matched: &ReceiverMatch<'_, 'db>,
        supplied: &[SuppliedArgument],
    ) -> Option<usize> {
        matched.sources.iter().find_map(|source| match *source {
            ArgumentSource::Outer(index) if self.may_name_parameter(&supplied[index]) => {
                Some(index)
            },
            _ => None,
        })
    }

    /// The index in the outer call of the argument that names the renamed
    /// parameter, if Oak can edit it there. With `None`, the arguments must
    /// still match as written.
    ///
    /// Oak must know that the wrapper passes its `...` to just one call of the
    /// owner. Another receiver might still expect the old name. As in
    /// [`Self::argument_to_edit()`], the owner must not pass its caller's
    /// arguments on to a method.
    ///
    /// The edit must keep every other match, at the wrapper too. For example,
    /// a parameter `size` of the wrapper would take `size = 10` for itself.
    fn forwarded_argument_to_edit(
        &self,
        answer: &ForwardedCall<'db>,
        before: &[WrapperMatch<'_, 'db>],
    ) -> Option<usize> {
        let [wrapper] = before else {
            return None;
        };
        let [matched] = wrapper.receivers.as_slice() else {
            return None;
        };
        // `renamed_argument()` assumes a match with the owner's signature.
        if matched.receiver != self.owner {
            return None;
        }
        let position = self.renamed_argument(&matched.arguments)?;
        let ArgumentSource::Outer(index) = matched.sources[position] else {
            return None;
        };
        answer.complete_route()?;
        if self.forwards_caller_arguments() {
            return None;
        }

        let after = answer.matches_with(Substitution {
            names: &[(index, self.new)],
            signature: Some((self.owner, &self.after)),
        });
        let [edited_wrapper] = after.as_slice() else {
            return None;
        };
        let [edited] = edited_wrapper.receivers.as_slice() else {
            return None;
        };
        // Check the wrapper's match explicitly, although the sources would also
        // differ if the wrapper kept the renamed argument.
        let keeps_matches = edited_wrapper.arguments == wrapper.arguments &&
            edited.sources == matched.sources &&
            edited.arguments == matched.arguments.with_exact_match(position);
        keeps_matches.then_some(index)
    }

    /// Why the owner would get the arguments differently at one call inside a
    /// wrapper. `None` if every established match stays the same.
    fn changed_forwarding(
        &self,
        file: File,
        call: &RCall,
        arguments: &CallArguments,
        supplied: &[SuppliedArgument],
        before: &ReceiverMatch<'_, 'db>,
        after: &ReceiverMatch<'_, 'db>,
    ) -> Option<String> {
        let reaches_owner = self.relevant_source(before, supplied).is_some();
        let changes = || {
            before
                .arguments
                .arguments()
                .iter()
                .zip(after.arguments.arguments())
                .zip(before.sources.iter())
                .filter(move |((before, after), _)| has_changed(**before, **after, reaches_owner))
        };
        changes().next()?;

        let inner_file = before.site.scope().file(self.db);
        let inner_location = self.site_location(before.site);
        // Prefer an argument of the outer call. The user can change that one
        // without affecting the other calls of the wrapper.
        let outer = changes().find_map(|((before, after), source)| {
            let ArgumentSource::Outer(index) = *source else {
                return None;
            };
            let argument = self.describe_name(file, arguments, supplied, index)?;
            let change = self.describe_change(*before, *after);
            Some(format!(
                "{argument} would {change} when the call at {inner_location} passes it on."
            ))
        });
        let fixed = || {
            let inner = before.site.arguments()?;
            let inner_supplied = inner.supplied();
            changes().find_map(|((before, after), source)| {
                let ArgumentSource::Receiver(index) = *source else {
                    return None;
                };
                let argument = self.describe_name(inner_file, inner, &inner_supplied, index)?;
                let change = self.describe_change(*before, *after);
                Some(format!(
                    "{argument} would {change} with the arguments of the call at {}.",
                    self.call_location(file, call)
                ))
            })
        };
        Some(outer.or_else(fixed).unwrap_or_else(|| {
            format!(
                "the call at {inner_location} would match the arguments of the call at {} differently.",
                self.call_location(file, call)
            )
        }))
    }

    /// An argument name and its location, as messages show them. `None` if the
    /// argument has no name. Pass the result of `arguments.supplied()` to avoid
    /// rebuilding the whole list for each name.
    fn describe_name(
        &self,
        file: File,
        arguments: &CallArguments,
        supplied: &[SuppliedArgument],
        index: usize,
    ) -> Option<String> {
        let SuppliedArgument::Named { name, .. } = supplied.get(index)? else {
            return None;
        };
        let range = arguments.syntax(index)?.syntax().text_trimmed_range();
        let location = site_location(self.db, file, Some(range));
        Some(format!("`{name} =` at {location}"))
    }

    fn argument_location(
        &self,
        file: File,
        call: &RCall,
        arguments: &CallArguments,
        index: usize,
    ) -> String {
        match arguments.syntax(index) {
            Some(argument) => {
                site_location(self.db, file, Some(argument.syntax().text_trimmed_range()))
            },
            None => self.call_location(file, call),
        }
    }

    fn site_location(&self, site: &ForwardingSite<'db>) -> String {
        self.call_location(site.scope().file(self.db), site.call())
    }

    fn call_location(&self, file: File, call: &RCall) -> String {
        site_location(self.db, file, Some(call.syntax().text_trimmed_range()))
    }

    /// The index of the argument that names the renamed parameter, in full or
    /// in part, if Oak can edit it. With `None`, the arguments must still
    /// match as written. Oak never expands even an abbreviation if:
    ///
    /// - The call head's type isn't exactly the function being renamed. A union
    ///   with `Unknown` or a shipped declaration can also represent a function
    ///   that keeps the old parameter name.
    ///
    /// - The call forwards `...`. A forwarded argument can supply the new name
    ///   too, or take an exact match before R tries an abbreviation.
    ///
    /// - R rejects the call. The name may be meant for another parameter.
    ///
    /// - The function may forward its caller's arguments. For example,
    ///   `UseMethod()` passes the written names to a method whose parameters
    ///   Oak isn't renaming.
    ///
    /// In `h(width = , 42)`, the empty argument names `width` but `42` supplies
    /// its value. That's why we look at each argument's match rather than
    /// [`ArgumentMap::formal_argument()`].
    fn argument_to_edit(
        &self,
        head: Type<'db>,
        supplied: &[SuppliedArgument],
        before: &ArgumentMap,
    ) -> Option<usize> {
        if head != Type::Function(self.owner) ||
            supplied.contains(&SuppliedArgument::ForwardedDots) ||
            before.is_rejected()
        {
            return None;
        }
        let index = self.renamed_argument(before)?;
        (!self.forwards_caller_arguments()).then_some(index)
    }

    /// The index of the argument that names the renamed parameter, in full or
    /// in part, in a match with the owner.
    fn renamed_argument(&self, matches: &ArgumentMap) -> Option<usize> {
        matches.arguments().iter().position(|matched| {
            matches!(
                matched,
                ArgumentMatch::Formal {
                    index,
                    kind: MatchKind::Exact | MatchKind::Partial,
                } if *index == self.slot
            )
        })
    }

    fn forwards_caller_arguments(&self) -> bool {
        *self
            .forwards
            .get_or_init(|| may_forward_caller_arguments(self.db, self.owner))
    }

    /// Report the first named argument whose match changes. A positional
    /// argument can move only because a named match changed.
    fn changed_name(
        &self,
        supplied: &[SuppliedArgument],
        before: &ArgumentMap,
        after: &ArgumentMap,
        modal: &str,
        location: impl Fn(usize) -> String,
    ) -> Option<String> {
        supplied
            .iter()
            .enumerate()
            .find_map(|(index, argument)| match argument {
                SuppliedArgument::Named { name, .. }
                    if before.arguments()[index] != after.arguments()[index] =>
                {
                    let change =
                        self.describe_change(before.arguments()[index], after.arguments()[index]);
                    Some(format!(
                        "`{name} =` at {} {modal} {change}.",
                        location(index)
                    ))
                },
                _ => None,
            })
    }

    /// When one match is `Unknown`, describe only what the other match
    /// establishes. Losing an exact match doesn't tell us where the argument
    /// goes instead.
    fn describe_change(&self, before: ArgumentMatch, after: ArgumentMatch) -> String {
        match (self.destination(before), self.destination(after)) {
            (before, None) if after == ArgumentMatch::Unknown => {
                let parameter = before.unwrap_or_else(|| "a parameter".to_string());
                format!("no longer match {parameter} exactly")
            },
            (None, Some(after)) if before == ArgumentMatch::Unknown => {
                format!("match {after} exactly")
            },
            (None, None) if (before, after) == (ArgumentMatch::Unknown, ArgumentMatch::Unused) => {
                "be rejected by R as unused".to_string()
            },
            (Some(before), Some(destination)) if before == destination => match after {
                ArgumentMatch::Formal {
                    kind: MatchKind::Exact,
                    ..
                } => format!("match {destination} exactly instead of partially"),
                _ => format!("match {destination} only partially"),
            },
            (Some(before), Some(after)) => format!("supply {after} instead of {before}"),
            (None, Some(after)) => format!("supply {after}"),
            (_, None) => match (before, after) {
                (_, ArgumentMatch::Duplicate { .. }) => {
                    "name a parameter that already has an argument".to_string()
                },
                (
                    ArgumentMatch::AmbiguousPartial { .. },
                    ArgumentMatch::AmbiguousPartial { .. },
                ) => "abbreviate a different set of parameters".to_string(),
                (_, ArgumentMatch::AmbiguousPartial { .. }) => {
                    "abbreviate several parameters".to_string()
                },
                _ => "not match any parameter".to_string(),
            },
        }
    }

    fn destination(&self, matched: ArgumentMatch) -> Option<String> {
        match matched {
            ArgumentMatch::Formal { index, .. } if index == self.slot => {
                Some("the renamed parameter".to_string())
            },
            ArgumentMatch::Formal { index, .. } => {
                Some(format!("`{}`", self.before.formals()[index].name()))
            },
            ArgumentMatch::Dots => Some("`...`".to_string()),
            ArgumentMatch::Duplicate { .. } |
            ArgumentMatch::AmbiguousPartial { .. } |
            ArgumentMatch::Unused |
            ArgumentMatch::Unknown => None,
        }
    }
}

/// `UseMethod()` forwards the arguments of the function whose frame it
/// runs in. A call inside `on.exit()` counts, but a call inside a nested
/// function forwards that function's arguments instead.
///
/// Oak misses dispatch through an infix operator. With
/// `` `%u%` <- UseMethod ``, `"h" %u% x` dispatches on `x`, but the index
/// records no use of `%u%` at the operator. Oak recognizes the equivalent call
/// `` `%u%`("h", x) ``.
fn may_forward_caller_arguments(db: &dyn Db, function: FunctionId) -> bool {
    let model = SemanticModel::new(db, function.file(db));
    function.frame_calls(db).any(|(scope, call)| {
        candidate_functions(db, &model.call_head_type(scope, &call)).any(|callee| {
            callee
                .declaration(db)
                .as_ref()
                .is_some_and(|declaration| declaration.forwards_caller_arguments())
        })
    })
}

/// The position of the only formal called `old`, and the signature that calls
/// it `new`.
fn rename_only_formal(before: &Signature, old: &str, new: &str) -> Option<(usize, Signature)> {
    let mut slots = before
        .formals()
        .iter()
        .enumerate()
        .filter(|(_, formal)| formal.name() == old);
    let (slot, _) = slots.next()?;
    if slots.next().is_some() {
        return None;
    }
    Some((slot, before.with_formal_name(slot, new)?))
}

/// The range of an argument name if Oak can rewrite it, or a reason to refuse.
fn editable_name(
    arguments: &CallArguments,
    index: usize,
    location: impl Fn(usize) -> String,
) -> Result<TextRange, String> {
    let name = arguments
        .syntax(index)
        .and_then(|argument| argument.name_clause()?.name().ok());
    match name {
        Some(name @ (AnyRArgumentName::RIdentifier(_) | AnyRArgumentName::RStringValue(_))) => {
            Ok(name.syntax().text_trimmed_range())
        },
        // R accepts `NULL =`, `... =` and `..1 =`, and they can match a
        // parameter, as `..1 =` abbreviates `..1st`. `editable_delimiter()`
        // can't rewrite these tokens.
        _ => Err(format!(
            "Oak can't rewrite the argument name at {}, which is written as a special token.",
            location(index)
        )),
    }
}

/// The reason to refuse for an argument of [`Replacement::Possible`].
fn possible_replacement(argument: &str) -> String {
    format!("{argument} may be in the target of an assignment, which Oak doesn't check.")
}

/// Whether the rename changes an established match. `reaches_owner` means that
/// at least one argument from the outer call reaches the owner with a name that
/// could match the old or new parameter name.
///
/// When the outer call forwards its own `...`, a partial match can depend on
/// what `...` contains. An `Unknown` match may already send the argument to
/// `...`, so comparing `Unknown` with `Dots` doesn't establish a change. Oak
/// can still establish two things:
///
/// - The name starts or stops naming a parameter exactly.
/// - R rejects the argument as unused after the rename. Count this only if the
///   outer call passes on a relevant name. Otherwise the name is written in the
///   wrapper, where Oak checks it separately if the wrapper is in the
///   workspace.
fn has_changed(before: ArgumentMatch, after: ArgumentMatch, reaches_owner: bool) -> bool {
    match (before, after) {
        (ArgumentMatch::Unknown, ArgumentMatch::Unused) => reaches_owner,
        (ArgumentMatch::Unknown, known) | (known, ArgumentMatch::Unknown) => matches!(
            known,
            ArgumentMatch::Formal { .. } | ArgumentMatch::Duplicate { .. }
        ),
        _ => before != after,
    }
}
