//! How arguments match parameters, directly and through `...`.
//!
//! Given `relay <- function(...) h(weight = 3, ...)`, Oak matches the outer
//! call `relay(width = 10)` against the wrapper `relay()`. The wrapper takes
//! `width = 10` in its `...`, so Oak also matches `h(weight = 3, width = 10)`
//! against the receiver `h()`.
//!
//! [`CallLookup::resolve()`] follows one level of forwarding. If `h()`
//! passes its own `...` on, the lookup stops at `h()`.
//!
//! The answer distinguishes:
//!
//! - What was found: [`CallMatches::matches()`] and [`CallMatches::sites()`].
//! - What Oak couldn't resolve: [`CallMatches::unresolved()`] and
//!   [`ForwardingSite::unresolved()`].
//! - Whether R accepts a match: [`ArgumentMap::is_rejected()`].
//! - Whether the arguments have only one place to go:
//!   [`CallMatches::complete_route()`].
//! - What a new parameter or argument name would change:
//!   [`CallMatches::compare()`] for the callee and its receivers, or
//!   [`DirectMatch::after()`] for the callee alone.
//!
//! Oak matches arguments as a closure does. It skips functions whose
//! declaration specifies positional matching
//! ([`Declaration::matches_by_position()`]). For example, `return(wrong = 1)`
//! returns 1, and `return(...)` fails rather than expanding `...`.
//!
//! This misses other differences between primitives and closures. Oak treats
//! `quote(...)` as receiving the forwarded arguments, although R returns the
//! symbol `...` without expanding it.
//!
//! [`Declaration::matches_by_position()`]: oak_index::effects::Declaration::matches_by_position

use std::cell::OnceCell;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use aether_syntax::RCall;
use oak_db::Db;
use oak_db::DotsSite;
use oak_db::File;
use oak_db::FunctionId;
use oak_db::Scope;
use oak_index::replacement::replacement;
use oak_index::replacement::Replacement;
use oak_index::signature::expand_dots_where;
use oak_index::signature::match_every_expansion;
use oak_index::signature::match_supplied;
use oak_index::signature::ArgumentMap;
use oak_index::signature::ArgumentMatch;
use oak_index::signature::ArgumentSource;
use oak_index::signature::CallArguments;
use oak_index::signature::DotsDependentNames;
use oak_index::signature::DotsWrapper;
use oak_index::signature::MatchKind;
use oak_index::signature::Signature;
use oak_index::signature::SuppliedArgument;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::SemanticModel;
use crate::Type;

/// Resolves calls to their possible callees and forwarding sites.
///
/// Reuse one lookup for all the calls of a request, because it finds the calls
/// inside each function only once. It holds syntax nodes, so it must not
/// outlive the request.
pub struct CallLookup<'db> {
    db: &'db dyn Db,
    callees: RefCell<FxHashMap<FunctionId<'db>, Rc<Callee<'db>>>>,
}

/// A function and the calls that may splice its `...`. All outer calls
/// to the function share these sites.
struct Callee<'db> {
    function: FunctionId<'db>,
    sites: Vec<Rc<ForwardingSite<'db>>>,
    expansion: ExpansionSize,
}

/// A call inside a wrapper that may pass on the wrapper's `...`. R may never
/// run it, and its `...` may have another binding (see
/// [`Unresolved::DotsBinding`]).
pub struct ForwardingSite<'db> {
    wrapper: FunctionId<'db>,
    splice: DotsSite<'db>,
    head: CallHead<'db>,
    receivers: Vec<FunctionId<'db>>,
    /// `None` when Oak can't tell which arguments the call supplies.
    arguments: Option<CallArguments>,
    unresolved: Vec<Unresolved>,
}

/// Why the answer for a call may leave out a function or an argument. The
/// call is the outer one or that of a [`ForwardingSite`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unresolved {
    /// Oak can't identify exactly one source function from the head. Its type
    /// can be `Unknown`, a union or a shipped declaration. The functions that
    /// the type does identify are still followed.
    ///
    /// This is also the reason for a call that an assignment modifies.
    /// `h(x) <- v` calls `h<-` and not `h()`. `h(x)[1] <- v` calls both, and
    /// only `h()` is followed.
    Callee,
    /// Oak matches no arguments when it can't place a pipe input, as in any
    /// stage of `%>%` (see [`CallArguments::has_unplaced_input()`]).
    ///
    /// It also matches none when an assignment doesn't call the getter.
    /// In `h(x) <- v`, only `h<-` runs. In `h(...)[1] <- v`, the interpreter
    /// fails before either function runs, although compiled code can run both
    /// (see [`Replacement::Fails`]).
    ImplicitInput,
    /// An assignment may modify the call, as in `` `<-`(h(x), v) `` (see
    /// [`Replacement::Possible`]). Oak can't tell whether `h()` or `h<-` gets
    /// the written arguments, so none are matched.
    PossibleReplacement,
    /// Oak can't read all the written arguments, so none are matched.
    UnreadableArguments,
    /// The outer call passes on a `...` of its own. [`CallMatches::matches()`]
    /// keeps only the matches of written names that hold for every expansion
    /// (see [`match_every_expansion()`]). If Oak can't tell whether the wrapper
    /// passes an argument on, the receiver match omits it.
    /// [`CallComparison::with_open_dots()`] includes it as a possibility,
    /// unlike [`CallComparison::for_every_expansion()`]. Find References
    /// can still report its name.
    ForwardedDots,
    /// The `...` may not be the parameter of the wrapper (see
    /// [`DotsSite::is_bound`]), so the arguments aren't expanded.
    DotsBinding,
    /// Oak can't read all the parameters of a function that the call may run,
    /// so nothing is matched to this function.
    Signature,
    /// The estimate exceeds 1,048,576 match map entries or 16,777,216
    /// named argument and parameter pairs. Oak skips both views of the
    /// expanded matches. [`CallMatches::match_with_empty_dots()`] remains
    /// available.
    TooManyArguments,
}

/// The limit on [`MatchSize::entries`] for one set of matches of a call.
///
/// A short file can need gigabytes of match maps. Splicing 1,000 arguments
/// 1,000 times gives each receiver a million arguments. Even without arguments,
/// 1,000 calls to a function with 1,000 parameters need a million parameter
/// entries.
///
/// The estimate counts every outer argument at every splice, so it covers
/// either view, before or after a substitution that preserves the number
/// of parameters.
///
/// The limit applies to one set of matches. A request can retain several
/// sets, so the limit bounds neither its memory use nor its running time.
const MAX_ENTRIES: usize = 1 << 20;

/// The limit on [`MatchSize::pairs`] for one set of matches of a call.
///
/// [`MAX_ENTRIES`] isn't enough because each named argument may be compared
/// with every parameter. A million named arguments and 2,000 parameters are just
/// below that limit, but make two billion pairs, which take seconds.
///
/// This counts pairs, not comparisons. An unmatched name can go through the
/// parameters twice, and a request can match the same call several times.
const MAX_PAIRS: usize = 1 << 24;

/// An upper bound on the size of one set of matches for an outer call.
/// The counts saturate so repeated splices can't overflow them.
#[derive(Debug, Clone, Copy, Default)]
struct MatchSize {
    /// The entries of the [`ArgumentMap`]s. Each map has one for each argument
    /// and one for each parameter.
    entries: usize,
    /// The named arguments times the parameters, for each match.
    pairs: usize,
}

impl MatchSize {
    fn new(arguments: ArgumentCount, signature: &Signature) -> Self {
        let parameters = signature.formals().len();
        Self {
            entries: arguments.all.saturating_add(parameters),
            pairs: arguments.named.saturating_mul(parameters),
        }
    }

    fn sum(sizes: impl Iterator<Item = Self>) -> Self {
        sizes.fold(Self::default(), |total, size| Self {
            entries: total.entries.saturating_add(size.entries),
            pairs: total.pairs.saturating_add(size.pairs),
        })
    }

    fn fits(self) -> bool {
        self.entries <= MAX_ENTRIES && self.pairs <= MAX_PAIRS
    }
}

