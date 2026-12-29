//! What the scan decides about one written call. The walk consumes the record.
//! The scan reads back only the argument decisions of calls it has finished
//! (see [`replacement_root()`]).

use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use aether_syntax::RIdentifier;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::call::evaluated_call;
use oak_core::call::CallView;
use oak_core::syntax_ext::is_pipe_placeholder;
use oak_core::syntax_ext::modified_expression;
use rustc_hash::FxHashMap;
use url::Url;

use crate::effects::AssignBinding;
use crate::effects::FrameReads;
use crate::effects::QuoteHole;
use crate::effects::ResolvedArgumentEffect;
use crate::resolver::ExportFact;
use crate::semantic_index::builder::attaches::OperationInput;
use crate::semantic_index::builder::control::ActualPlacement;
use crate::semantic_index::builder::control::Evaluation;
use crate::semantic_index::builder::control::ReturnBoundary;
use crate::semantic_index::builder::control::Transfer;
use crate::semantic_index::builder::control::Treatment;
use crate::semantic_index::builder::invocation::InvocationRecord;
use crate::semantic_index::builder::invocation::ObservedImport;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::CalleeContinuation;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::PathCoverage;

/// The walk takes the scan's whole record before visiting the arguments
/// so it knows which expressions to index and where. `apply_call_effects()`
/// applies the call's own effects only after the arguments' writes.
///
/// - `arguments`: the per-argument evaluation effects the call resolved to,
///   filled in flow order and consumed once by the walk.
/// - `attach`: the package a `library()`/`require()` call attaches, recognized
///   shadow-aware on the resolve path. The walk reads it back to emit a scoped
///   `SemanticCall::Attach`.
/// - `source`: one entry per resolved file in load order, plus an entry for
///   each unresolved path in its original position.
/// - `assign`: the bindings `assign()`-like calls create in the current scope.
/// - `lookups`: the function lookups the callee adds at its arguments, taken
///   once by the walk.
#[derive(Default)]
pub(in crate::semantic_index::builder) struct CallRecord {
    pub(in crate::semantic_index::builder) continuation: CalleeContinuation,
    pub(in crate::semantic_index::builder) arguments: ArgumentEffects,
    pub(in crate::semantic_index::builder) attach: Option<(AttachedPackage, Option<PathCoverage>)>,
    pub(in crate::semantic_index::builder) source: Vec<SourcedFile>,
    /// All targets of a load-time `source()` call share this attach input.
    pub(in crate::semantic_index::builder) operation_input: Option<OperationInput>,
    pub(in crate::semantic_index::builder) single_file: bool,
    /// Where the scan placed the code of a resolved `source()` call, so the
    /// walk binds its imports in the same frame.
    pub(in crate::semantic_index::builder) destination: Option<SourceDestination>,
    pub(in crate::semantic_index::builder) assign: Vec<(AssignBinding, Option<PathCoverage>)>,
    pub(in crate::semantic_index::builder) lookups: Vec<PublishedLookup>,
    /// The environment arguments read to decide where the lookups read.
    pub(in crate::semantic_index::builder) frame_reads: FrameReads,
    /// Whether the call may or must leave its target after its arguments
    /// and other effects. The walk uses the scan's decision even in dead
    /// code.
    pub(in crate::semantic_index::builder) return_early: Option<Transfer>,
    /// Only a live call with a return target depends on the selected
    /// callee's early return. Use this flag, not `return_early`, to record
    /// the `CalleeUsage::Effects` dependency.
    pub(in crate::semantic_index::builder) transfers_control: bool,
    /// The effects of a known helper the scan evaluated at this call,
    /// for the walk to apply here. Taken once by the walk.
    pub(in crate::semantic_index::builder) invocation: Option<Box<InvocationRecord>>,
    /// The files that evaluations of the enclosing helper sourced at this
    /// `source()` call, or under the helper they entered at this call, and
    /// the scan added as possible imports (see `scan_observed_imports()`).
    pub(in crate::semantic_index::builder) observed_imports: Vec<ObservedImport>,
}

