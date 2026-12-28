//! Whether calls still match their arguments after a parameter is renamed.

use aether_syntax::RCall;
use anyhow::anyhow;
use biome_rowan::AstNode;
use oak_core::identifier::is_dot_dot_n;
use oak_core::identifier::RName;
use oak_core::syntax_ext::RCallExt;
use oak_db::workspace_files;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::FunctionId;
use oak_semantic::signature::match_supplied;
use oak_semantic::signature::ArgumentMatch;
use oak_semantic::signature::ArgumentMatches;
use oak_semantic::signature::CallArguments;
use oak_semantic::signature::MatchKind;
use oak_semantic::signature::Signature;
use oak_semantic::signature::SuppliedArgument;
use oak_types::SemanticModel;
use oak_types::Type;

use crate::name_resolution::candidate_functions;
use crate::rename::site_location;
use crate::rename::write_location;

/// Changing the name of one formal, and nothing else, in a function whose
/// definition Oak can read well enough to compare the calls.
pub(crate) struct ParameterRename<'a, 'db> {
    db: &'db dyn Db,
    owner: FunctionId<'db>,
    old: &'db str,
    new: &'a str,
    before: &'db Signature,
    after: Signature,
    /// The renamed formal.
    slot: usize,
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
        if old == new && !is_uncertain(old) {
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
        if is_uncertain(old) {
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
            if is_uncertain(sibling) {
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
        }))
    }

    /// Whether the rename could change how the written arguments match if a
    /// forwarded `...` is empty. An exact or partial match can change only if
    /// an argument name is a prefix of the old or new parameter name. R
    /// matches by position last, so unchanged named matches also preserve
    /// positional matches. Keep calls with unreadable arguments because we
    /// can't rule out such a name.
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
                is_uncertain(name) || self.old.starts_with(name) || self.new.starts_with(name)
            },
            SuppliedArgument::UnreadableName | SuppliedArgument::Malformed => true,
        }
    }

    /// One reason per blocking call, in file URL order and then source order.
    /// Only calls accepted by `keep` need a head lookup. Stopping at the first
    /// reason skips the remaining lookups.
    pub(crate) fn blockers<'s>(
        &'s self,
        keep: &'s dyn Fn(&RCall) -> bool,
    ) -> impl Iterator<Item = String> + use<'s, 'a, 'db> {
        let db = self.db;
        let mut files = workspace_files(db).clone();
        files.sort_by_cached_key(|file| file.path(db).to_url().to_string());
        files.into_iter().flat_map(move |file| {
            let model = SemanticModel::new(db, file);
            file.analyzed_calls(db, keep)
                .filter(move |(scope, call)| {
                    self.may_call_owner(model.call_head_type(*scope, call))
                })
                .filter_map(move |(_, call)| self.blocker(file, &call))
        })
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

    fn blocker(&self, file: File, call: &RCall) -> Option<String> {
        let at = |range| site_location(self.db, file, Some(range));
        let call_range = call.syntax().text_trimmed_range();
        let arguments = CallArguments::new(call).filter(|arguments| !arguments.has_syntax_error());
        let Some(arguments) = arguments else {
            return Some(format!(
                "Oak can't read the arguments of the call at {}.",
                at(call_range)
            ));
        };
        let supplied = arguments.supplied();
        let location = |index: usize| {
            at(arguments.syntax(index).map_or(call_range, |argument| {
                argument.syntax().text_trimmed_range()
            }))
        };

        if let Some(reason) = unreadable_argument(&supplied, location) {
            return Some(reason);
        }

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
                return Some(format!(
                    "{argument} is in a pipe stage, which can receive arguments that aren't written in the call."
                ));
            }
            if call.is_replacement_target() {
                return Some(format!(
                    "{argument} is in the target of an assignment, which Oak doesn't check."
                ));
            }
        }

        // Both matches assume `...` is empty. Say "could" because a
        // forwarded name can match a parameter exactly before R tries
        // to match a written abbreviation.
        let modal = match supplied.contains(&SuppliedArgument::ForwardedDots) {
            true => "could",
            false => "would",
        };
        // The arguments stay the same and only one parameter changes name.
        // Only that parameter can join or leave the set an ambiguous name
        // abbreviates, so comparing candidate counts is enough.
        let before = match_supplied(self.before, &supplied);
        let after = match_supplied(&self.after, &supplied);
        if before != after {
            return Some(
                self.changed_name(&supplied, &before, &after, modal, location)
                    .unwrap_or_else(|| {
                        format!(
                            "the call at {} {modal} match its arguments differently.",
                            at(call_range)
                        )
                    }),
            );
        }
        if relevant.is_some() && before.is_rejected() {
            return Some(format!(
                "R rejects the arguments of the call at {}, so Oak can't check it.",
                at(call_range)
            ));
        }
        None
    }

    /// Report the first named argument whose match changes. A positional
    /// argument can move only because a named match changed.
    fn changed_name(
        &self,
        supplied: &[SuppliedArgument],
        before: &ArgumentMatches,
        after: &ArgumentMatches,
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

    fn describe_change(&self, before: ArgumentMatch, after: ArgumentMatch) -> String {
        match (self.destination(before), self.destination(after)) {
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

fn unreadable_argument(
    supplied: &[SuppliedArgument],
    location: impl Fn(usize) -> String,
) -> Option<String> {
    supplied
        .iter()
        .enumerate()
        .find_map(|(index, argument)| match argument {
            SuppliedArgument::UnreadableName | SuppliedArgument::Malformed => Some(format!(
                "Oak can't read the argument at {}.",
                location(index)
            )),
            // R rejects `"" = 1`, but the parser and the matcher accept it.
            SuppliedArgument::Named { name: "", .. } => Some(format!(
                "the argument at {} has an empty name.",
                location(index)
            )),
            SuppliedArgument::Named { name, .. } if is_uncertain(name) => Some(format!(
                "Oak can't tell how R reads the argument name `{name}` at {}.",
                location(index)
            )),
            SuppliedArgument::Named { .. } |
            SuppliedArgument::Positional |
            SuppliedArgument::ForwardedDots => None,
        })
}

/// Whether R may read a different name than the text `name`. Oak keeps the
/// text between backticks as written, so `` `\x77idth` `` can name `width`,
/// and a line break in the name can be `\r\n` where R reads `\n`. A decoded
/// string name can also contain either character, which this treats the same
/// way.
fn is_uncertain(name: &str) -> bool {
    name.contains(['\\', '\r'])
}
