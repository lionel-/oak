//! Which parameters receive the arguments of a call when the function it calls
//! passes its `...` to other functions.
//!
//! Given `relay <- function(...) h(weight = 3, ...)`, the outer call
//! `relay(width = 10)` supplies `width = 10` to `h()`. Here `relay()` is the
//! wrapper and `h()` is the receiver.
//!
//! [`ForwardingLookup::follow()`] follows one level of forwarding. If `h()`
//! passes its own `...` on, the lookup stops at `h()`.
//!
//! The answer keeps four questions apart:
//!
//! - What was found: [`ForwardedCall::matches()`] and
//!   [`ForwardedCall::sites()`].
//! - What Oak couldn't resolve: [`ForwardedCall::unresolved()`] and
//!   [`ForwardingSite::unresolved()`].
//! - Whether R accepts a match: [`ArgumentMap::is_rejected()`].
//! - Whether the arguments have only one place to go:
//!   [`ForwardedCall::complete_route()`].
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

use std::cell::RefCell;
use std::rc::Rc;

use aether_syntax::RCall;
use oak_db::Db;
use oak_db::DotsSite;
use oak_db::FunctionId;
use oak_db::Scope;
use oak_index::replacement::replacement;
use oak_index::replacement::Replacement;
use oak_index::signature::expand_dots;
use oak_index::signature::match_every_expansion;
use oak_index::signature::ArgumentMap;
use oak_index::signature::ArgumentSource;
use oak_index::signature::CallArguments;
use oak_index::signature::Signature;
use oak_index::signature::SuppliedArgument;
use rustc_hash::FxHashMap;

use crate::SemanticModel;
use crate::Type;

/// Follows the arguments of calls through one level of forwarding.
///
/// Reuse one lookup for all the calls of a request, because it finds the calls
/// inside each wrapper only once. It holds syntax nodes, so it must not
/// outlive the request.
pub struct ForwardingLookup<'db> {
    db: &'db dyn Db,
    wrappers: RefCell<FxHashMap<FunctionId<'db>, Rc<Wrapper<'db>>>>,
}

/// A function that an outer call may run, with the calls inside it that splice
/// its `...`. Nothing here depends on the outer call.
struct Wrapper<'db> {
    function: FunctionId<'db>,
    sites: Vec<ForwardingSite<'db>>,
}

/// A call inside a wrapper that may pass on the wrapper's `...`. R may never
/// run it, and its `...` may have another binding (see
/// [`Unresolved::DotsBinding`]).
pub struct ForwardingSite<'db> {
    wrapper: FunctionId<'db>,
    splice: DotsSite<'db>,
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
    /// The outer call passes on a `...` of its own. Only the matches of written
    /// names that hold for every expansion are kept (see
    /// [`match_every_expansion()`]). If Oak can't tell whether the wrapper
    /// passes an argument on, the receiver's arguments leave it out.
    ForwardedDots,
    /// The `...` may not be the parameter of the wrapper (see
    /// [`DotsSite::is_bound`]), so the arguments aren't expanded.
    DotsBinding,
    /// Oak can't read all the parameters of a function that the call may run,
    /// so nothing is matched to this function.
    Signature,
    /// The estimate for one answer exceeds 1,048,576 match map entries or
    /// 16,777,216 pairs of a named argument and a parameter, so Oak matches
    /// none of the outer call's arguments.
    TooManyArguments,
}

/// The limit on [`MatchSize::entries`] for one answer.
///
/// A short file can need gigabytes of match maps. Splicing 1,000 arguments
/// 1,000 times gives each receiver a million arguments. Even without arguments,
/// 1,000 calls to a function with 1,000 parameters need a million parameter
/// entries.
///
/// A request can hold several answers. This limit bounds neither its memory use
/// nor its running time.
const MAX_ENTRIES: usize = 1 << 20;

/// The limit on [`MatchSize::pairs`] for one answer.
///
/// [`MAX_ENTRIES`] isn't enough because each named argument may be compared
/// with every parameter. A million named arguments and 2,000 parameters are just
/// below that limit, but make two billion pairs, which take seconds.
///
/// This counts pairs, not comparisons. An unmatched name can go through the
/// parameters twice, and a request can match the same call several times.
const MAX_PAIRS: usize = 1 << 24;