/// An upper bound on the size of the receiver matches. Entries grow
/// linearly with the number of outer arguments, and pairs with the
/// number of named outer arguments. Oak can therefore sum the sites
/// once per wrapper and reuse the sum for every call.
#[derive(Debug, Clone, Copy, Default)]
struct ExpansionSize {
    /// The size without outer arguments.
    written: MatchSize,
    /// What each outer argument adds to [`MatchSize::entries`].
    entries_per_argument: usize,
    /// What each named outer argument adds to [`MatchSize::pairs`].
    pairs_per_name: usize,
}

impl ExpansionSize {
    fn sum(sizes: impl Iterator<Item = Self>) -> Self {
        sizes.fold(Self::default(), |total, size| Self {
            written: MatchSize::sum([total.written, size.written].into_iter()),
            entries_per_argument: total
                .entries_per_argument
                .saturating_add(size.entries_per_argument),
            pairs_per_name: total.pairs_per_name.saturating_add(size.pairs_per_name),
        })
    }

    fn with(self, outer: ArgumentCount) -> MatchSize {
        let added = MatchSize {
            entries: self.entries_per_argument.saturating_mul(outer.all),
            pairs: self.pairs_per_name.saturating_mul(outer.named),
        };
        MatchSize::sum([self.written, added].into_iter())
    }
}

#[derive(Debug, Clone, Copy)]
struct ArgumentCount {
    all: usize,
    named: usize,
}

impl ArgumentCount {
    fn new(supplied: &[SuppliedArgument<'_>]) -> Self {
        let is_named =
            |argument: &&SuppliedArgument<'_>| matches!(argument, SuppliedArgument::Named { .. });
        Self {
            all: supplied.len(),
            named: supplied.iter().filter(is_named).count(),
        }
    }
}

/// The possible callees of one call, their forwarding sites and the argument
/// matches Oak can establish. See [`CallLookup::resolve()`].
pub struct CallMatches<'db> {
    db: &'db dyn Db,
    file: File,
    call: RCall,
    head: CallHead<'db>,
    /// `None` when Oak can't tell which arguments the call supplies.
    arguments: Option<CallArguments>,
    /// See [`CallFacts::possible_arguments`].
    possible_arguments: Option<CallArguments>,
    callees: Vec<Rc<Callee<'db>>>,
    unresolved: Vec<Unresolved>,
    /// Callers can inspect the head and forwarding sites without computing
    /// the argument matches.
    matches: OnceCell<Vec<CalleeMatch<'db>>>,
    /// Only [`CallComparison::with_open_dots()`] exposes these matches.
    /// They can rule out an edit but can't justify one.
    open_matches: OnceCell<Vec<CalleeMatch<'db>>>,
}

/// How to account for the outer call's `...` when matching a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DotsView {
    /// Keep only what holds whatever the `...` contains.
    EveryExpansion,
    /// Give a receiver every argument that it may get, and match them as if the
    /// `...` added nothing.
    Open,
}

impl DotsView {
    fn passes_on(self, matched: ArgumentMatch) -> bool {
        match self {
            Self::EveryExpansion => matched == ArgumentMatch::Dots,
            Self::Open => matched.may_be_dots(),
        }
    }

    fn match_receiver(
        self,
        signature: &Signature,
        supplied: &[SuppliedArgument<'_>],
    ) -> ArgumentMap {
        match self {
            Self::EveryExpansion => match_every_expansion(signature, supplied),
            Self::Open => match_supplied(signature, supplied),
        }
    }
}

/// How the outer call's arguments match one possible callee and its receivers.
pub struct CalleeMatch<'db> {
    pub callee: FunctionId<'db>,
    /// Indexed in the order R supplies the arguments of the outer call. In
    /// `x |> relay(y)`, `x` is at index 0 and `y` at index 1.
    pub arguments: ArgumentMap,
    /// In source order of the sites. Empty if the callee rejects the outer
    /// call, because no site then runs. A receiver that rejects its arguments
    /// is included.
    pub receivers: Vec<ReceiverMatch<'db>>,
    facts: Rc<Callee<'db>>,
}

/// The expanded arguments of one site matched to one function it may run.
///
/// [`CallComparison::with_open_dots()`] includes every argument the wrapper
/// might forward, even if no expansion of `...` forwards them all together.
/// [`CallMatches::matches()`] and [`CallComparison::for_every_expansion()`]
/// keep only matches that hold for every expansion R accepts.
pub struct ReceiverMatch<'db> {
    pub site: Rc<ForwardingSite<'db>>,
    pub receiver: FunctionId<'db>,
    /// Indexed by position in the expanded list, which isn't a position in
    /// the arguments of either call. See [`Self::sources`].
    pub arguments: ArgumentMap,
    /// Where each expanded argument comes from. The receivers of one site share
    /// this list.
    pub sources: Rc<[ArgumentSource]>,
}

/// An argument name written in the outer call and a parameter it may select.
/// See [`CallMatches::possible_names()`] and
/// [`CallMatches::proven_names()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NameMatch<'db> {
    /// The index of the named argument in [`CallMatches::arguments()`].
    pub(crate) argument: usize,
    /// The callee, or the receiver at one of its sites.
    pub(crate) function: FunctionId<'db>,
    /// The index of the parameter in the signature of `function`.
    pub(crate) slot: usize,
    /// Never [`MatchKind::Positional`].
    pub(crate) kind: MatchKind,
}

/// How the outer call matches one possible callee if the call's own `...` is
/// empty. See [`CallMatches::match_with_empty_dots()`].
pub struct DirectMatch<'a, 'db> {
    db: &'db dyn Db,
    callee: FunctionId<'db>,
    supplied: Vec<SuppliedArgument<'a>>,
    /// Indexed like [`CalleeMatch::arguments`]. R can reject this match.
    pub arguments: ArgumentMap,
}

/// A change to the argument names of the outer call, to one function's
/// signature, or to both, for [`CallMatches::compare()`] and
/// [`DirectMatch::after()`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Substitution<'a, 'db> {
    /// The new names of named arguments, by index in the arguments that R
    /// supplies to the outer call ([`CallMatches::arguments()`]). An index of
    /// any other argument has no effect.
    ///
    /// These names, and those in `signature`, are as R reads them. A backslash
    /// in one is a character of the name, not an escape.
    pub names: &'a [(usize, &'a str)],
    /// Replaces the function's signature wherever the function is called, by
    /// the outer call or as a receiver. It must keep the number and order of the
    /// parameters. It has no effect if Oak can't read the function's original
    /// signature ([`Unresolved::Signature`]).
    pub signature: Option<(FunctionId<'db>, &'a Signature)>,
}

/// The matches before and after a change from [`CallMatches::compare()`].
///
/// When the outer call forwards `...`, its contents can change which
/// parameters receive the written arguments.
///
/// - [`Self::for_every_expansion()`] compares the matches Oak can establish
///   for every expansion.
/// - [`Self::with_open_dots()`] compares receiver matches including every
///   argument the wrapper might pass on, as if `...` added nothing else. It can
///   show a possible change even when R rejects every expansion.
///
/// Without a forwarded `...`, both methods give the same matches if the
/// wrapper's signature is complete before and after the change.
#[derive(Clone, Copy)]
pub struct CallComparison<'a, 'db> {
    call: &'a CallMatches<'db>,
    change: Substitution<'a, 'db>,
}

/// The matches with one callee and its receivers before and after a change.
/// The callee can reject either call.
///
/// Only the receiver matches depend on the view. [`CalleeMatch::arguments`]
/// always records what holds for every expansion.
pub struct CalleeComparison<'a, 'db> {
    view: DotsView,
    pub before: &'a CalleeMatch<'db>,
    pub after: CalleeMatch<'db>,
}

