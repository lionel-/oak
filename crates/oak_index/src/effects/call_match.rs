//! A call matched to its callee's declaration. It is the one place that
//! decides whether R rejects the call and whether the scan can trust where
//! the arguments go. Each operation of the declaration reads its operands through
//! it (see `operations.rs`).

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::syntax_ext::strip_parentheses;
use smallvec::SmallVec;

use crate::declaration::Declaration;
use crate::declaration::FormalRef;
use crate::declaration::Lookup;
use crate::declaration::LookupEnvir;
use crate::declaration::LookupOperation;
use crate::effects::operand::ArgumentReader;
use crate::effects::operand::CallOperands;
use crate::effects::operand::SyntaxReader;
use crate::effects::CallEnv;
use crate::effects::DeclarationTable;
use crate::effects::ResolvedArgumentEffect;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::UseKind;
use crate::signature::match_arguments;
use crate::signature::match_arguments_by_position;
use crate::signature::ArgumentMatch;
use crate::signature::MatchKind;
use crate::signature::MatchedArgument;
use crate::signature::MatchedArguments;
use crate::value::Value;

/// A call's arguments matched to the signature of a declaration.
pub struct CallMatch<'a> {
    pub(crate) call: &'a RCall,
    pub(crate) declaration: &'a Declaration,
    pub(crate) matched: MatchedArguments<'a>,
    placement: Placement,
}

/// How far the match places the arguments as R does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// R places every argument as the match does.
    Certain,
    /// R may place the arguments differently. The match can miss a pipe
    /// input ([`MatchedArguments::has_unplaced_input()`]) or the contents
    /// of a forwarded `...`. For example, `assign("b.R", ...)` writes `p`
    /// when `...` holds `x = "p"`. An incomplete signature can also leave
    /// a name unmatched.
    ///
    /// This includes a call to a primitive whose match a closure would
    /// reject (see [`Declaration::matches_after_evaluation()`]).
    Uncertain,
    /// R rejects the call while matching its arguments, before it forces
    /// any of them, for every expansion of a forwarded `...` (see
    /// [`MatchedArguments::is_rejected()`]). The call has no effect, and its
    /// arguments are never evaluated.
    Rejected,
}

/// A use the callee adds to the ordinary reading of an argument. The site
/// is the bare identifier or string literal, without surrounding parentheses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentUse {
    pub site: AnyRExpression,
    pub kind: UseKind,
}

/// One string can name both a value and a function when placement is
/// uncertain. Each use comes with whether it is looked up from the caller's
/// frame.
pub type ArgumentUses = SmallVec<[(ArgumentUse, bool); 2]>;

/// The uses that the candidates for a callee add, joined by actual site and
/// kind. Each candidate is matched against its own signature. The writer
/// check probes every use, whatever its placement and frame. The index
/// records only the function lookups that a candidate both places as R does
/// and looks up from the caller's frame: definite when every candidate
/// does, possible when only some do. A candidate without a declaration adds
/// none, and one that looks up from another frame doesn't count.
#[derive(Default)]
pub struct JoinedUses {
    uses: Vec<JoinedUse>,
    candidates: usize,
}

struct JoinedUse {
    usage: ArgumentUse,
    /// The candidates that place the argument as R does and add this use,
    /// looked up from the caller's frame.
    proven: usize,
}

/// How a join reads the environment a candidate looks a name up from, such
/// as `GetFunction()`'s `envir`. The default is the caller's frame.
pub struct LookupFrames<'a> {
    reader: FrameReader<'a>,
    is_global: bool,
}

enum FrameReader<'a> {
    /// The scan's reader, which knows the bindings at the call. It records
    /// each environment argument it reads.
    Scan {
        reader: &'a mut dyn ArgumentReader,
        reads: FrameReads,
    },
    /// What the scan read, and the spelling of any argument it didn't, to
    /// compare callees.
    Compared {
        declarations: &'a DeclarationTable,
        reads: &'a FrameReads,
    },
    /// No reader: only the default frame is known to be the caller's.
    Unknown,
}

/// The environment arguments the scan read at one call to decide where its
/// candidates look names up, each keyed by the argument's range with what
/// the scan read. An argument without an entry was never read. A read the
/// scan couldn't identify is recorded as [`CallEnv::Unknown`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameReads(Vec<(TextRange, CallEnv)>);

impl FrameReads {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn get(&self, argument: TextRange) -> Option<CallEnv> {
        self.0
            .iter()
            .find(|(range, _)| *range == argument)
            .map(|(_, env)| *env)
    }