impl CallRecord {
    pub(in crate::semantic_index::builder) fn consumes_effects(&self) -> bool {
        consumes_effects(self.attach.is_some(), &self.source, self.transfers_control)
    }
}

/// Whether a call's decision relied on its callee's own effects: an
/// attach, a `source()`, or a transfer of control. A sourcing file that
/// masks the callee can undo each: if it masks `return()` with an
/// ordinary function, code the scan treated as unreachable may run.
///
/// The walk asks this of a finished [`CallRecord`]. The scan asks it while
/// the call's facts are still local, for `record_effect_dependency()`.
pub(in crate::semantic_index::builder) fn consumes_effects(
    attached: bool,
    source: &[SourcedFile],
    transfers_control: bool,
) -> bool {
    attached || !source.is_empty() || transfers_control
}

/// A function lookup at an argument with proven placement, from
/// [`JoinedUses::published()`], for the walk to record. The site is the bare
/// identifier or the string, without parentheses.
///
/// [`JoinedUses::published()`]: crate::effects::JoinedUses::published
pub(in crate::semantic_index::builder) struct PublishedLookup {
    pub(in crate::semantic_index::builder) name: String,
    pub(in crate::semantic_index::builder) site: TextRange,
    pub(in crate::semantic_index::builder) possible: bool,
}

/// A second visit must not mistake a consumed decision for ordinary evaluation.
#[derive(Default)]
pub(in crate::semantic_index::builder) enum ArgumentEffects {
    #[default]
    Ordinary,
    /// The scan's decision for each argument, in call order.
    Scanned(Vec<Actual>),
    Walked,
}

/// Where the scan and walk place the imports of a resolved `source()` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::semantic_index::builder) enum SourceDestination {
    /// The scanned frame: `source(local = TRUE)`, or a global `source()`
    /// evaluated at the top level of the file.
    Current,
    /// A global `source()` inside an eager block of a standalone script
    /// writes to the script's frame, even if the block is disputed.
    FileFrame,
    /// A global `source()` in a function body of a standalone script, with
    /// only eager blocks in between, writes to the global frame when the
    /// body runs. The body's analysis tracks that frame as its inherited
    /// frame. The walk records the imports in the body's private view of
    /// the global frame, not in the script's flow (see `GlobalView`).
    DeferredGlobal,
    /// The scan can't locate the global environment from here, as in a
    /// lazy NSE body or a package file's `local()` block. It records the
    /// imports in the current frame without trusting their values.
    Untracked,
}

/// One entry per file, with the original `source()` path. Files from the
/// same directory share that path. If no file resolves, the scan keeps one
/// entry with `target` set to `None` for diagnostics.
pub(in crate::semantic_index::builder) struct SourcedFile {
    pub(in crate::semantic_index::builder) coverage: Option<PathCoverage>,
    pub(in crate::semantic_index::builder) path: String,
    pub(in crate::semantic_index::builder) target: Option<SourcedTarget>,
}

/// The part of a [`SourceResolution`] the walk needs. Only the scan uses
/// the file's constants and write summary.
///
/// [`SourceResolution`]: crate::resolver::SourceResolution
pub(in crate::semantic_index::builder) struct SourcedTarget {
    pub(in crate::semantic_index::builder) url: Url,
    /// Each export's coverage at the `source()` call, not at the end of the
    /// sourced file.
    pub(in crate::semantic_index::builder) exports: Vec<(String, Option<PathCoverage>)>,
    /// Only exports that a bare call can skip in the destination frame.
    pub(in crate::semantic_index::builder) callees: FxHashMap<String, ExportFact<CalleeKind>>,
    /// Attach occurrences in load order, including repeated packages.
    pub(in crate::semantic_index::builder) attaches: Vec<AttachedPackage>,
}

/// A package and the evaluation that attaches it. The name alone doesn't
/// identify the attach, since one call can attach a package several times.
#[derive(Clone)]
pub(in crate::semantic_index::builder) struct AttachedPackage {
    // A helper's record holds one pair per attach. On 64-bit targets the
    // pair takes 24 bytes with `Box<str>` and 32 with `String`.
    pub(in crate::semantic_index::builder) package: Box<str>,
    pub(in crate::semantic_index::builder) occurrence: AttachOccurrence,
}