/// The matches at one forwarding site with one receiver before and after
/// a change. At least one match exists.
#[derive(Clone, Copy)]
pub struct ReceiverComparison<'a, 'db> {
    pub site: &'a ForwardingSite<'db>,
    pub receiver: FunctionId<'db>,
    /// `None` if the wrapper rejects the original outer call.
    pub before: Option<&'a ReceiverMatch<'db>>,
    /// `None` if the wrapper rejects the outer call after the change.
    pub after: Option<&'a ReceiverMatch<'db>>,
    /// How the wrapper matches the outer call after the change.
    wrapper_after: &'a ArgumentMap,
    view: DotsView,
}

/// One argument of the outer call or of a site before and after a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComparedArgument {
    pub source: ArgumentSource,
    /// `None` if the argument is absent from the site's match in this view.
    /// The view for every expansion also omits arguments whose forwarding
    /// is uncertain.
    pub before: Option<ArgumentMatch>,
    /// Like `before`, after the change.
    pub after: Option<ArgumentMatch>,
}

/// Proof that every argument that the outer call passes through `...` goes to
/// one call of one known function. Only [`CallMatches::complete_route()`]
/// makes one.
///
/// This doesn't cover a function that reads the frame of its caller by
/// reflection. A receiver can run `eval(quote(list(...)), parent.frame())` and
/// see the arguments, with their names, that the wrapper received.
///
/// The route describes where the arguments go, not what the receiver does with
/// them. For example, the receiver may call `UseMethod()`.
#[derive(Clone, Copy)]
pub struct CompleteRoute<'a, 'db> {
    wrapper: FunctionId<'db>,
    receiver: FunctionId<'db>,
    site: &'a ForwardingSite<'db>,
}

impl<'db> CallLookup<'db> {
    pub fn new(db: &'db dyn Db) -> Self {
        Self {
            db,
            callees: RefCell::default(),
        }
    }

    /// Resolve the functions that `call` may run and the calls to which they
    /// pass their `...`. Pass `scope` and `call` as
    /// [`File::analyzed_calls()`](oak_db::File::analyzed_calls) pairs them.
    ///
    /// [`CallMatches`] matches arguments on demand.
    pub fn resolve(&self, scope: Scope<'db>, call: &RCall) -> CallMatches<'db> {
        let head = head_type(self.db, scope, call);
        self.resolve_head(scope.file(self.db), call, head)
    }

    /// Like [`Self::resolve()`], but returns `None` unless the call head's
    /// type is exactly one source function. Otherwise,
    /// [`CallMatches::proven_names()`] returns no matches.
    ///
    /// Rejecting unions here avoids a potentially quadratic search for
    /// duplicates in [`candidates()`] at every call to a name with many
    /// possible definitions.
    pub(crate) fn resolve_single(
        &self,
        scope: Scope<'db>,
        call: &RCall,
    ) -> Option<CallMatches<'db>> {
        let head = head_type(self.db, scope, call);
        single_source_function(self.db, head)?;
        Some(self.resolve_head(scope.file(self.db), call, head))
    }

    fn resolve_head(&self, file: File, call: &RCall, head: Type<'db>) -> CallMatches<'db> {
        let CallFacts {
            head,
            callees,
            arguments,
            possible_arguments,
            mut unresolved,
        } = CallFacts::new(self.db, call, head);
        if arguments.as_ref().is_some_and(|arguments| {
            arguments
                .supplied()
                .contains(&SuppliedArgument::ForwardedDots)
        }) {
            unresolved.push(Unresolved::ForwardedDots);
        }
        let callees: Vec<_> = callees
            .into_iter()
            .map(|function| self.callee(function))
            .collect();
        if let Some(arguments) = &arguments {
            let outer = ArgumentCount::new(&arguments.supplied());
            let sizes = callees
                .iter()
                .map(|callee| callee.match_size(self.db, outer));
            if !MatchSize::sum(sizes).fits() {
                unresolved.push(Unresolved::TooManyArguments);
            }
        }
        CallMatches {
            db: self.db,
            file,
            call: call.clone(),
            head,
            arguments,
            possible_arguments,
            callees,
            unresolved,
            matches: OnceCell::new(),
            open_matches: OnceCell::new(),
        }
    }

    fn callee(&self, function: FunctionId<'db>) -> Rc<Callee<'db>> {
        if let Some(callee) = self.callees.borrow().get(&function) {
            return Rc::clone(callee);
        }
        let callee = Rc::new(Callee::new(self.db, function));
        self.callees
            .borrow_mut()
            .insert(function, Rc::clone(&callee));
        callee
    }
}

impl<'db> Callee<'db> {
    fn new(db: &'db dyn Db, function: FunctionId<'db>) -> Self {
        // The body of a shipped declaration describes the function in the
        // declaration language. R doesn't run the calls in it.
        let sites = match function.is_shipped(db) {
            true => Vec::new(),
            false => function.dots_sites(db),
        };
        let sites: Vec<_> = sites
            .into_iter()
            .map(|site| Rc::new(ForwardingSite::new(db, function, site)))
            .collect();
        let expansion = ExpansionSize::sum(sites.iter().map(|site| site.expansion_size(db)));
        Self {
            function,
            sites,
            expansion,
        }
    }

    /// Whether `function` is this callee or a possible receiver at one of
    /// its forwarding sites. This check neither matches arguments nor
    /// requires the call head to identify the function directly (see
    /// [`CallHead::identifies()`]).
    fn may_run(&self, function: FunctionId<'db>) -> bool {
        self.function == function ||
            self.sites
                .iter()
                .any(|site| site.receivers.contains(&function))
    }

    /// An upper bound on the size of all the matches in one [`CalleeMatch`].
    fn match_size(&self, db: &'db dyn Db, outer: ArgumentCount) -> MatchSize {
        let own = MatchSize::new(outer, self.function.signature(db));
        MatchSize::sum([own, self.expansion.with(outer)].into_iter())
    }
}

impl<'db> ForwardingSite<'db> {
    fn new(db: &'db dyn Db, wrapper: FunctionId<'db>, splice: DotsSite<'db>) -> Self {
        let CallFacts {
            head,
            callees,
            mut arguments,
            mut unresolved,
            ..
        } = CallFacts::new(db, &splice.call, head_type(db, splice.scope, &splice.call));
        if !splice.is_bound {
            arguments = None;
            unresolved.push(Unresolved::DotsBinding);
        }
        Self {
            wrapper,
            splice,
            head,
            receivers: callees,
            arguments,
            unresolved,
        }
    }

    /// This call's part of [`Callee::match_size()`]. Count every argument
    /// of the call, including each `...`, and assume that each splice also
    /// supplies all the outer arguments.
    fn expansion_size(&self, db: &'db dyn Db) -> ExpansionSize {
        let Some(written) = &self.arguments else {
            return ExpansionSize::default();
        };
        let supplied = written.supplied();
        let written = ArgumentCount::new(&supplied);
        let splices = supplied
            .iter()
            .filter(|argument| **argument == SuppliedArgument::ForwardedDots)
            .count();
        ExpansionSize::sum(self.receivers.iter().map(|receiver| {
            let signature = receiver.signature(db);
            ExpansionSize {
                written: MatchSize::new(written, signature),
                entries_per_argument: splices,
                pairs_per_name: splices.saturating_mul(signature.formals().len()),
            }
        }))
    }

    /// The function whose `...` this call may pass on.
    pub fn wrapper(&self) -> FunctionId<'db> {
        self.wrapper
    }

    pub fn call(&self) -> &RCall {
        &self.splice.call
    }

    /// The scope that looks up the head of [`Self::call()`].
    pub fn scope(&self) -> Scope<'db> {
        self.splice.scope
    }

    /// The functions that the call may run, whether or not its arguments could
    /// be matched. A shipped declaration comes with the source functions it
    /// may stand for. Empty when Oak identifies none.
    pub fn receivers(&self) -> &[FunctionId<'db>] {
        &self.receivers
    }