    fn record(&mut self, argument: TextRange, env: CallEnv) {
        if self.get(argument).is_none() {
            self.0.push((argument, env));
        }
    }
}

/// The scan's reader, recording each environment argument it reads.
struct Recording<'r> {
    reader: &'r mut dyn ArgumentReader,
    reads: &'r mut FrameReads,
}

impl ArgumentReader for Recording<'_> {
    fn constant(&mut self, value: &AnyRExpression) -> Option<Value> {
        self.reader.constant(value)
    }

    fn environment(&mut self, value: &AnyRExpression) -> CallEnv {
        let env = self.reader.environment(value);
        self.reads.record(value.syntax().text_trimmed_range(), env);
        env
    }
}

/// What the scan read for an environment argument, even when it couldn't
/// identify it, and the argument's spelling otherwise.
struct Recorded<'r> {
    reads: &'r FrameReads,
    spelling: SyntaxReader<'r>,
}

impl ArgumentReader for Recorded<'_> {
    fn constant(&mut self, value: &AnyRExpression) -> Option<Value> {
        self.spelling.constant(value)
    }

    fn environment(&mut self, value: &AnyRExpression) -> CallEnv {
        match self.reads.get(value.syntax().text_trimmed_range()) {
            Some(env) => env,
            None => self.spelling.environment(value),
        }
    }
}

impl<'a> LookupFrames<'a> {
    pub(crate) fn scan(reader: &'a mut dyn ArgumentReader, is_global: bool) -> Self {
        Self {
            reader: FrameReader::Scan {
                reader,
                reads: FrameReads::default(),
            },
            is_global,
        }
    }

    /// Compare the treatments of callees outside the scan: an environment
    /// argument reads as `reads` records it, and by its spelling when the
    /// scan never read it. `is_global` tells whether the call runs at the
    /// top level of a file.
    pub fn compared(
        declarations: &'a DeclarationTable,
        reads: &'a FrameReads,
        is_global: bool,
    ) -> Self {
        Self {
            reader: FrameReader::Compared {
                declarations,
                reads,
            },
            is_global,
        }
    }

    /// For the writer check, which reads only the probed uses: a lookup
    /// counts from the caller's frame only by default.
    pub fn unknown() -> Self {
        Self {
            reader: FrameReader::Unknown,
            is_global: false,
        }
    }

    /// The environment arguments the scan read.
    pub(crate) fn into_reads(self) -> FrameReads {
        match self.reader {
            FrameReader::Scan { reads, .. } => reads,
            FrameReader::Compared { .. } | FrameReader::Unknown => FrameReads::default(),
        }
    }

    /// Whether `lookup` reads the caller's frame at the call `matched`.
    /// `envir` is evaluated as other operations' environments are: the
    /// default `parent.frame()`, `environment()` supplied at the call and
    /// `globalenv()` at file scope are the caller's frame. A namespace never
    /// is.
    fn reads_caller(&mut self, matched: &CallMatch<'_>, lookup: &LookupOperation) -> bool {
        let envir = match lookup {
            LookupOperation::GetFunction {
                envir: Some(LookupEnvir::Operand(envir)),
            } => envir,
            LookupOperation::GetFunction {
                envir: Some(LookupEnvir::Namespace(_)),
            } => return false,
            LookupOperation::GetFunction { envir: None } |
            LookupOperation::Get |
            LookupOperation::MatchFun => return true,
        };
        let operands = matched.operands();
        let env = match &mut self.reader {
            FrameReader::Scan { reader, reads } => operands.environment(
                Some(envir),
                &mut Recording {
                    reader: &mut **reader,
                    reads,
                },
                self.is_global,
            ),
            FrameReader::Compared {
                declarations,
                reads,
            } => operands.environment(
                Some(envir),
                &mut Recorded {
                    reads,
                    spelling: SyntaxReader::Comparison(declarations),
                },
                self.is_global,
            ),
            FrameReader::Unknown => return false,
        };
        env == CallEnv::Caller
    }
}