/// An upper bound on the size of the matches for one outer call. It saturates,
/// because the splices multiply the arguments.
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

/// The answer of [`ForwardingLookup::follow()`] for one outer call.
pub struct ForwardedCall<'db> {
    db: &'db dyn Db,
    /// `None` when Oak can't tell which arguments the call supplies.
    arguments: Option<CallArguments>,
    wrappers: Vec<Rc<Wrapper<'db>>>,
    unresolved: Vec<Unresolved>,
}

/// The arguments of the outer call matched to one function it may run, and to
/// the functions that this one passes its `...` to.
#[derive(Clone)]
pub struct WrapperMatch<'a, 'db> {
    pub wrapper: FunctionId<'db>,
    /// Indexed in the order R supplies the arguments of the outer call. In
    /// `x |> relay(y)`, `x` is at index 0 and `y` at index 1.
    pub arguments: ArgumentMap,
    /// In source order of the sites. Empty if the wrapper rejects the outer
    /// call, because no site then runs. A receiver that rejects its arguments
    /// is included.
    pub receivers: Vec<ReceiverMatch<'a, 'db>>,
}

/// The expanded arguments of one site matched to one function it may run.
#[derive(Clone)]
pub struct ReceiverMatch<'a, 'db> {
    pub site: &'a ForwardingSite<'db>,
    pub receiver: FunctionId<'db>,
    /// Indexed by position in the expanded list, which isn't a position in
    /// the arguments of either call. See [`Self::sources`].
    pub arguments: ArgumentMap,
    /// Where each expanded argument comes from. The receivers of one site share
    /// this list.
    pub sources: Rc<[ArgumentSource]>,
}

/// A change to the argument names of the outer call, to one function's
/// signature, or to both, for [`ForwardedCall::matches_with()`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Substitution<'a, 'db> {
    /// The new names of named arguments, by index in the arguments that R
    /// supplies to the outer call ([`ForwardedCall::arguments()`]). An index of
    /// any other argument has no effect.
    ///
    /// These names, and those in `signature`, are as R reads them. A backslash
    /// in one is a character of the name, not an escape.
    pub names: &'a [(usize, &'a str)],
    /// Replaces the function's signature wherever the function is called, as
    /// the wrapper or as a receiver. It must keep the number and order of the
    /// parameters. It has no effect if Oak can't read the function's original
    /// signature ([`Unresolved::Signature`]).
    pub signature: Option<(FunctionId<'db>, &'a Signature)>,
}

/// Proof that every argument that the outer call passes through `...` goes to
/// one call of one known function. Only [`ForwardedCall::complete_route()`]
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

impl<'db> ForwardingLookup<'db> {
    pub fn new(db: &'db dyn Db) -> Self {
        Self {
            db,
            wrappers: RefCell::default(),
        }
    }