    fn matched_receivers<'a>(
        &'a self,
        db: &'db dyn Db,
    ) -> impl Iterator<Item = FunctionId<'db>> + use<'a, 'db> {
        self.receivers
            .iter()
            .copied()
            .filter(|_| self.arguments.is_some())
            .filter(move |receiver| receiver.signature(db).is_readable())
    }

    pub fn unresolved(&self) -> &[Unresolved] {
        &self.unresolved
    }

    /// The arguments that [`ArgumentSource::Receiver`] indexes. `None` when Oak
    /// can't tell which ones the call supplies.
    pub fn arguments(&self) -> Option<&CallArguments> {
        self.arguments.as_ref()
    }
}

impl<'db> CallMatches<'db> {
    /// The type of the written call head. In `h(x) <- v`, this is the type
    /// of `h`, although the assignment calls `h<-()`.
    pub fn head(&self) -> Type<'db> {
        self.head.ty
    }

    /// The arguments that [`ArgumentSource::Outer`] indexes, even if there are
    /// too many to match. `None` when Oak can't tell which ones the call
    /// supplies.
    ///
    /// These can differ from [`CallArguments::new()`]. The getter in
    /// `relay(width = x)[1] <- v` gets a positional argument.
    pub fn arguments(&self) -> Option<&CallArguments> {
        self.arguments.as_ref()
    }

    /// What Oak couldn't resolve at the outer call itself. Each site has its
    /// own list.
    pub fn unresolved(&self) -> &[Unresolved] {
        &self.unresolved
    }

    /// The calls that may receive the arguments, including those without a known
    /// receiver.
    ///
    /// Other uses of `...`, such as `x[...]`, aren't sites (see
    /// [`FunctionId::dots_sites()`]). So one site with one receiver doesn't
    /// prove that the arguments have no other destination. Use
    /// [`Self::complete_route()`] for that.
    pub fn sites(&self) -> impl Iterator<Item = &ForwardingSite<'db>> {
        self.callees
            .iter()
            .flat_map(|callee| &callee.sites)
            .map(Rc::as_ref)
    }

    /// How the arguments of the outer call match each function that it may run,
    /// and the receivers of that function.
    ///
    /// If the calls run these functions, R matches the arguments this way. A
    /// match that R rejects is included (see [`ArgumentMap::is_rejected()`]).
    /// A match that would need a guess is left out or is
    /// [`ArgumentMatch::Unknown`](oak_index::signature::ArgumentMatch::Unknown).
    /// See [`Self::unresolved()`] for the reasons at the outer call and
    /// [`ForwardingSite::unresolved()`] for those at a site.
    pub fn matches(&self) -> &[CalleeMatch<'db>] {
        self.matches_in(DotsView::EveryExpansion)
    }

    /// The argument names written in the outer call that may select one of
    /// `parameters`, directly or through one wrapper. Each parameter is
    /// identified by its function and its index in the signature.
    ///
    /// Oak matches each possible function independently, both at the outer
    /// call and at each forwarding site. In `f <- if (flag) a else b; f(w = 10)`,
    /// `w` can select `width` in `a()` and `weight` in `b()`. If `b()`
    /// rejects the call, the match in `a()` still counts.
    ///
    /// The call head's type must contain the source function itself, not
    /// just a shipped declaration that may stand for it. Oak excludes calls
    /// that an assignment modifies and matches that R is known to reject.
    ///
    /// If the outer call forwards `...`, Oak also counts matches that depend
    /// on its contents. With parameters `width` and `weight`, the `w` in
    /// `h(w = 10, ...)` may select either. [`DotsDependentNames`] checks necessary
    /// conditions only, so a name can count even if no expansion works.
    /// Oak doesn't inspect the callers that supply the outer `...`.
    ///
    /// A possible match doesn't establish that the call runs or that the
    /// name can be changed. A new name could be ambiguous or match a
    /// parameter of the wrapper instead.
    ///
    /// In `relay <- function(...) h(w = 10, ...)`, `w` belongs to the call
    /// to `h()`, not to any call to `relay()`. Resolve `h(w = 10, ...)`
    /// as the outer call to find what `w` may select.
    ///
    /// Oak skips argument matching if none of the requested functions is a
    /// possible callee or receiver. For example, `h(1, width = 2)[1] <- 3`
    /// can pass this check for `h()` but contributes no names because the
    /// assignment modifies the call.
    ///
    /// If the check succeeds, Oak may match each call to a wrapper at every
    /// forwarding site, even if only one site can run a requested function.
    /// Part of the cost of a search is thus proportional to the number of calls
    /// times the number of sites.
    /// Even a failed check can scan every forwarding site of a wrapper.
    /// If a match needs an exact name from the outer `...`, Oak may also
    /// scan the name uses in the call's scope and collect the parameter
    /// names of the function that supplies `...`. Repeating these scans
    /// for many calls in one function can make the search quadratic in
    /// the size of that function.
    pub(crate) fn possible_names(
        &self,
        parameters: &[(FunctionId<'db>, usize)],
    ) -> Vec<NameMatch<'db>> {
        let is_reached = parameters
            .iter()
            .any(|(function, _)| self.callees.iter().any(|callee| callee.may_run(*function)));
        match is_reached {
            true => self.possible_names_without_reachability_check(parameters),
            false => Vec::new(),
        }
    }

    /// Like [`Self::possible_names()`], but without the preliminary check
    /// for a possible callee or receiver.
    pub(crate) fn possible_names_without_reachability_check(
        &self,
        parameters: &[(FunctionId<'db>, usize)],
    ) -> Vec<NameMatch<'db>> {
        let mut names = self.names_in_every_expansion();
        names.retain(|name| parameters.contains(&(name.function, name.slot)));
        names.extend(self.names_that_depend_on_dots(parameters));
        names
    }

    /// The argument names whose matches Oak can prove. The outer call must
    /// identify exactly one source function. Each match must hold for every
    /// expansion of the outer `...` that R accepts.
    ///
    /// For a forwarded name, [`Self::complete_route()`] must establish that
    /// the wrapper's whole body is a call to one known receiver. Finding a
    /// call that uses `...` isn't enough.
    ///
    /// - In `function(..., flag) if (flag) h(...) else k(...)`, `flag`
    ///   determines which function gets the argument.
    /// - In `function(...) function(x = h(...), ...) x` and
    ///   ``function(...) function(`\x2e..`) h(...)``, R reads the inner
    ///   `...`, but [`FunctionId::dots_sites()`] attributes the call to
    ///   `h()` to the outer function. The index binds parameters in order
    ///   and doesn't decode escapes in backticks.
    ///
    /// A name that matches the wrapper's own parameter doesn't depend on
    /// what the wrapper does with `...`.
    pub(crate) fn proven_names(&self) -> Vec<NameMatch<'db>> {
        // On a complete route, each call has one known target and R
        // accepts both matches.
        match self.complete_route() {
            Some(_) => self.names_in_every_expansion(),
            None => self.proven_direct_names(),
        }
    }

    /// The partial matches among [`Self::proven_names()`]. Unless a forwarded
    /// name is a strict prefix of a receiver parameter, Oak can skip matching
    /// the arguments in the wrapper's body for this call.
    pub(crate) fn proven_partial_names(&self) -> Vec<NameMatch<'db>> {
        let Some((callee, arguments)) = self.proven_direct_match() else {
            return Vec::new();
        };
        let mut names = match self.may_forward_abbreviation(&arguments) {
            true => self.proven_names(),
            false => NameMatch::direct(callee, &arguments).collect(),
        };
        names.retain(|name| name.kind == MatchKind::Partial);
        names
    }

    /// Whether this call forwards a strict prefix of a receiver parameter.
    /// `outer` is the wrapper's own match.
    ///
    /// A prefix alone doesn't prove a partial match. For example, R requires
    /// the full name of a parameter after `...`.
    fn may_forward_abbreviation(&self, outer: &ArgumentMap) -> bool {
        let (Some(site), Some(supplied)) = (self.only_site(), self.supplied_to_match()) else {
            return false;
        };
        let abbreviates = |name: &str| {
            let receivers = site.receivers.iter();
            let mut formals = receivers.flat_map(|receiver| receiver.signature(self.db).formals());
            formals.any(|formal| formal.name() != name && formal.name().starts_with(name))
        };
        let mut arguments = supplied.iter().zip(outer.arguments());
        arguments.any(|(argument, matched)| {
            *matched == ArgumentMatch::Dots &&
                matches!(argument, SuppliedArgument::Named { name, .. } if abbreviates(name))
        })
    }

    /// Without a complete route, no receiver match can prove a name.
    /// Using [`Self::matches()`] here could expand `...` at every site
    /// for each call to the wrapper.
    fn proven_direct_names(&self) -> Vec<NameMatch<'db>> {
        let Some((callee, arguments)) = self.proven_direct_match() else {
            return Vec::new();
        };
        NameMatch::direct(callee, &arguments).collect()
    }

    /// The outer call's single source function and the matches that hold
    /// for every expansion of `...` that R accepts. Returns `None` if Oak
    /// can't establish the match or knows that R rejects it.
    fn proven_direct_match(&self) -> Option<(FunctionId<'db>, ArgumentMap)> {
        let callee = self.identified_callee()?;
        let signature = self.readable_signature(callee)?;
        let arguments = match_every_expansion(signature, &self.supplied_to_match()?);
        (!arguments.is_rejected()).then_some((callee, arguments))
    }

    /// The single source function identified by the call head, unless an
    /// assignment modifies the call.
    fn identified_callee(&self) -> Option<FunctionId<'db>> {
        let callee = single_source_function(self.db, self.head.ty)?;
        self.head.identifies(self.db, callee).then_some(callee)
    }

    /// For each callee or receiver that its call head identifies, the name
    /// matches that hold for every expansion of the outer `...` that R accepts.
    fn names_in_every_expansion(&self) -> Vec<NameMatch<'db>> {
        let mut names = Vec::new();
        for outer in self.identified_matches() {
            if outer.arguments.is_rejected() {
                continue;
            }
            names.extend(NameMatch::direct(outer.callee, &outer.arguments));
            for inner in &outer.receivers {
                let is_identified = inner.site.head.identifies(self.db, inner.receiver);
                if !is_identified || inner.arguments.is_rejected() {
                    continue;
                }
                names.extend(inner.matched_sources().filter_map(
                    |(source, matched)| match source {
                        ArgumentSource::Outer(argument) => {
                            NameMatch::new(argument, inner.receiver, matched)
                        },
                        ArgumentSource::Receiver(_) => None,
                    },
                ));
            }
        }
        names
    }

    /// Possible matches that depend on the outer `...` and so aren't in
    /// [`Self::names_in_every_expansion()`]. [`DotsDependentNames`] checks
    /// only necessary conditions, so a match can count even if R rejects
    /// every expansion.
    fn names_that_depend_on_dots(
        &self,
        parameters: &[(FunctionId<'db>, usize)],
    ) -> Vec<NameMatch<'db>> {
        let Some(arguments) = &self.arguments else {
            return Vec::new();
        };
        let supplied = arguments.supplied();
        if !supplied.contains(&SuppliedArgument::ForwardedDots) {
            return Vec::new();
        }
        let is_named = |(function, slot): &(FunctionId<'db>, usize)| {
            let Some(parameter) = function.signature(self.db).formals().get(*slot) else {
                return false;
            };
            supplied.iter().any(|argument| {
                matches!(argument, SuppliedArgument::Named { name, .. } if parameter.name().starts_with(name))
            })
        };
        let parameters: Vec<_> = parameters.iter().copied().filter(is_named).collect();
        if parameters.is_empty() {
            return Vec::new();
        }
        let slots = |function: FunctionId<'db>| -> BTreeSet<usize> {
            let of_function = parameters.iter().filter(|(owner, _)| *owner == function);
            of_function.map(|(_, slot)| *slot).collect()
        };
        // Only matches that require an exact name from `...` need the
        // lookup of its owner.
        let owned = OnceCell::new();
        let may_contain = |name: &str| {
            !owned
                .get_or_init(|| self.names_of_dots_owner())
                .contains(name)
        };

        let mut names = Vec::new();
        let mut add = |dependent: &DotsDependentNames<'_, '_>, function: FunctionId<'db>| {
            let signature = function.signature(self.db);
            names.extend(slots(function).into_iter().filter_map(|slot| {
                let (argument, kind) = dependent.possible_match_for(signature, slot)?;
                Some(NameMatch {
                    argument,
                    function,
                    slot,
                    kind,
                })
            }));
        };
        let direct = DotsDependentNames::of_outer_call(&supplied, &may_contain);
        for outer in self.identified_matches() {
            add(&direct, outer.callee);
            let reached: Vec<_> = outer
                .receivers
                .iter()
                .filter(|inner| !slots(inner.receiver).is_empty())
                .filter(|inner| {
                    let head = inner.site.head;
                    head.identifies(self.db, inner.receiver)
                })
                .collect();
            if reached.is_empty() {
                continue;
            }
            let signature = outer.callee.signature(self.db);
            let Some(wrapper) = DotsWrapper::new(signature, &supplied, &may_contain) else {
                continue;
            };
            for inner in reached {
                if let Some(written) = &inner.site.arguments {
                    add(&wrapper.names_at(&written.supplied()), inner.receiver);
                }
            }
        }
        names
    }

    /// The parameter names of the function that supplies the outer `...`.
    /// In `function(weight, ...) h(w = 10, ...)`, an exact `weight` stays
    /// with the enclosing function, so it can't disambiguate `w` in `h()`.
    /// Returns an empty set if Oak can't identify the function.
    fn names_of_dots_owner(&self) -> FxHashSet<&'db str> {
        let Some(owner) = self.file.dots_owner(self.db, &self.call) else {
            return FxHashSet::default();
        };
        let formals = owner.signature(self.db).formals().iter();
        formals.map(|formal| formal.name()).collect()
    }

    /// Includes matches that R rejects.
    fn identified_matches(&self) -> impl Iterator<Item = &CalleeMatch<'db>> {
        let matches = self.matches().iter();
        matches.filter(|outer| self.head.identifies(self.db, outer.callee))
    }

    fn matches_in(&self, view: DotsView) -> &[CalleeMatch<'db>] {
        let matches = match view {
            DotsView::EveryExpansion => &self.matches,
            DotsView::Open => &self.open_matches,
        };
        matches.get_or_init(|| {
            let Some(outer) = self.supplied_to_match() else {
                return Vec::new();
            };
            let change = Substitution::default();
            self.callees
                .iter()
                .filter(|callee| callee.function.signature(self.db).is_readable())
                .map(|callee| CalleeMatch::new(self.db, callee, &outer, change, view))
                .collect()
        })
    }

    /// The outer arguments, if Oak can determine them and the expanded
    /// matches fit the size limits. The limits apply even when matching
    /// only the callee, so that every proven name is also a possible one.
    fn supplied_to_match(&self) -> Option<Vec<SuppliedArgument<'_>>> {
        if self.unresolved.contains(&Unresolved::TooManyArguments) {
            return None;
        }
        Some(self.arguments.as_ref()?.supplied())
    }

    /// How the call matches `function` if the call's own `...` is empty. `None`
    /// if the call can't run `function`, or if Oak can't read the signature or
    /// tell which arguments the call supplies.
    ///
    /// An empty `...` determines where each argument goes, but
    /// [`ArgumentMap::is_rejected()`] allows for what `...` could settle. In
    /// `h(w = 1, ...)`, `w` can abbreviate both `width` and `weight`. R rejects
    /// the call if `...` is empty, but not if it supplies `weight`, so this
    /// match isn't rejected.
    ///
    /// This match doesn't expand arguments at forwarding sites, so
    /// [`Unresolved::TooManyArguments`] doesn't prevent it.
    pub fn match_with_empty_dots(&self, function: FunctionId<'db>) -> Option<DirectMatch<'_, 'db>> {
        let supplied = self.arguments.as_ref()?.supplied();
        let arguments = match_supplied(self.readable_signature(function)?, &supplied);
        Some(DirectMatch {
            db: self.db,
            callee: function,
            supplied,
            arguments,
        })
    }

    /// With [`Unresolved::PossibleReplacement`], the arguments that
    /// [`Self::possible_match()`] indexes. [`Self::arguments()`] returns
    /// `None` because `h<-()` may receive them instead of `h()`.
    ///
    /// Returns `None` for other calls or when Oak can't determine which
    /// arguments the call supplies.
    pub fn possible_arguments(&self) -> Option<&CallArguments> {
        self.possible_arguments.as_ref()
    }

    /// For [`Unresolved::PossibleReplacement`], how the written arguments
    /// would match `function` in an ordinary call.
    ///
    /// Returns `None` for other calls, if `function` isn't a candidate, or
    /// if Oak can't read the signature or determine the supplied arguments.
    pub fn possible_match(&self, function: FunctionId<'db>) -> Option<ArgumentMap> {
        let supplied = self.possible_arguments()?.supplied();
        let signature = self.readable_signature(function)?;
        Some(match_every_expansion(signature, &supplied))
    }

    /// The signature of `function` if the call may run it and Oak can read it.
    fn readable_signature(&self, function: FunctionId<'db>) -> Option<&'db Signature> {
        let is_callee = self
            .callees
            .iter()
            .any(|callee| callee.function == function);
        let signature = function.signature(self.db);
        (is_callee && signature.is_readable()).then_some(signature)
    }

    /// Compare the matches of this call with those after `change`.
    pub fn compare<'a>(&'a self, change: Substitution<'a, 'db>) -> CallComparison<'a, 'db> {
        CallComparison { call: self, change }
    }

    /// Whether spelling out an abbreviation from [`Self::proven_names()`]
    /// leaves every argument matched to the same parameter.
    pub(crate) fn full_name_keeps_matches(&self, name: &NameMatch<'db>) -> bool {
        let signature = name.function.signature(self.db);
        let Some(parameter) = signature.formals().get(name.slot) else {
            return false;
        };
        let names = [(name.argument, parameter.name())];
        let change = Substitution {
            names: &names,
            signature: None,
        };
        // A complete route excludes calls from the wrapper to itself.
        // A match with the wrapper must therefore be direct.
        match self.identified_callee() {
            Some(callee) if callee == name.function => {
                self.keeps_direct_matches(name.argument, signature, change)
            },
            Some(_) => self.compare(change).keeps_forwarded_matches(name.argument),
            None => false,
        }
    }

    /// The callee takes this argument itself. If its partial match becomes
    /// exact and every other match stays the same, `...` is unchanged.
    /// There's no need to expand `...` at each forwarding site.
    fn keeps_direct_matches(
        &self,
        argument: usize,
        signature: &Signature,
        change: Substitution<'_, 'db>,
    ) -> bool {
        let Some(outer) = self.supplied_to_match() else {
            return false;
        };
        let before = match_every_expansion(signature, &outer);
        let after = match_every_expansion(signature, &change.rename(outer));
        after == before.with_exact_match(argument)
    }

    /// The route of the arguments when Oak can show there is no other one.
    ///
    /// The type of each head must be exactly one source function, and the
    /// wrapper's body must consist of the call to the receiver, possibly
    /// written as a native pipe (see [`DotsSite::is_whole_function`]).
    /// Oak must have resolved everything at
    /// both calls, the receiver can't be the wrapper itself, and R must accept
    /// both matches.
    pub fn complete_route(&self) -> Option<CompleteRoute<'_, 'db>> {
        // Rule out a wrapper with several sites before `matches()` expands the
        // arguments at each of them.
        let site = self.only_site()?;
        // Empty if the wrapper rejects the outer call.
        let [inner] = self.matches().first()?.receivers.as_slice() else {
            return None;
        };
        (!inner.arguments.is_rejected()).then_some(CompleteRoute {
            wrapper: site.wrapper,
            receiver: inner.receiver,
            site,
        })
    }

    /// Checks the requirements of [`Self::complete_route()`] that don't
    /// depend on argument matching.
    fn only_site(&self) -> Option<&ForwardingSite<'db>> {
        let [wrapper] = self.callees.as_slice() else {
            return None;
        };
        let [site] = wrapper.sites.as_slice() else {
            return None;
        };
        let [receiver] = site.receivers.as_slice() else {
            return None;
        };
        let resolved = self.unresolved.is_empty() && site.unresolved.is_empty();
        let is_only = resolved && site.splice.is_whole_function && *receiver != wrapper.function;
        is_only.then_some(site)
    }
}