impl JoinedUses {
    pub fn new<'a>(
        call: &RCall,
        candidates: impl IntoIterator<Item = Option<&'a Declaration>>,
        frames: &mut LookupFrames<'_>,
    ) -> Self {
        let mut joined = Self::default();
        for candidate in candidates {
            joined.candidates += 1;
            let Some(declaration) =
                candidate.filter(|declaration| declaration.has_argument_lookups())
            else {
                continue;
            };
            let matched = CallMatch::new(declaration, call);
            let proven = matched.placement() == Placement::Certain;
            let mut counted = SmallVec::<[usize; 2]>::new();
            for (usage, from_caller) in matched.argument_uses(frames).flatten() {
                let index = match joined.uses.iter().position(|joined| joined.usage == usage) {
                    Some(index) => index,
                    None => {
                        joined.uses.push(JoinedUse { usage, proven: 0 });
                        joined.uses.len() - 1
                    },
                };
                if proven && from_caller && !counted.contains(&index) {
                    counted.push(index);
                    joined.uses[index].proven += 1;
                }
            }
        }
        joined
    }

    /// Every use any candidate adds, for the writer check.
    pub fn probed(&self) -> impl Iterator<Item = &ArgumentUse> {
        self.uses.iter().map(|joined| &joined.usage)
    }

    /// The function lookups to record in the index, each with whether only
    /// some candidates add it. `Get` lookups are not recorded.
    pub fn published(&self) -> impl Iterator<Item = (&ArgumentUse, bool)> {
        self.uses
            .iter()
            .filter(|joined| joined.proven > 0 && joined.usage.kind == UseKind::Function)
            .map(|joined| (&joined.usage, joined.proven < self.candidates))
    }
}

/// What a call does with one of its arguments.
#[derive(Debug, Clone, Default)]
pub struct ArgumentEffect {
    /// A competing callee treats this actual differently. Keep the chosen
    /// scope for the walk but also account for a skipped evaluation.
    pub(crate) uncertain: bool,
    /// The argument's evaluation rule, or `None` for an ordinary argument.
    pub effect: Option<ResolvedArgumentEffect>,
    /// Whether R may evaluate the argument in an environment other than the
    /// caller's frame. Such an argument reads no tracked value.
    pub elsewhere: bool,
    /// Some candidate may evaluate the argument in an environment the scan
    /// can't name, so its writes are unplaced (see `WriteKinds::UNPLACED`).
    /// An `elsewhere` argument without this flag runs in the global
    /// environment, which the scan doesn't track outside file scope, or in a
    /// new environment under the caller's frame.
    pub(crate) unplaced: bool,
    /// A captured assignment value can run when the binding is forced.
    pub(crate) delayed_value: bool,
    pub(crate) order: ArgumentOrder,
    /// Oak indexes an ordinary argument, but a competing callee evaluates
    /// it as a body. A `return()` can therefore end that body instead of
    /// leaving the enclosing return target.
    pub(crate) competitor_catches_return: bool,
    /// One helper evaluation captures this argument whole and another
    /// evaluates it. Visit it on a possible path and keep its range so a
    /// rename can't change the captured code.
    pub(crate) also_captured: bool,
}

/// An environment read and the code it places must agree on their order.
/// In `evalq(e <- 3, e)` the read sees the old e, but an ordinary call
/// can read the assignment instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ArgumentOrder {
    #[default]
    Written,
    BeforeCode,
    AfterEnvironment,
}

impl ArgumentEffect {
    /// An ordinary argument and an eager block in the caller agree on
    /// where and when the argument runs. Only the block can establish an
    /// exact value, so keep ordinary evaluation if either candidate uses it.
    ///
    /// Only the block catches `return()`. When the join selects ordinary
    /// evaluation, preserve that alternative regardless of candidate order
    /// or later joins.
    pub(crate) fn join_treatment(&mut self, other: &Self) {
        // Whatever placement the scan keeps, a write either candidate leaves
        // unplaced stays unplaced.
        self.unplaced |= other.unplaced;
        let catches =
            self.catches_return() || other.catches_return() || other.competitor_catches_return;
        if self.order != other.order ||
            self.elsewhere != other.elsewhere ||
            self.delayed_value != other.delayed_value
        {
            self.uncertain = true;
        } else if self.effect != other.effect {
            if self.eager_in_caller() && other.eager_in_caller() {
                self.effect = None;
            } else {
                self.uncertain = true;
            }
        }
        self.competitor_catches_return |= catches && self.effect.is_none();
        self.also_captured |= other.also_captured;
    }

    /// Captured as code with no hole evaluated, as by `quote()`.
    pub(crate) fn captures_whole(&self) -> bool {
        matches!(&self.effect, Some(ResolvedArgumentEffect::Quote { holes }) if holes.is_empty())
    }

    /// Evaluated in some frame, now or later, rather than captured.
    pub(crate) fn is_evaluated(&self) -> bool {
        !matches!(self.effect, Some(ResolvedArgumentEffect::Quote { .. }))
    }

