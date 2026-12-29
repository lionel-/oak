use std::sync::Arc;

use aether_syntax::RCall;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Formal;
use oak_db::FunctionId;
use oak_db::Package;
use oak_index::declaration::Declaration;
use oak_index::signature::CallArguments;
use oak_index::signature::MatchedArguments;

use crate::documentation_target::lookup_resolution;
use crate::name_resolution::resolve_name;
use crate::name_resolution::NameResolution;
use crate::pipe_stage::resolve_stage;
use crate::ActiveFormal;
use crate::CallSite;
use crate::DocumentationLookup;

/// What [`callee_description()`] finds for a callee.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CalleeLookup<'db> {
    /// The callee's formals and where they come from, or `None` under the
    /// conditions listed on [`callee_description()`].
    pub description: Option<CalleeDescription<'db>>,
    /// The installed packages resolution consulted
    /// ([`Package::is_installed()`]), in lookup order, whether or not they
    /// supplied a definition. For bare names, this includes each stopping
    /// layer and its full re-export chain (the typed supplier report). Pending
    /// sources can change the callee or its formals, so hosts need this list
    /// even when `description` is `None`.
    pub packages: Vec<Package>,
}

/// Formal parameters from the callable function literals, without R
/// evaluation. Defaults retain their source spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalleeDescription<'db> {
    pub formals: Vec<Formal>,
    /// Real bindings in lookup order. This list can be empty or partial
    /// when a candidate has no site. An alias gives the alias binding,
    /// and a declaration can give different formals from a real site.
    pub definitions: Vec<Definition<'db>>,
    /// The first binding's package, or the declaring package without a
    /// real site. A script alias or an absent package gives `None`.
    /// For a re-export this can be the donor, not the written package.
    /// For documentation use [`documentation_target()`](crate::documentation_target()).
    pub package: Option<Package>,
}

/// Describe the callee whose expression spans `callee` in `file`, such as
/// `f` in `f(x)` or `pkg::f` in `pkg::f(x)`. This shares supplier evidence with
/// [`documentation_target()`], so signature help and documentation lookup
/// derive their results from the same lookup.
///
/// Bare calls skip non-functions. Possible writes count for agreement.
/// When a write can hold a function or a non-function, both its callable
/// members and the outer candidates count.
/// Qualified calls respect `::` export visibility. Aliases and declarations
/// give the formals of their function literal, not the binding's source.
///
/// A description needs a name and at least one function in the head type.
/// All functions must supply the same parameter names in the same order.
/// Defaults agree if their one-line text matches or both are known constants
/// of the same type and value. With more than one function, every parameter
/// list must be complete. The signature shows the first function's spelling.
/// Unknown supplies no competing signature.
///
/// [`documentation_target()`]: crate::documentation_target()
pub fn callee_description<'db>(
    db: &'db dyn Db,
    file: File,
    callee: TextRange,
) -> CalleeLookup<'db> {
    let Some(resolved) = resolve_name(db, file, callee) else {
        return CalleeLookup::default();
    };
    describe_resolution(db, resolved)
}

/// A callee's static description and documentation candidates, computed
/// from shared name resolution by [`callee_help()`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CalleeHelp<'db> {
    /// What [`callee_description()`] finds.
    pub callee: CalleeLookup<'db>,
    /// What [`documentation_target()`] finds.
    ///
    /// [`documentation_target()`]: crate::documentation_target()
    pub documentation: DocumentationLookup,
}

/// Describe the callee spanning `callee` in `file` and find its documentation
/// candidates. Returns the results of [`callee_description()`] and
/// [`documentation_target()`](crate::documentation_target()) from one name
/// resolution. Use this when both results are needed to avoid walking the
/// same lookup layers twice.
pub fn callee_help<'db>(db: &'db dyn Db, file: File, callee: TextRange) -> CalleeHelp<'db> {
    let Some(resolved) = resolve_name(db, file, callee) else {
        return CalleeHelp::default();
    };
    help_from_resolution(db, file, resolved)
}

/// How completion inserts a function for the argument at the cursor
/// ([`ResolvedCall::active_argument_insertion()`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InsertionPreference {
    /// Insert the function's name alone, rather than a call.
    pub prefers_bare_name: bool,
    /// The call is on the right of a `%>%`, and outstanding work in a package
    /// consulted to look it up ([`Package::is_pending()`]) can change the
    /// preference. Kept apart from [`ResolvedCall::packages()`], which are the
    /// callee's.
    pub pipe_pending: bool,
}

/// One enclosing call lookup for argument values, insertion preferences,
/// formals and their page.
pub struct ResolvedCall<'db> {
    pub(crate) site: CallSite,
    pub(crate) db: &'db dyn Db,
    pub(crate) file: File,
    pub(crate) resolved: Option<NameResolution<'db>>,
}

impl CallSite {
    pub fn resolve(self, db: &dyn Db, file: File) -> ResolvedCall<'_> {
        ResolvedCall {
            db,
            file,
            resolved: resolve_name(db, file, self.callee_range),
            site: self,
        }
    }
}