impl<'a, 'db> Substitution<'a, 'db> {
    fn signature_of(&self, db: &'db dyn Db, function: FunctionId<'db>) -> &'a Signature
    where
        'db: 'a,
    {
        match self.signature {
            Some((changed, signature)) if changed == function => signature,
            _ => function.signature(db),
        }
    }

    fn rename(&self, mut supplied: Vec<SuppliedArgument<'a>>) -> Vec<SuppliedArgument<'a>> {
        for (index, new_name) in self.names {
            if let Some(SuppliedArgument::Named { name, .. }) = supplied.get_mut(*index) {
                *name = new_name;
            }
        }
        supplied
    }
}

impl<'db> DirectMatch<'_, 'db> {
    /// How the same call would match after `change`.
    pub fn after(&self, change: Substitution<'_, 'db>) -> ArgumentMap {
        let supplied = change.rename(self.supplied.clone());
        match_supplied(change.signature_of(self.db, self.callee), &supplied)
    }
}

impl<'db> CalleeMatch<'db> {
    fn new(
        db: &'db dyn Db,
        callee: &Rc<Callee<'db>>,
        outer: &[SuppliedArgument<'_>],
        change: Substitution<'_, 'db>,
        view: DotsView,
    ) -> Self {
        let arguments = match_every_expansion(change.signature_of(db, callee.function), outer);
        let runs = !arguments.is_rejected();
        let mut receivers = Vec::new();
        for site in callee.sites.iter().filter(|_| runs) {
            let Some(written) = &site.arguments else {
                continue;
            };
            let mut matched = site.matched_receivers(db).peekable();
            // Skip expansion unless a receiver has a readable signature.
            // With no receivers at all, `match_size()` counts no entries
            // for the site, however large the expansion.
            if matched.peek().is_none() {
                continue;
            }
            let (sources, supplied): (Vec<_>, Vec<_>) =
                expand_dots_where(outer, &arguments, &written.supplied(), |matched| {
                    view.passes_on(matched)
                })
                .into_iter()
                .unzip();
            let sources: Rc<[ArgumentSource]> = sources.into();
            receivers.extend(matched.map(|receiver| ReceiverMatch {
                site: Rc::clone(site),
                receiver,
                arguments: view.match_receiver(change.signature_of(db, receiver), &supplied),
                sources: Rc::clone(&sources),
            }));
        }
        Self {
            callee: callee.function,
            arguments,
            receivers,
            facts: Rc::clone(callee),
        }
    }
}

impl<'db> NameMatch<'db> {
    /// The names that match parameters of the callee itself, not of a receiver.
    fn direct<'a>(
        callee: FunctionId<'db>,
        arguments: &'a ArgumentMap,
    ) -> impl Iterator<Item = Self> + use<'a, 'db> {
        let matches = arguments.arguments().iter().copied().enumerate();
        matches.filter_map(move |(argument, matched)| Self::new(argument, callee, matched))
    }