/// The selected treatment for one actual, including whether the evaluation
/// could take place outside the frame selected for indexing.
pub(in crate::semantic_index::builder) struct Actual {
    pub(in crate::semantic_index::builder) uncertain: bool,
    pub(in crate::semantic_index::builder) delayed_value: bool,
    /// See [`ArgumentEffect::unplaced`].
    ///
    /// [`ArgumentEffect::unplaced`]: crate::effects::ArgumentEffect::unplaced
    pub(in crate::semantic_index::builder) unplaced: bool,
    /// Visit this inert argument before the code it places.
    pub(in crate::semantic_index::builder) before_code: bool,
    pub(in crate::semantic_index::builder) effect: Option<ResolvedArgumentEffect>,
    pub(in crate::semantic_index::builder) placement: ActualPlacement,
    /// See `ArgumentEffect::competitor_catches_return`.
    pub(in crate::semantic_index::builder) competitor_catches_return: bool,
    /// See `ArgumentEffect::also_captured`.
    pub(in crate::semantic_index::builder) also_captured: bool,
}

impl Actual {
    pub(in crate::semantic_index::builder) fn treatment(&self) -> Treatment {
        Treatment {
            placement: self.placement,
            also_captured: self.also_captured,
        }
    }

    pub(in crate::semantic_index::builder) fn evaluation(
        &self,
        env: EvalEnv,
        timing: EvalTiming,
    ) -> Evaluation {
        Evaluation::evalq(env, timing, self.uncertain, self.placement)
    }

    /// After `if (k) evalq <- identity`, a `return()` in the argument
    /// ends the evaluation under `base::evalq()` but leaves the enclosing
    /// target under `identity()`. Both passes keep both destinations,
    /// regardless of which treatment supplies the scope or where the
    /// argument runs. An unidentified environment alone doesn't make the
    /// argument ordinary.
    pub(in crate::semantic_index::builder) fn return_boundary(&self) -> ReturnBoundary {
        match &self.effect {
            None if self.competitor_catches_return => ReturnBoundary::Disputed,
            None | Some(ResolvedArgumentEffect::Quote { .. }) => ReturnBoundary::Passes,
            Some(ResolvedArgumentEffect::EvalQ {
                timing: EvalTiming::Eager,
                ..
            }) if self.uncertain => ReturnBoundary::Disputed,
            // A deferred body has its own target. It can run after the
            // enclosing evaluation has ended.
            Some(ResolvedArgumentEffect::EvalQ { .. }) => ReturnBoundary::Catches,
        }
    }

    /// The scan can use the visit's result only if all candidates treat
    /// the argument as ordinary and Oak places it at this call.
    pub(in crate::semantic_index::builder) fn supplies_operand(&self) -> bool {
        !self.uncertain &&
            !self.delayed_value &&
            self.effect.is_none() &&
            self.placement == ActualPlacement::Selected
    }

    /// Under the selected callee, neither quoted code nor a deferred body
    /// runs at the call, so neither pass visits a `return()` in it as part
    /// of the enclosing evaluation. Only the holes of a quote run during
    /// the call, and each catches its own `return()`.
    pub(in crate::semantic_index::builder) fn is_unvisited_at_call(&self) -> bool {
        matches!(
            self.effect,
            Some(
                ResolvedArgumentEffect::Quote { .. } |
                    ResolvedArgumentEffect::EvalQ {
                        timing: EvalTiming::Lazy,
                        ..
                    }
            )
        )
    }