impl<'db> ResolvedCall<'db> {
    pub fn site(&self) -> &CallSite {
        &self.site
    }

    /// The installed packages the lookup consulted, as in
    /// [`CalleeLookup::packages`].
    pub fn packages(&self) -> &[Package] {
        self.resolved
            .as_ref()
            .map_or(&[], |resolved| &resolved.packages)
    }

    pub fn documentation(&self) -> DocumentationLookup {
        self.resolved
            .as_ref()
            .map(|resolved| lookup_resolution(self.db, self.file, resolved))
            .unwrap_or_default()
    }

    pub fn help(self) -> CalleeHelp<'db> {
        self.resolved
            .map(|resolved| help_from_resolution(self.db, self.file, resolved))
            .unwrap_or_default()
    }

    /// Whether completing a function for the argument at the cursor should
    /// insert its name alone, as `mean` in `lapply(xs, me|)`, rather than a
    /// call ([`Declaration::prefers_bare_name()`]). `call` and `offset` are the
    /// call and the cursor that [`Self::site()`] was read from.
    ///
    /// The call head must identify a single function with a declaration.
    /// In `xs |> lapply(me|)`, `me` matches as in `lapply(xs, me|)`. In
    /// `xs %>% lapply(me|)`, it matches as in `lapply(., me|)` only if Oak
    /// identifies magrittr's operator and every package consulted for that
    /// lookup has settled. Without a known pipe placement, there is no
    /// preference, even for an exact argument name.
    ///
    /// Completion needs a match that holds for every expansion R accepts.
    /// It doesn't use the formal recovered for signature help. If the call
    /// forwards `...`, only an exact argument name establishes the formal.
    ///
    /// In `xs %>% lapply(.|)`, completing `.` to `.foo` removes the
    /// placeholder, so magrittr calls `lapply(., .foo)`. Signature help
    /// matches the call as written, `lapply(.)`.
    ///
    /// The `%>%` is looked up only if some formal of the declaration prefers a
    /// bare name. Otherwise it can't change the answer.
    pub fn active_argument_insertion(&self, call: &RCall, offset: TextSize) -> InsertionPreference {
        let Some(declaration) = self.declaration() else {
            return InsertionPreference::default();
        };
        let signature = declaration.signature();
        if !(0..signature.formals().len()).any(|formal| declaration.prefers_bare_name(formal)) {
            return InsertionPreference::default();
        }
        let Some(written) = CallArguments::new(call) else {
            return InsertionPreference::default();
        };
        let stage = resolve_stage(self.db, self.file, call, Some(offset));
        let pipe = stage.as_ref().map_or(self.site.pipe, |stage| stage.pipe);
        InsertionPreference {
            prefers_bare_name: self
                .site
                .formal_in_every_expansion(signature, &written, pipe)
                .is_some_and(|formal| declaration.prefers_bare_name(formal)),
            pipe_pending: stage.is_some_and(|stage| stage.is_pending),
        }
    }

    /// The declaration of the callee, if the head type has a single function.
    pub(crate) fn declaration(&self) -> Option<&Arc<Declaration>> {
        let [function] = self.resolved.as_ref()?.functions.as_slice() else {
            return None;
        };
        function.declaration(self.db).as_ref()
    }

    /// The formal that [`CallSite::active_formal()`] matches to the argument
    /// at the cursor. `bound` must describe the same call as [`Self::site()`].
    /// Returns `None` for a recovered match or when `bound` omits the input
    /// of `%>%` or a native pipe that Oak can't place.
    ///
    /// Unlike [`Self::active_argument_insertion()`], this doesn't
    /// require the match to hold for every expansion of `...`. It counts
    /// each forwarded `...` as one argument, with its written name if any.
    pub(crate) fn matched_formal(&self, bound: &MatchedArguments) -> Option<usize> {
        if bound.has_unplaced_input() {
            return None;
        }
        match self.site.active_formal(bound.signature())? {
            ActiveFormal::Matched(index) => Some(index),
            ActiveFormal::Recovered(_) => None,
        }
    }
}

fn help_from_resolution<'db>(
    db: &'db dyn Db,
    file: File,
    resolved: NameResolution<'db>,
) -> CalleeHelp<'db> {
    let documentation = lookup_resolution(db, file, &resolved);
    CalleeHelp {
        callee: describe_resolution(db, resolved),
        documentation,
    }
}

fn describe_resolution<'db>(db: &'db dyn Db, resolved: NameResolution<'db>) -> CalleeLookup<'db> {
    let NameResolution {
        functions,
        definitions,
        declaring_package,
        packages,
        ..
    } = resolved;
    let description = FunctionId::agreed_formals(db, &functions).map(|formals| CalleeDescription {
        formals,
        package: match definitions.first() {
            Some(definition) => definition.file(db).package(db),
            None => declaring_package,
        },
        definitions,
    });

    CalleeLookup {
        description,
        packages,
    }
}