    /// `None` unless the argument matched a parameter by name.
    fn new(argument: usize, function: FunctionId<'db>, matched: ArgumentMatch) -> Option<Self> {
        let ArgumentMatch::Formal { index, kind } = matched else {
            return None;
        };
        (kind != MatchKind::Positional).then_some(Self {
            argument,
            function,
            slot: index,
            kind,
        })
    }
}

impl<'db> ReceiverMatch<'db> {
    fn matched_sources(&self) -> impl Iterator<Item = (ArgumentSource, ArgumentMatch)> + '_ {
        let matches = self.arguments.arguments().iter().copied();
        self.sources.iter().copied().zip(matches)
    }
}

impl<'a, 'db> CallComparison<'a, 'db> {
    /// Compare receiver matches in the open view. Include every argument
    /// the wrapper might pass on ([`ArgumentMatch::may_be_dots()`]), even
    /// when no single expansion would pass them all together.
    ///
    /// Given `relay <- function(widths = 0, ...) h(...)`, the `w` in
    /// `relay(w = 10, ...)` reaches `h()` only if `...` supplies `widths`
    /// by its full name. The open view includes `w` in the match with `h()`.
    pub fn with_open_dots(&self) -> Vec<CalleeComparison<'a, 'db>> {
        self.callees(DotsView::Open)
    }