    fn catches_return(&self) -> bool {
        matches!(
            self.effect,
            Some(ResolvedArgumentEffect::EvalQ {
                timing: EvalTiming::Eager,
                ..
            })
        )
    }

    fn eager_in_caller(&self) -> bool {
        !self.elsewhere &&
            !self.delayed_value &&
            matches!(
                self.effect,
                None | Some(ResolvedArgumentEffect::EvalQ {
                    env: EvalEnv::Current,
                    timing: EvalTiming::Eager
                })
            )
    }
}

impl<'a> CallMatch<'a> {
    pub fn new(declaration: &'a Declaration, call: &'a RCall) -> Self {
        let matched = match declaration.matches_by_position() {
            true => match_arguments_by_position(declaration.signature(), call),
            false => match_arguments(declaration.signature(), call),
        };
        // A primitive that checks its arguments after evaluating them, such
        // as `c()`, evaluates every argument of a call that a closure with
        // its signature would reject, and then fails.
        let rejected = matched.is_rejected();
        let placement = if rejected && !declaration.matches_after_evaluation() {
            Placement::Rejected
        } else if rejected ||
            matched.has_unplaced_input() ||
            matched.forwards_dots() ||
            matched.has_unplaced_name()
        {
            Placement::Uncertain
        } else {
            Placement::Certain
        };
        Self {
            call,
            declaration,
            matched,
            placement,
        }
    }

    pub fn declaration(&self) -> &'a Declaration {
        self.declaration
    }

    pub fn matched(&self) -> &MatchedArguments<'a> {
        &self.matched
    }

    pub fn placement(&self) -> Placement {
        self.placement
    }

    pub fn is_rejected(&self) -> bool {
        self.placement == Placement::Rejected
    }

    /// Whether `ReturnEarly()` applies to these arguments. A rejected
    /// `return(1, 2)` is an error, not an early return. The caller must
    /// still check reachability and whether there is a return target.
    pub fn returns_early(&self) -> bool {
        self.declaration.has_return_early() && !self.is_rejected()
    }

    /// Whether the declaration's effects depend on placement (see
    /// [`Declaration::depends_on_placement()`]) and R may place the arguments
    /// differently than the match does. The scan then drops the source and
    /// assign effects and withholds values in every argument.
    pub fn is_misplaced(&self) -> bool {
        self.placement == Placement::Uncertain && self.declaration.depends_on_placement()
    }

    /// The uses this declaration adds for each argument in call order,
    /// each with whether it is looked up from the caller's frame. A rejected
    /// call adds none, but still has one entry per argument.
    pub fn argument_uses(
        &self,
        frames: &mut LookupFrames<'_>,
    ) -> impl Iterator<Item = ArgumentUses> + '_ {
        let lookups: SmallVec<[_; 2]> = match self.is_rejected() {
            true => SmallVec::new(),
            false => self
                .declaration
                .lookup_operations()
                .map(|(formal, lookup)| (formal, lookup.kind(), frames.reads_caller(self, lookup)))
                .collect(),
        };
        self.matched
            .arguments()
            .zip(self.matched.matches())
            .map(move |(argument, matched)| {
                let mut uses = ArgumentUses::new();
                let Some(value) = argument.value else {
                    return uses;
                };
                for &(formal, lookup, from_caller) in &lookups {
                    if !self.could_reach(argument, *matched, formal) {
                        continue;
                    }
                    let Some(usage) = argument_use(value, lookup) else {
                        continue;
                    };
                    match uses.iter_mut().find(|(known, _)| *known == usage) {
                        Some((_, known_from_caller)) => *known_from_caller |= from_caller,
                        None => uses.push((usage, from_caller)),
                    }
                }
                uses
            })
    }

    fn could_reach(
        &self,
        argument: MatchedArgument<'_>,
        matched: ArgumentMatch,
        formal: FormalRef,
    ) -> bool {
        let name = self.declaration.formal(formal).name();
        if self.placement == Placement::Certain {
            return argument.formal == Some(name);
        }
        // An unplaced pipe input or forwarded dots can shift positions.
        // They can't turn a named dots element into a match or redirect
        // an unambiguous name to a different formal. Only an exact name
        // with a value counts as filling the formal. A partial name
        // leaves it open.
        // That over-approximates, which is the cautious side: in
        // `lapply(..., FU = print, "source")` the string is still tried as a
        // function name.
        if argument.is_named {
            match matched {
                ArgumentMatch::Formal { index, .. } | ArgumentMatch::Duplicate { index } => {
                    return index == formal.index()
                },
                ArgumentMatch::Dots => return false,
                _ => {},
            }
        }
        // An empty named argument leaves the formal open to a position.
        !matches!(
            self.matched.get_with_kind(name),
            Some((_, MatchKind::Exact))
        )
    }

    pub(crate) fn operands(&self) -> CallOperands<'_> {
        CallOperands::new(self.declaration, &self.matched)
    }
}