    /// The expressions that `call` supplies ([`CallView::arguments()`]), each
    /// with its decision. `actuals` has one decision per supplied argument, in
    /// the same order.
    ///
    /// Both passes visit inert environments first: even a name must see the
    /// bindings and attached packages from before the block runs.
    pub(in crate::semantic_index::builder) fn in_order<'a>(
        call: &'a CallView,
        actuals: &'a [Self],
    ) -> impl Iterator<Item = (AnyRExpression, &'a Self)> + 'a {
        assert_eq!(
            call.arguments().count(),
            actuals.len(),
            "missing argument treatment"
        );
        let passes: &[bool] = if actuals.iter().any(|actual| actual.before_code) {
            &[true, false]
        } else {
            &[false]
        };
        passes.iter().flat_map(move |&early| {
            call.arguments()
                .zip(actuals)
                .filter(move |(_, actual)| actual.before_code == early)
                .filter_map(|(supplied, actual)| Some((supplied.expression()?, actual)))
        })
    }
}

/// The variable that a replacement write modifies: `x` in `x$a <- v` and
/// `names(x)[2] <- v`. R reads it before it runs any call of the target.
pub(in crate::semantic_index::builder) struct ReplacementRoot {
    pub(in crate::semantic_index::builder) identifier: RIdentifier,
    /// Whether a call captures the root, as in `names(quote(x)) <- v`.
    /// If so, walking the target skips the root, so the assignment must
    /// record its own read.
    pub(in crate::semantic_index::builder) is_captured: bool,
}

/// Return the root identifier for which Oak records a replacement
/// definition. The scan and walk share this rule so their bindings agree.
/// Callers exclude `<<-` forms, which record no replacement definition.
///
/// Consumers find preceding bindings through the root's use, so the walk
/// must store that use, with its scope, in the definition.
///
/// Return `None` for targets such as:
///
/// - `"x"[1] <- v`, an error in R, and `_[1] <- v`, which R rejects.
/// - `local(x)[1] <- v`, where the position of `x` belongs to a child
///   scope. A use in the current scope couldn't be found from there.
/// - `bquote(.(x))[1] <- v`, where Oak records the use of `x` in the
///   hole but no replacement definition.
///
/// Inspect `target` after the scan records its argument effects and before
/// the walk consumes them in `take_call_record()`.
pub(in crate::semantic_index::builder) fn replacement_root(
    target: &AnyRExpression,
    call_records: &FxHashMap<TextRange, CallRecord>,
) -> Option<ReplacementRoot> {
    let mut modified = target.clone();
    let mut captured_holes = None;
    loop {
        let effect =
            evaluated_call(&modified).and_then(|call| first_argument_effect(&call, call_records));
        match effect {
            None |
            Some(ResolvedArgumentEffect::EvalQ {
                env: EvalEnv::Current,
                timing: EvalTiming::Eager,
            }) => {},
            Some(ResolvedArgumentEffect::EvalQ { .. }) => return None,
            // The scan visits only the holes of a captured argument, so
            // a nested capture with a record must be inside a hole.
            Some(ResolvedArgumentEffect::Quote { holes }) => captured_holes = Some(holes),
        }
        match modified_expression(&modified) {
            Some(operand) => modified = operand?,
            None => break,
        }
    }
    let identifier = match modified {
        placeholder if is_pipe_placeholder(&placeholder) => return None,
        AnyRExpression::RIdentifier(root) => root,
        _ => return None,
    };
    let range = identifier.syntax().text_trimmed_range();
    let in_hole = captured_holes.into_iter().flatten().any(|hole| {
        let (QuoteHole::Eager(code) | QuoteHole::Possible(code)) = hole;
        code.syntax().text_trimmed_range().contains_range(range)
    });
    if in_hole {
        return None;
    }
    Some(ReplacementRoot {
        identifier,
        is_captured: captured_holes.is_some(),
    })
}

fn first_argument_effect<'a>(
    call: &RCall,
    call_records: &'a FxHashMap<TextRange, CallRecord>,
) -> Option<&'a ResolvedArgumentEffect> {
    call_records
        .get(&call.syntax().text_trimmed_range())
        .and_then(|record| match &record.arguments {
            ArgumentEffects::Ordinary => None,
            ArgumentEffects::Scanned(actuals) => actuals.first(),
            ArgumentEffects::Walked => {
                stdext::debug_panic!("Replacement target inspected after the walk");
                None
            },
        })
        .and_then(|actual| actual.effect.as_ref())
}