    /// One comparison for each of the [`CallMatches::matches()`].
    ///
    /// The change can affect both matches and the expansion, because a new name
    /// can match a parameter of the wrapper and so no longer reach the receiver.
    pub fn for_every_expansion(&self) -> Vec<CalleeComparison<'a, 'db>> {
        self.callees(DotsView::EveryExpansion)
    }

    /// Whether the change preserves every match at the wrapper and the
    /// receiver. If the receiver partially matches the outer argument at
    /// `argument`, that match must become exact. Returns `false` unless
    /// [`CallMatches::complete_route()`] identifies a single route.
    ///
    /// The wrapper must also pass on the same arguments in the same order.
    /// For example, `function(..., width) h(...)` passes `w` to `h()` but
    /// keeps `width` for itself.
    pub fn keeps_forwarded_matches(&self, argument: usize) -> bool {
        if self.call.complete_route().is_none() {
            return false;
        }
        let comparison = self.for_every_expansion();
        let [CalleeComparison { before, after, .. }] = comparison.as_slice() else {
            return false;
        };
        let ([received], [changed]) = (before.receivers.as_slice(), after.receivers.as_slice())
        else {
            return false;
        };
        // A complete route splices `...` once, so each forwarded argument
        // appears only once in the receiver's call.
        let source = ArgumentSource::Outer(argument);
        let Some(position) = received.sources.iter().position(|other| *other == source) else {
            return false;
        };
        // The receiver's sources don't tell us how the wrapper matches
        // the arguments it keeps.
        after.arguments == before.arguments &&
            changed.sources == received.sources &&
            changed.arguments == received.arguments.with_exact_match(position)
    }

    fn callees(&self, view: DotsView) -> Vec<CalleeComparison<'a, 'db>> {
        let before = self.call.matches_in(view);
        let Some(arguments) = &self.call.arguments else {
            return Vec::new();
        };
        let outer = self.change.rename(arguments.supplied());
        before
            .iter()
            .map(|before| CalleeComparison {
                view,
                before,
                after: CalleeMatch::new(self.call.db, &before.facts, &outer, self.change, view),
            })
            .collect()
    }
}

impl ComparedArgument {
    /// Pair two matches of the outer call with one callee, in the order R
    /// supplies the arguments.
    pub fn in_outer_call<'a>(
        before: &'a ArgumentMap,
        after: &'a ArgumentMap,
    ) -> impl Iterator<Item = Self> + 'a {
        let sides = before.arguments().iter().zip(after.arguments());
        sides.enumerate().map(|(index, (before, after))| Self {
            source: ArgumentSource::Outer(index),
            before: Some(*before),
            after: Some(*after),
        })
    }
}

impl<'db> CalleeComparison<'_, 'db> {
    /// The functions to which the callee passes its `...`, in source order of
    /// the sites. Empty if the callee rejects both versions of the outer call.
    pub fn receivers(&self) -> impl Iterator<Item = ReceiverComparison<'_, 'db>> {
        let before = &self.before.receivers;
        let after = &self.after.receivers;
        // Both matches use the same sites and check the original signatures
        // for readability, so the receivers stay in the same order. If the
        // wrapper rejects either call, that call has no receivers.
        stdext::soft_assert!(before.is_empty() || after.is_empty() || are_aligned(before, after));
        let known = match before.is_empty() {
            true => after,
            false => before,
        };
        known
            .iter()
            .enumerate()
            .map(|(index, matched)| ReceiverComparison {
                site: &matched.site,
                receiver: matched.receiver,
                before: before.get(index),
                after: after.get(index),
                wrapper_after: &self.after.arguments,
                view: self.view,
            })
    }
}

fn are_aligned(before: &[ReceiverMatch<'_>], after: &[ReceiverMatch<'_>]) -> bool {
    let is_same = |(before, after): (&ReceiverMatch<'_>, &ReceiverMatch<'_>)| {
        Rc::ptr_eq(&before.site, &after.site) && before.receiver == after.receiver
    };
    before.len() == after.len() && before.iter().zip(after).all(is_same)
}

impl<'a> ReceiverComparison<'a, '_> {
    /// Each argument the site receives before or after the change, paired by
    /// source. In `h(..., ...)`, each forwarded argument appears twice.
    ///
    /// If the wrapper keeps an argument after the change, the remaining
    /// arguments can shift positions in both splices.
    pub fn arguments(&self) -> impl Iterator<Item = ComparedArgument> + 'a {
        let Self { after, view, .. } = *self;
        let wrapper_after = self.wrapper_after;
        let is_lost = move |source| {
            after.is_none() ||
                matches!(source, ArgumentSource::Outer(index)
                    if !view.passes_on(wrapper_after.arguments()[index]))
        };
        let matched = |side: Option<&'a ReceiverMatch<'_>>| {
            side.into_iter()
                .flat_map(ReceiverMatch::matched_sources)
                .peekable()
        };
        let mut before = matched(self.before);
        let mut after = matched(self.after);
        std::iter::from_fn(move || {
            let (old, new) = match (before.peek(), after.peek()) {
                (Some((old, _)), Some((new, _))) if old == new => (before.next(), after.next()),
                (Some((old, _)), _) if is_lost(*old) => (before.next(), None),
                // Shared arguments keep their relative order. The next new
                // argument must precede the old argument's match.
                (_, _) => (None, after.next()),
            };
            let (source, _) = old.or(new)?;
            Some(ComparedArgument {
                source,
                before: old.map(|(_, matched)| matched),
                after: new.map(|(_, matched)| matched),
            })
        })
    }
}

impl<'a, 'db> CompleteRoute<'a, 'db> {
    pub fn wrapper(&self) -> FunctionId<'db> {
        self.wrapper
    }

    pub fn receiver(&self) -> FunctionId<'db> {
        self.receiver
    }

    pub fn site(&self) -> &'a ForwardingSite<'db> {
        self.site
    }
}

/// What the written call head tells us about the function that receives
/// the arguments.
#[derive(Debug, Clone, Copy)]
struct CallHead<'db> {
    /// This is the type of `h` in `h(x) <- v`, although the call runs `h<-()`.
    ty: Type<'db>,
    /// An assignment definitely modifies the call, so its written arguments may
    /// go to `h<-()` too, or instead, or the call may fail.
    /// [`Unresolved::Callee`] also covers uncertain call heads.
    is_modified: bool,
}

impl<'db> CallHead<'db> {
    /// The head's type must contain the source function itself, not just
    /// a shipped declaration that may stand for it. An assignment that
    /// modifies the call can send its arguments to a setter instead.
    fn identifies(self, db: &'db dyn Db, function: FunctionId<'db>) -> bool {
        !self.is_modified &&
            !function.is_shipped(db) &&
            members(db, &self.ty).contains(&Type::Function(function))
    }
}

/// What Oak knows about any call, whether it is the outer one or a site.
struct CallFacts<'db> {
    head: CallHead<'db>,
    callees: Vec<FunctionId<'db>>,
    arguments: Option<CallArguments>,
    /// With [`Unresolved::PossibleReplacement`], the written arguments may
    /// go to `h<-()` instead of `h()`. See [`CallMatches::possible_arguments()`].
    possible_arguments: Option<CallArguments>,
    unresolved: Vec<Unresolved>,
}