fn argument_use(value: &AnyRExpression, lookup: Lookup) -> Option<ArgumentUse> {
    // Parentheses preserve a string's value but hide a symbol from match.fun().
    if matches!(value, AnyRExpression::RIdentifier(_)) {
        return (lookup == Lookup::MatchFun).then(|| ArgumentUse {
            site: value.clone(),
            kind: UseKind::Function,
        });
    }
    let site = strip_parentheses(value.clone());
    if !matches!(site, AnyRExpression::AnyRValue(AnyRValue::RStringValue(_))) {
        return None;
    }
    let kind = match lookup {
        Lookup::Get => UseKind::Value,
        Lookup::GetFunction | Lookup::MatchFun => UseKind::Function,
    };
    Some(ArgumentUse { site, kind })
}

#[cfg(test)]
mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RCall;
    use biome_rowan::AstNode;

    use super::ArgumentEffect;
    use super::ArgumentOrder;
    use super::CallMatch;
    use super::FrameReads;
    use super::JoinedUses;
    use super::LookupFrames;
    use super::Placement;
    use crate::builder::CallHead;
    use crate::effects::DeclaredResult;
    use crate::effects::ResolvedArgumentEffect;
    use crate::semantic_index::EvalEnv;
    use crate::semantic_index::EvalTiming;
    use crate::semantic_index::UseKind;
    use crate::semantic_index::UseKind::Function;
    use crate::semantic_index::UseKind::Value;
    use crate::stubs::bundled_declarations;
    use crate::stubs::parse_stub;

    const APPLY: &str = "function(X, FUN, ...) declare(oak({ MatchFun(.(FUN)) }))";

    #[test]
    fn argument_uses_follow_the_signature_in_call_order() {
        let source = &[("source", Function)][..];
        assert_uses(APPLY, r#"lapply(FUN = "source", X = "data")"#, &[
            source,
            &[],
        ]);
        assert_uses(APPLY, r#"lapply(xs, FU = "source")"#, &[&[], source]);
        assert_uses(APPLY, r#"lapply(X = xs, "source")"#, &[&[], source]);
        assert_uses(APPLY, r#"lapply(FUN = , xs, "source")"#, &[
            &[],
            &[],
            source,
        ]);
        assert_uses(APPLY, r#"lapply(1, "source", FU = paste)"#, &[&[], &[], &[
            ("paste", Function),
        ]]);
        assert_uses(APPLY, r#"lapply(xs, "\x46UN" = "\x73ource")"#, &[
            &[],
            source,
        ]);
    }

    #[test]
    fn argument_uses_distinguish_strings_and_bare_symbols() {
        let declaration = "function(x, y, z) declare(oak({ Get(.(x)); if (.(is.character(y))) GetFunction(.(y)); MatchFun(.(z)) }))";
        let strings: &[&[(&str, UseKind)]] =
            &[&[("a", Value)], &[("b", Function)], &[("c", Function)]];
        assert_uses(declaration, r#"f("a", "b", "c")"#, strings);
        assert_uses(declaration, r#"f(("a"), ("b"), ("c"))"#, strings);
        assert_uses(declaration, "f(a, b, c)", &[&[], &[], &[("c", Function)]]);
        assert_uses(declaration, "f((a), (b), (c))", &[&[], &[], &[]]);
        assert_uses(declaration, "f(a(), b$c, pkg::fun)", &[&[], &[], &[]]);
    }

    #[test]
    fn rejected_calls_add_no_argument_uses() {
        let declaration = "function(f) declare(oak({ MatchFun(.(f)) }))";
        assert_uses(declaration, r#"g("source", 1)"#, &[&[], &[]]);
        assert_uses(declaration, r#"g("source", extra = 1)"#, &[&[], &[]]);
        assert_uses(declaration, "g(f = source, f = print, ...)", &[
            &[],
            &[],
            &[],
        ]);
    }

    #[test]
    fn argument_uses_place_the_input_of_a_native_pipe() {
        let source = &[("source", Function)][..];
        let print = &[("print", Function)][..];
        assert_uses(APPLY, r#"files |> lapply("source")"#, &[&[], source]);
        assert_uses(APPLY, r#"xs |> lapply(FUN = print, "source")"#, &[
            &[],
            print,
            &[],
        ]);
        // R gives X to "source", so xs is the function.
        assert_uses(APPLY, r#"xs |> lapply(X = "source", print)"#, &[
            &[("xs", Function)],
            &[],
            &[],
        ]);
        assert_uses(APPLY, r#""source" |> lapply(xs, FUN = _)"#, &[&[], source]);
        assert_uses(APPLY, r#""source" |> lapply(xs)"#, &[&[], &[(
            "xs", Function,
        )]]);
    }

    #[test]
    fn uncertain_arguments_can_reach_only_open_formals() {
        let source = &[("source", Function)][..];
        let print = &[("print", Function)][..];
        assert_uses(APPLY, r#"xs %>% lapply(FUN = print, "source")"#, &[
            print,
            &[],
        ]);
        assert_uses(APPLY, r#"1 %>% lapply(paste, sep = "source")"#, &[
            &[("paste", Function)],
            &[],
        ]);
        assert_uses(APPLY, r#"files %>% lapply("source")"#, &[source]);
        assert_uses(APPLY, r#"xs %>% lapply(X = "source", print)"#, &[
            &[],
            print,
        ]);
        assert_uses(APPLY, r#"lapply(..., "source")"#, &[&[], source]);
        assert_uses(APPLY, r#"lapply(..., FUN = print, "source")"#, &[
            &[],
            print,
            &[],
        ]);
        assert_uses(APPLY, r#"lapply(..., FUN = , "source")"#, &[
            &[],
            &[],
            source,
        ]);
        assert_uses(APPLY, r#"lapply(..., FU = print, "source")"#, &[
            &[],
            print,
            source,
        ]);
        assert_uses(APPLY, r#"lapply(..., X = "source", sep = "source")"#, &[
            &[],
            &[],
            &[],
        ]);
    }

    #[test]
    fn uncertain_argument_uses_include_each_kind_once() {
        let declaration = "function(x, y, z) declare(oak({ Get(.(x)); if (.(is.character(y))) GetFunction(.(y)); MatchFun(.(z)) }))";
        assert_uses(declaration, r#"f(..., "a")"#, &[&[], &[
            ("a", Value),
            ("a", Function),
        ]]);
        assert_uses(declaration, r#"f(..., x = "a", "b")"#, &[
            &[],
            &[("a", Value)],
            &[("b", Function)],
        ]);
    }

    /// The index records a subset of what the writer check probes, so a
    /// published lookup is always probed. Placement and agreement only
    /// decide which probed uses the index records, and how certainly.
    #[test]
    fn published_lookups_are_probed() {
        let table = bundled_declarations();
        let Some(lapply) = table.lookup_declaration("base", "lapply") else {
            panic!("Missing lapply")
        };
        let Some(do_call) = table.lookup_declaration("base", "do.call") else {
            panic!("Missing do.call")
        };
        let Some(get) = table.lookup_declaration("base", "get") else {
            panic!("Missing get")
        };
        for (source, candidates, expected) in [
            // (published site, possible) for one or more candidates. A
            // candidate without a declaration adds nothing.
            (r#"lapply(xs, "f")"#, vec![Some(lapply)], vec![(
                "\"f\"", false,
            )]),
            (r#"lapply(xs, "f")"#, vec![Some(lapply), None], vec![(
                "\"f\"", true,
            )]),
            (r#"lapply(xs, "f")"#, vec![None], vec![]),
            ("lapply(xs, f)", vec![Some(lapply)], vec![("f", false)]),
            ("lapply(xs, (f))", vec![Some(lapply)], vec![]),
            (r#"lapply(xs, FU = "f")"#, vec![Some(lapply)], vec![(
                "\"f\"", false,
            )]),
            (r#"lapply(FUN = , xs, "f")"#, vec![Some(lapply)], vec![(
                "\"f\"", false,
            )]),
            (r#"lapply(1, "f", FU = paste)"#, vec![Some(lapply)], vec![(
                "paste", false,
            )]),
            (r#"files |> lapply("f")"#, vec![Some(lapply)], vec![(
                "\"f\"", false,
            )]),
            (r#""f" |> lapply(xs, FUN = _)"#, vec![Some(lapply)], vec![(
                "\"f\"", false,
            )]),
            (r#"xs |> lapply(attr, "f")"#, vec![Some(lapply)], vec![(
                "attr", false,
            )]),
            // Unproven placement: probed, not published.
            (r#"files %>% lapply("f")"#, vec![Some(lapply)], vec![]),
            (r#"xs %>% lapply(attr, "f")"#, vec![Some(lapply)], vec![]),
            (r#"lapply(xs, print, "f", ...)"#, vec![Some(lapply)], vec![]),
            // Rejected: neither probed nor published.
            (
                r#"do.call("f", list(), extra = 1)"#,
                vec![Some(do_call)],
                vec![],
            ),
            (r#"do.call("f", args)"#, vec![Some(do_call)], vec![(
                "\"f\"", false,
            )]),
            ("do.call(f, args)", vec![Some(do_call)], vec![]),
            // `Get` lookups are probed only.
            (r#"get("x")"#, vec![Some(get)], vec![]),
        ] {
            let parsed = parse(source, RParserOptions::default());
            let Some(call) = parsed.tree().syntax().descendants().find_map(RCall::cast) else {
                panic!("Missing call")
            };
            let uses = JoinedUses::new(
                &call,
                candidates,
                &mut LookupFrames::compared(bundled_declarations(), &FrameReads::default(), true),
            );
            let probed: Vec<_> = uses.probed().collect();
            let mut published = Vec::new();
            for (usage, possible) in uses.published() {
                assert!(probed.contains(&usage));
                published.push((usage.site.syntax().text_trimmed().to_string(), possible));
            }
            let expected: Vec<_> = expected
                .into_iter()
                .map(|(site, possible)| (site.to_string(), possible))
                .collect();
            assert_eq!((source, published), (source, expected));
        }
    }

    fn assert_uses(declaration: &str, source: &str, expected: &[&[(&str, UseKind)]]) {
        let stub = parse(&format!("f <- {declaration}"), RParserOptions::default());
        let stub = parse_stub(&stub.tree());
        assert!(stub.diagnostics().is_empty());
        let Some(declaration) = stub.declaration("f") else {
            panic!("Missing declaration")
        };
        let parsed = parse(source, RParserOptions::default());
        assert!(!parsed.has_errors());
        let Some(call) = parsed.tree().syntax().descendants().find_map(RCall::cast) else {
            panic!("Missing call")
        };
        let matched = CallMatch::new(declaration, &call);
        let arguments: Vec<_> = matched
            .argument_uses(&mut LookupFrames::compared(
                bundled_declarations(),
                &FrameReads::default(),
                true,
            ))
            .collect();
        assert_eq!(arguments.len(), expected.len());
        for (uses, expected) in arguments.into_iter().zip(expected) {
            let heads: Vec<_> = uses
                .into_iter()
                .map(|(usage, _)| CallHead::from(usage))
                .collect();
            let actual: Vec<_> = heads
                .iter()
                .map(|head| match head {
                    CallHead::Bare { name, kind, .. } => (&**name, *kind),
                    _ => panic!("Expected a bare name in `{source}`"),
                })
                .collect();
            assert_eq!(actual, *expected);
        }
    }

    #[test]
    fn uncertain_placement_is_not_an_absent_result_rule() {
        let parsed = parse("f(...)", RParserOptions::default());
        let Some(call) = parsed.tree().syntax().descendants().find_map(RCall::cast) else {
            panic!("Missing call")
        };
        let matched = |name| {
            let Some(declaration) = bundled_declarations().lookup_declaration("base", name) else {
                panic!("Missing declaration for {name}")
            };
            CallMatch::new(declaration, &call)
        };
        for name in ["c", "environment"] {
            assert!(matches!(
                matched(name).declared_result(|_| None),
                DeclaredResult::Withheld
            ));
        }
        assert!(matches!(
            matched("with").declared_result(|_| None),
            DeclaredResult::NoRule
        ));
    }

    #[test]
    fn ordinary_join_keeps_a_competing_catch_in_either_order() {
        let evaluated = |env, elsewhere| ArgumentEffect {
            effect: Some(ResolvedArgumentEffect::EvalQ {
                env,
                timing: EvalTiming::Eager,
            }),
            elsewhere,
            ..ArgumentEffect::default()
        };
        let join = |first: &ArgumentEffect, others: &[&ArgumentEffect]| {
            let mut joined = first.clone();
            for other in others {
                joined.join_treatment(other);
            }
            (
                joined.effect.is_none(),
                joined.uncertain,
                joined.competitor_catches_return,
            )
        };
        let ordinary = ArgumentEffect::default();
        // The candidates agree on the frame but not on who catches `return()`.
        let current = evaluated(EvalEnv::Current, false);
        assert_eq!(join(&current, &[&ordinary]), (true, false, true));
        assert_eq!(join(&ordinary, &[&current]), (true, false, true));
        // Another ordinary candidate can't rule out the earlier catch.
        assert_eq!(join(&current, &[&ordinary, &ordinary]), (true, false, true));
        assert_eq!(join(&ordinary, &[&current, &ordinary]), (true, false, true));
        // Disagreement about the frame or evaluation order also makes the
        // treatment uncertain, independently of who catches `return()`.
        let nested = evaluated(EvalEnv::Nested, false);
        let unplaced = evaluated(EvalEnv::Nested, true);
        let reordered = ArgumentEffect {
            order: ArgumentOrder::AfterEnvironment,
            ..current.clone()
        };
        assert_eq!(join(&ordinary, &[&nested]), (true, true, true));
        assert_eq!(join(&ordinary, &[&unplaced]), (true, true, true));
        assert_eq!(join(&ordinary, &[&reordered]), (true, true, true));
        // If Oak indexes the block, the block itself records the catch.
        assert_eq!(join(&nested, &[&ordinary]), (false, true, false));
        assert_eq!(join(&ordinary, &[&ordinary]), (true, false, false));
    }

    #[test]
    fn return_places_one_argument_whatever_its_tag() {
        let Some(declaration) = bundled_declarations().lookup_declaration("base", "return") else {
            panic!("Missing declaration for return")
        };
        assert!(declaration.matches_by_position());
        // Matching ignores the tag, but `is_named` still reports it.
        for (source, operand, named) in [
            ("return()", None, vec![]),
            ("return(x)", Some("x"), vec![false]),
            ("return(value = x)", Some("x"), vec![true]),
            ("return(result = g(x))", Some("g(x)"), vec![true]),
            (r#"return("label" = x)"#, Some("x"), vec![true]),
            ("base::return(x = x)", Some("x"), vec![true]),
        ] {
            let call = first_call(source);
            let matched = CallMatch::new(declaration, &call);
            assert!(!matched.is_rejected());
            let value = matched
                .matched
                .get("value")
                .map(|value| value.syntax().text_trimmed().to_string());
            assert_eq!((source, value.as_deref()), (source, operand));
            let tags: Vec<_> = matched
                .matched
                .arguments()
                .map(|argument| argument.is_named)
                .collect();
            assert_eq!((source, tags), (source, named));
        }
        // R counts an empty tagged argument as a slot and rejects a
        // second argument before evaluating either. Alone, the empty
        // argument is an error when R evaluates it, unlike `return()`.
        for source in [
            "return(x, y)",
            "return(x, )",
            "return(x, extra = y)",
            "return(value = , x)",
            "return(value = )",
            "return(result = )",
        ] {
            assert_eq!(
                (
                    source,
                    CallMatch::new(declaration, &first_call(source)).is_rejected()
                ),
                (source, true)
            );
        }
        // `return()` counts `...` as one argument even when the dots are
        // empty, so a second argument is an error before R forces `x`.
        // With or without a tag, evaluating `...` alone is also an error,
        // even if the dots hold one value.
        for source in [
            "return(..., x)",
            "return(x, ...)",
            "return(...)",
            "return(value = ...)",
            "return(`...`)",
            r"return(`\x2e..`)",
            "return(value = `...`)",
        ] {
            let call = first_call(source);
            let matched = CallMatch::new(declaration, &call);
            assert_eq!((source, matched.is_rejected()), (source, true));
            assert!(!matched.matched.forwards_dots());
        }
    }

    #[test]
    fn closures_match_tags() {
        // The same signature without `ReturnEarly()` describes a closure.
        let stub = parse(
            "f <- function(value = NULL) declare(oak({ MatchFun(.(value)) }))",
            RParserOptions::default(),
        );
        let stub = parse_stub(&stub.tree());
        let Some(declaration) = stub.declaration("f") else {
            panic!("Missing declaration")
        };
        assert!(!declaration.matches_by_position());
        assert!(CallMatch::new(declaration, &first_call("f(params = x)")).is_rejected());
        // A closure expands a written `...`, which may supply nothing.
        for source in ["f(..., x)", "f(`...`, x)", "f(value = `...`, x)"] {
            let call = first_call(source);
            let matched = CallMatch::new(declaration, &call);
            assert_eq!(
                (source, matched.placement()),
                (source, Placement::Uncertain)
            );
            assert!(matched.matched.forwards_dots());
        }
    }

    fn first_call(source: &str) -> RCall {
        let parsed = parse(source, RParserOptions::default());
        assert!(!parsed.has_errors());
        let Some(call) = parsed.tree().syntax().descendants().find_map(RCall::cast) else {
            panic!("Missing call")
        };
        call
    }
}