    /// Follow the arguments of `call` through each function it may run. Pass
    /// `scope` and `call` as
    /// [`File::analyzed_calls()`](oak_db::File::analyzed_calls) pairs them.
    pub fn follow(&self, scope: Scope<'db>, call: &RCall) -> ForwardedCall<'db> {
        let CallFacts {
            callees,
            arguments,
            mut unresolved,
        } = CallFacts::new(self.db, scope, call);
        if arguments.as_ref().is_some_and(|arguments| {
            arguments
                .supplied()
                .contains(&SuppliedArgument::ForwardedDots)
        }) {
            unresolved.push(Unresolved::ForwardedDots);
        }
        let wrappers: Vec<_> = callees
            .into_iter()
            .map(|function| self.wrapper(function))
            .collect();
        if let Some(arguments) = &arguments {
            let outer = ArgumentCount::new(&arguments.supplied());
            let sizes = wrappers
                .iter()
                .map(|wrapper| wrapper.match_size(self.db, outer));
            if !MatchSize::sum(sizes).fits() {
                unresolved.push(Unresolved::TooManyArguments);
            }
        }
        ForwardedCall {
            db: self.db,
            arguments,
            wrappers,
            unresolved,
        }
    }

    fn wrapper(&self, function: FunctionId<'db>) -> Rc<Wrapper<'db>> {
        if let Some(wrapper) = self.wrappers.borrow().get(&function) {
            return Rc::clone(wrapper);
        }
        let wrapper = Rc::new(Wrapper::new(self.db, function));
        self.wrappers
            .borrow_mut()
            .insert(function, Rc::clone(&wrapper));
        wrapper
    }
}

impl<'db> Wrapper<'db> {
    fn new(db: &'db dyn Db, function: FunctionId<'db>) -> Self {
        // The body of a shipped declaration describes the function in the
        // declaration language. R doesn't run the calls in it.
        let sites = match function.is_shipped(db) {
            true => Vec::new(),
            false => function.dots_sites(db),
        };
        let sites = sites
            .into_iter()
            .map(|site| ForwardingSite::new(db, function, site))
            .collect();
        Self { function, sites }
    }

    /// An upper bound on the size of all the matches that
    /// [`Self::match_call()`] makes.
    fn match_size(&self, db: &'db dyn Db, outer: ArgumentCount) -> MatchSize {
        let own = MatchSize::new(outer, self.function.signature(db));
        let sites = self.sites.iter().map(|site| site.match_size(db, outer));
        MatchSize::sum(std::iter::once(own).chain(sites))
    }
}

impl<'db> ForwardingSite<'db> {
    fn new(db: &'db dyn Db, wrapper: FunctionId<'db>, splice: DotsSite<'db>) -> Self {
        let CallFacts {
            callees,
            mut arguments,
            mut unresolved,
        } = CallFacts::new(db, splice.scope, &splice.call);
        if !splice.is_bound {
            arguments = None;
            unresolved.push(Unresolved::DotsBinding);
        }
        Self {
            wrapper,
            splice,
            receivers: callees,
            arguments,
            unresolved,
        }
    }

    /// This call's part of [`Wrapper::match_size()`]. Count every argument
    /// of the call, including each `...`, and assume that each splice also
    /// supplies all the `outer` arguments.
    fn match_size(&self, db: &'db dyn Db, outer: ArgumentCount) -> MatchSize {
        let Some(written) = &self.arguments else {
            return MatchSize::default();
        };
        let supplied = written.supplied();
        let written = ArgumentCount::new(&supplied);
        let splices = supplied
            .iter()
            .filter(|argument| **argument == SuppliedArgument::ForwardedDots)
            .count();
        let expanded = ArgumentCount {
            all: splices
                .saturating_mul(outer.all)
                .saturating_add(written.all),
            named: splices
                .saturating_mul(outer.named)
                .saturating_add(written.named),
        };
        let receivers = self.receivers.iter();
        MatchSize::sum(receivers.map(|receiver| MatchSize::new(expanded, receiver.signature(db))))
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

    pub fn unresolved(&self) -> &[Unresolved] {
        &self.unresolved
    }

    /// The arguments that [`ArgumentSource::Receiver`] indexes. `None` when Oak
    /// can't tell which ones the call supplies.
    pub fn arguments(&self) -> Option<&CallArguments> {
        self.arguments.as_ref()
    }
}

impl<'db> ForwardedCall<'db> {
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
        self.wrappers.iter().flat_map(|wrapper| &wrapper.sites)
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
    pub fn matches(&self) -> Vec<WrapperMatch<'_, 'db>> {
        self.matches_with(Substitution::default())
    }

    /// Like [`Self::matches()`], after a change. Both matches and the expansion
    /// are computed again, because a new name can match a parameter of the
    /// wrapper and so no longer reach the receiver.
    ///
    /// The wrappers are the same as without the change, in the same order. So
    /// are the receivers of a wrapper, unless one of its two matches is
    /// rejected.
    pub fn matches_with(&self, change: Substitution<'_, 'db>) -> Vec<WrapperMatch<'_, 'db>> {
        let Some(arguments) = &self.arguments else {
            return Vec::new();
        };
        if self.unresolved.contains(&Unresolved::TooManyArguments) {
            return Vec::new();
        }
        let mut outer = arguments.supplied();
        for (index, new_name) in change.names {
            if let Some(SuppliedArgument::Named { name, .. }) = outer.get_mut(*index) {
                *name = new_name;
            }
        }
        let signature = |function: FunctionId<'db>| match change.signature {
            Some((changed, signature)) if changed == function => signature,
            _ => function.signature(self.db),
        };
        self.wrappers
            .iter()
            .filter(|wrapper| wrapper.function.signature(self.db).is_readable())
            .map(|wrapper| wrapper.match_call(self.db, &outer, signature))
            .collect()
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
        let [wrapper] = self.wrappers.as_slice() else {
            return None;
        };
        let [site] = wrapper.sites.as_slice() else {
            return None;
        };
        let [receiver] = site.receivers.as_slice() else {
            return None;
        };
        let resolved = self.unresolved.is_empty() && site.unresolved.is_empty();
        if !resolved || !site.splice.is_whole_function || *receiver == wrapper.function {
            return None;
        }
        let matches = self.matches();
        // Empty if the wrapper rejects the outer call.
        let [inner] = matches.first()?.receivers.as_slice() else {
            return None;
        };
        (!inner.arguments.is_rejected()).then_some(CompleteRoute {
            wrapper: wrapper.function,
            receiver: *receiver,
            site,
        })
    }
}

impl<'db> Wrapper<'db> {
    fn match_call<'s>(
        &self,
        db: &'db dyn Db,
        outer: &[SuppliedArgument<'_>],
        signature: impl Fn(FunctionId<'db>) -> &'s Signature,
    ) -> WrapperMatch<'_, 'db> {
        let arguments = match_every_expansion(signature(self.function), outer);
        let runs = !arguments.is_rejected();
        let mut receivers = Vec::new();
        for site in self.sites.iter().filter(|_| runs) {
            let Some(written) = &site.arguments else {
                continue;
            };
            // `match_size()` counts nothing for a site without receivers, so its
            // expansion has no limit.
            if site.receivers.is_empty() {
                continue;
            }
            let (sources, supplied): (Vec<_>, Vec<_>) =
                expand_dots(outer, &arguments, &written.supplied())
                    .into_iter()
                    .unzip();
            let sources: Rc<[ArgumentSource]> = sources.into();
            for &receiver in &site.receivers {
                if receiver.signature(db).is_readable() {
                    receivers.push(ReceiverMatch {
                        site,
                        receiver,
                        arguments: match_every_expansion(signature(receiver), &supplied),
                        sources: Rc::clone(&sources),
                    });
                }
            }
        }
        WrapperMatch {
            wrapper: self.function,
            arguments,
            receivers,
        }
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

/// What Oak knows about any call, whether it is the outer one or a site.
struct CallFacts<'db> {
    callees: Vec<FunctionId<'db>>,
    arguments: Option<CallArguments>,
    unresolved: Vec<Unresolved>,
}

impl<'db> CallFacts<'db> {
    fn new(db: &'db dyn Db, scope: Scope<'db>, call: &RCall) -> Self {
        let mut unresolved = Vec::new();
        let replacement = replacement(call);
        let is_possible = replacement == Some(Replacement::Possible);
        // The type of `h` says nothing about `h<-`.
        let calls_head = !matches!(replacement, Some(Replacement::Setter | Replacement::Fails));
        let head =
            calls_head.then(|| SemanticModel::new(db, scope.file(db)).call_head_type(scope, call));
        let is_known = matches!(head, Some(Type::Function(function)) if !function.is_shipped(db));
        if !is_known || (replacement.is_some() && !is_possible) {
            unresolved.push(Unresolved::Callee);
        }
        if is_possible {
            unresolved.push(Unresolved::PossibleReplacement);
        }
        let callees = head.map_or_else(Vec::new, |head| candidates(db, head));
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
        Self {
            callees,
            arguments: arguments.filter(|_| !has_implicit_input && !is_possible),
            unresolved,
        }
    }
}

/// The functions that the type of a head identifies, without those whose
/// declaration specifies positional matching. A shipped declaration comes
/// before the source functions it may stand for.
fn candidates<'db>(db: &'db dyn Db, head: Type<'db>) -> Vec<FunctionId<'db>> {
    let members = match &head {
        Type::Union(union) => union.elements(db),
        _ => std::slice::from_ref(&head),
    };
    let mut functions = Vec::new();
    for member in members {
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