impl<'db> CallFacts<'db> {
    /// Pass the type of the written call head from [`head_type()`], even
    /// when an assignment calls a setter instead.
    fn new(db: &'db dyn Db, call: &RCall, head: Type<'db>) -> Self {
        let mut unresolved = Vec::new();
        let replacement = replacement(call);
        let is_possible = replacement == Some(Replacement::Possible);
        // The type of `h` says nothing about `h<-`.
        let calls_head = !matches!(replacement, Some(Replacement::Setter | Replacement::Fails));
        let is_known = single_source_function(db, head).is_some();
        let is_modified = replacement.is_some() && !is_possible;
        if !is_known || is_modified {
            unresolved.push(Unresolved::Callee);
        }
        if is_possible {
            unresolved.push(Unresolved::PossibleReplacement);
        }
        let callees = match calls_head {
            true => candidates(db, head),
            false => Vec::new(),
        };
        if callees
            .iter()
            .any(|callee| !callee.signature(db).is_readable())
        {
            unresolved.push(Unresolved::Signature);
        }

        let arguments = CallArguments::new(call);
        let has_unplaced_input = arguments
            .as_ref()
            .is_some_and(CallArguments::has_unplaced_input);
        let has_implicit_input = has_unplaced_input || !calls_head;
        let mut arguments = arguments.filter(CallArguments::is_readable);
        // R ignores the first argument's name when it matches the getter, even
        // though `sys.call()` and `match.call()` show it in compiled code.
        if replacement == Some(Replacement::GetterAndSetter) {
            arguments = arguments.map(CallArguments::without_first_name);
        }
        if has_implicit_input {
            unresolved.push(Unresolved::ImplicitInput);
        }
        if arguments.is_none() {
            unresolved.push(Unresolved::UnreadableArguments);
        }
        let arguments = arguments.filter(|_| !has_implicit_input);
        let (arguments, possible_arguments) = match is_possible {
            true => (None, arguments),
            false => (arguments, None),
        };
        Self {
            head: CallHead {
                ty: head,
                is_modified,
            },
            callees,
            arguments,
            possible_arguments,
            unresolved,
        }
    }
}

fn head_type<'db>(db: &'db dyn Db, scope: Scope<'db>, call: &RCall) -> Type<'db> {
    SemanticModel::new(db, scope.file(db)).call_head_type(scope, call)
}

fn single_source_function<'db>(db: &'db dyn Db, head: Type<'db>) -> Option<FunctionId<'db>> {
    match head {
        Type::Function(function) if !function.is_shipped(db) => Some(function),
        _ => None,
    }
}

/// The functions that the type of a head identifies, without those whose
/// declaration specifies positional matching. A shipped declaration comes
/// before the source functions it may stand for.
fn candidates<'db>(db: &'db dyn Db, head: Type<'db>) -> Vec<FunctionId<'db>> {
    let mut functions = Vec::new();
    for member in members(db, &head) {
        let Type::Function(function) = member else {
            continue;
        };
        for candidate in std::iter::once(function).chain(function.real_functions(db)) {
            let by_position = candidate
                .declaration(db)
                .as_ref()
                .is_some_and(|declaration| declaration.matches_by_position());
            if !by_position && !functions.contains(candidate) {
                functions.push(*candidate);
            }
        }
    }
    functions
}

fn members<'a, 'db>(db: &'db dyn Db, head: &'a Type<'db>) -> &'a [Type<'db>] {
    match head {
        Type::Union(union) => union.elements(db),
        _ => std::slice::from_ref(head),
    }
}

#[cfg(test)]
mod tests {
    use aether_path::FilePath;
    use aether_syntax::RCall;
    use biome_rowan::AstNode;
    use oak_db::OakDatabase;
    use oak_index::signature::SuppliedArgument;
    use oak_scan::DbScan;
    use url::Url;

    use super::ArgumentCount;
    use super::CallLookup;
    use super::Callee;
    use super::MatchSize;

    /// Compute the bound independently for each site and saturate only
    /// the final totals.
    fn size_of_each_site(db: &OakDatabase, callee: &Callee<'_>, outer: ArgumentCount) -> MatchSize {
        let [all, named] = [outer.all, outer.named].map(|count| count as u128);
        let own = callee.function.signature(db).formals().len() as u128;
        let (mut entries, mut pairs) = (all + own, named * own);
        for site in &callee.sites {
            let Some(written) = &site.arguments else {
                continue;
            };
            let (mut site_all, mut site_named) = (0, 0);
            for argument in written.supplied() {
                site_all += 1;
                match argument {
                    SuppliedArgument::ForwardedDots => {
                        site_all += all;
                        site_named += named;
                    },
                    SuppliedArgument::Named { .. } => site_named += 1,
                    _ => {},
                }
            }
            for receiver in &site.receivers {
                let parameters = receiver.signature(db).formals().len() as u128;
                entries += site_all + parameters;
                pairs += site_named * parameters;
            }
        }
        let saturate = |size| usize::try_from(size).unwrap_or(usize::MAX);
        MatchSize {
            entries: saturate(entries),
            pairs: saturate(pairs),
        }
    }

    /// `relay()` keeps `pre` and forwards `width` in full. Only `w` needs
    /// a match against `h()`.
    #[test]
    fn only_a_possible_abbreviation_matches_the_receiver() {
        for (outer, is_matched) in [
            ("relay(pre = 1)", false),
            ("relay(size = 1, width = 2)", false),
            ("relay(1, w = 2)", true),
        ] {
            let source = format!(
                "h <- function(width, ...) 1
relay <- function(prefix, ...) h(size = 1, ...)
{outer}"
            );
            let mut db = OakDatabase::new();
            let url = Url::parse("file:///project/R/test.R").unwrap();
            let file = db.upsert_editor(FilePath::from_url(&url), source);
            let is_outer = |call: &RCall| call.syntax().text_trimmed() == outer;
            let (scope, call) = file.analyzed_calls(&db, is_outer).last().unwrap();
            let answer = CallLookup::new(&db).resolve(scope, &call);
            answer.proven_partial_names();
            assert_eq!((outer, answer.matches.get().is_some()), (outer, is_matched));
        }
    }

    /// The shared bound must agree with the sum computed site by site,
    /// even when the counts saturate. Each row in `bodies` gives the total
    /// number of receivers across all sites and the wrapper's body.
    #[test]
    fn a_shared_size_counts_every_site() {
        let bodies = [
            (0, "1"),
            (1, "h(...)"),
            (1, "h(1, weight = 2, ...)"),
            (1, "h(..., 1, ..., width = 2, ...)"),
            (2, "either(1, ..., x = 2)"),
            (1, "none(...)"),
            (0, "unknown(...)"),
            (4, "{ h(...); either(..., ...); h(1, ...); unknown(...) }"),
        ];
        let counts = [
            (0, 0),
            (3, 0),
            (3, 2),
            (1000, 1000),
            (usize::MAX, 0),
            (usize::MAX, 1),
            (usize::MAX, usize::MAX),
        ];
        for (receivers, body) in bodies {
            let source = format!(
                "h <- function(width, weight, ...) 1
none <- function() 1
either <- if (k) function(x) x else function(a, b, c) a
relay <- function(prefix, ...) {body}
relay()"
            );
            let mut db = OakDatabase::new();
            let url = Url::parse("file:///project/R/test.R").unwrap();
            let file = db.upsert_editor(FilePath::from_url(&url), source);
            let is_outer = |call: &RCall| call.syntax().text_trimmed() == "relay()";
            let (scope, call) = file.analyzed_calls(&db, is_outer).last().unwrap();
            let answer = CallLookup::new(&db).resolve(scope, &call);
            let [callee] = answer.callees.as_slice() else {
                panic!("Expected one callee");
            };
            let found = callee.sites.iter().map(|site| site.receivers.len());
            assert_eq!(found.sum::<usize>(), receivers);
            for (all, named) in counts {
                let outer = ArgumentCount { all, named };
                let size = callee.match_size(&db, outer);
                let expected = size_of_each_site(&db, callee, outer);
                assert_eq!(
                    (size.entries, size.pairs),
                    (expected.entries, expected.pairs)
                );
            }
        }
    }
}
