//! The scan evaluates a known helper at its call. The walk indexes the
//! body at its definition, so at the call it needs a record of the effects
//! that reach beyond the helper's frame.
//!
//! The record includes attaches and global `source()` calls. Even when the
//! caller doesn't receive a file's imports, the packages it attaches still
//! reach the search path. The walk emits the operations once, in order, and
//! then sets the caller's flow from the writes the scan tracked for each
//! name (see [`WriteOrigins`]).

#[cfg(feature = "testing")]
use std::cell::Cell;
#[cfg(feature = "testing")]
use std::marker::PhantomData;
use std::rc::Rc;

use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use aether_syntax::RFunctionDefinition;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use indexmap::IndexMap;
use indexmap::IndexSet;
use rustc_hash::FxBuildHasher;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;
use url::Url;

use super::attaches::OperationInput;
use super::records::AttachedPackage;
use super::records::SourceDestination;
use super::records::SourcedFile;
use super::scan::frame_identity;
use super::scan::ActualValue;
use super::scan::BoundFormal;
use super::scan::FlowValue;
use super::scan::ResultUse;
use super::scan::VisitedOperands;
use super::walk::EmittedExports;
use super::walk::EmittedFile;
use super::walk::ImportOwner;
use super::CallHead;
use super::KnownFunction;
use super::SemanticIndexBuilder;
use crate::effects::CalleeResolution;
use crate::effects::DroppedAttach;
use crate::effects::EvaluatedLookup;
use crate::effects::FrameReads;
use crate::effects::Lookups;
use crate::effects::ObservedCallee;
use crate::resolver::ImportsResolver;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::AttachRegion;
use crate::semantic_index::CalleeDependency;
use crate::semantic_index::CalleeSite;
use crate::semantic_index::CalleeUsage;
use crate::semantic_index::DefinitionId;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::ResourceDenial;
use crate::semantic_index::ResourceLimit;
use crate::semantic_index::ScopeId;
use crate::semantic_index::SourceRank;
use crate::semantic_index::UseKind;
use crate::signature::map_formals;
use crate::signature::match_arguments;
use crate::signature::Signature;
use crate::use_def_map::HelperWriteId;
use crate::use_def_map::HelperWrites;
use crate::use_def_map::WriteFlow;
use crate::use_def_map::WriteOrigins;
use crate::use_def_map::WritePosition;
use crate::use_def_map::WriteRank;
use crate::value_eval::CalleeImport;

type FxIndexMap<K, V> = IndexMap<K, V, FxBuildHasher>;
type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

/// The evaluation the scan is running, with its scratch state. Nothing here
/// outlives the evaluation except what [`InvocationRecord`] keeps.
pub(super) struct ActiveInvocation {
    ops: Vec<EffectOpKind>,
    writes: HelperWrites,
    /// The helpers being evaluated, outermost first.
    active: Vec<ActiveEntry>,
    /// The lookups the evaluation consumed, for the file's records.
    consumed: ConsumedLookups,
}

/// The operations of one invocation in the order the scan made them, and
/// the writes that reach the helper's exit and its ranked `source()` calls.
///
/// A helper and all helpers entered while scanning its body share one
/// record. The walk replays their operations at the outer call.
pub(super) struct InvocationRecord {
    pub(super) ops: Vec<EffectOpKind>,
    origins: WriteOrigins,
    /// The attach occurrences the helper added to the chosen order that are
    /// still in it where the helper returns. Only the part of the order
    /// after body entry is kept: the order at entry is a prefix of the
    /// order on every path through the body, and replay asks only about
    /// the helper's own attaches. Any other attach made by the helper holds
    /// only on some paths. Where an inner branch ended is a body offset,
    /// which means nothing at the outer call, so its region becomes
    /// unknown.
    chosen_at_exit: FxHashSet<AttachOccurrence>,
}

impl InvocationRecord {
    /// The imports into the frame the call imports into, the file frame of
    /// a script or the calling body's global view, that may supply their
    /// name at the helper's exit, as `(file, name)`. An import that a later
    /// one replaced on every path is left out.
    pub(super) fn exit_imports(&self) -> FxHashSet<(&Url, &str)> {
        self.origins.exit_imports().collect()
    }
}

/// A helper body being evaluated.
struct ActiveEntry {
    /// The range of the function literal, to refuse entering it again.
    literal: TextRange,
    body: TextRange,
}

/// The import lookups an evaluation consumed, as owned evidence that
/// outlives the scratch records (see [`CalleeDependency::evaluated_at()`]).
/// A lookup made by an evaluation is kept only if it saw the attaches its
/// outer call entered the helper with (see `sees_entry_attaches()`).
#[derive(Default)]
struct ConsumedLookups {
    /// The outer call, not the call whose head the body looked up.
    call: TextRange,
    /// The attaches at the start of the outer call, excluding any made
    /// by its arguments.
    entry_attaches: OperationInput,
    /// Each lookup retains the outer call where it ran, even if a
    /// different evaluation consumed its result.
    in_body: Vec<CalleeDependency>,
    /// Lookups made outside any evaluation that produced values the helper
    /// consumes. They're recorded at their original sites, just as a direct
    /// use would record them.
    produced_outside: Vec<CalleeImport>,
}

/// Callees and imports observed across evaluations of one call in a
/// helper's body.
#[derive(Default)]
pub(super) struct CallObservations {
    /// Each distinct callee that evaluations selected at a call with
    /// arguments, in the order first selected. The body's own scan matches
    /// each against the written call, so the first that accepts the call
    /// supplies the representative treatment.
    pub(super) callees: Vec<ObservedCallee>,
    /// Dropped attaches in the body that challenged an observed callee and
    /// supply a declaration. An attach can explain an ambiguity in the
    /// body's own scan only if that scan also considers the function it
    /// supplies (see [`CalleeResolution::explain_attach_dispute()`]).
    pub(super) witnesses: Vec<DroppedAttach>,
    /// The files that evaluations sourced at this call into the global
    /// frame or into a frame with a written identity, each once per frame,
    /// in the order first sourced. At a call that entered a helper, the
    /// files whose global imports reach that helper's exit, in the order
    /// first seen there, with the names that reach it in some evaluation.
    /// The body's own scan adds them as possible imports (see
    /// `scan_observed_imports()`).
    pub(super) imports: FxIndexMap<ObservedFile, Rc<FxIndexSet<String>>>,
}

impl CallObservations {
    fn add_callee(&mut self, callee: ObservedCallee) {
        if !self.callees.iter().any(|seen| seen.is_same_choice(&callee)) {
            self.callees.push(callee);
        }
    }
}

/// At a given call, the same file counts once per destination frame.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct ObservedFile {
    pub(super) frame: ObservedFrame,
    pub(super) url: Url,
}

/// The names imported from one file, in the order first observed. At a
/// helper call, a name counts only if it reaches the helper's exit in at
/// least one evaluation.
pub(super) struct ObservedImport {
    pub(super) file: ObservedFile,
    pub(super) names: Rc<FxIndexSet<String>>,
}

impl ObservedImport {
    /// Omit names the body's own scan already imports from this file into
    /// the global frame. Keep private imports even if the same name also
    /// reaches the global frame. Return `None` if no names remain.
    pub(super) fn without_global(
        file: &ObservedFile,
        names: &Rc<FxIndexSet<String>>,
        imported: &FxHashSet<(&Url, &str)>,
    ) -> Option<Self> {
        let replaced = |name: &String| {
            file.frame == ObservedFrame::Global && imported.contains(&(&file.url, name.as_str()))
        };
        let names = if names.iter().any(replaced) {
            Rc::new(
                names
                    .iter()
                    .filter(|name| !replaced(name))
                    .cloned()
                    .collect(),
            )
        } else {
            Rc::clone(names)
        };
        (!names.is_empty()).then(|| Self {
            file: file.clone(),
            names,
        })
    }
}

/// The frame an evaluation sourced an observed file into, as the body's
/// own scan can place it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ObservedFrame {
    /// At the helper call, the import goes to the script's file frame
    /// ([`SourceDestination::FileFrame`]) or the calling body's global view
    /// ([`SourceDestination::DeferredGlobal`]). The helper's own scan
    /// places it in the helper's global view in either case.
    Global,
    /// The frame with this written identity (see
    /// `current_frame_identity()`).
    Private(TextRange),
}

pub(super) enum EffectOpKind {
    /// One attach for `library()`, or all the attaches in load order for
    /// `source()` into a private or untracked frame. Replay forwards these
    /// attaches to the caller but not the files' imports. If the frame is
    /// untracked, the imports may still be visible to the caller at runtime.
    Attach(SmallVec<[AttachedPackage; 1]>),
    /// A resolved `source()` into the global frame: the file frame of a
    /// script, or the global view of the function body that calls the
    /// helper (`SourceDestination::DeferredGlobal`). Its targets share one
    /// operation and one attach input. `rank` pairs a load-time call with
    /// the writes that reach it. A call in a loop of the body doesn't start
    /// the writes after a direct call, as a call in a loop the walk visits
    /// doesn't.
    Source {
        files: Vec<EmittedFile>,
        input: Option<OperationInput>,
        single_file: bool,
        destination: SourceDestination,
        in_loop: bool,
        rank: Option<WriteRank>,
    },
    /// A `<<-` to `name` at `range`, evaluated where it runs in the
    /// helper's body rather than in an exit hook. The walk records the
    /// assignment where the helper is defined, as a deferred write that a
    /// later ordered write or import replaces. The call makes it possible
    /// again after the writes that precede it here, so an import the helper
    /// makes before the assignment doesn't hide it.
    DeferredWrite {
        write: HelperWriteId,
        name: String,
        range: TextRange,
    },
}

/// What [`SemanticIndexBuilder::emit_source_operation()`] needs to emit a
/// `source()` of a helper at its call.
pub(super) struct SourceReplay<'a> {
    /// The attaches still in effect when the helper returns.
    pub(super) chosen_at_exit: &'a FxHashSet<AttachOccurrence>,
    pub(super) in_loop: bool,
    /// Maps each import's [`HelperWriteId`] to the definition the walk creates.
    pub(super) writes: &'a mut WriteOrigins,
}

/// Maximum total bytes of trimmed helper bodies for one outer call,
/// including helpers called from its arguments and its body. Each entry
/// counts the full body, including comments and strings.
///
/// The scan charges the outer body at planning time so its arguments
/// share only the remaining bytes. It charges nested calls when they enter
/// their bodies, after their own arguments run. This limit is independent
/// of the static value limits and doesn't bound evaluation time.
pub(super) const HELPER_ALLOWANCE: u32 = 32 * 1024;

/// Maximum number of helper bodies being evaluated at once, the outermost
/// included.
const HELPER_DEPTH: usize = 8;

/// The expansion allowance for one file, in units of [`expansion_charge()`].
/// [`HELPER_ALLOWANCE`] and [`HELPER_DEPTH`] apply to one outer call. Many
/// calls to short helpers can still generate many `source()` operations.
/// Each generated operation that emits a source rank captures the file's
/// bindings, so memory grows with those operations times the bindings.
///
/// All calls and branches share the allowance for the entire build. Once
/// it runs out, the scan refuses new helper calls but finishes the bodies
/// it has already entered.
pub(super) const EXPANSION_ALLOWANCE: u32 = 1024;

pub(super) fn initial_expansion_allowance() -> u32 {
    #[cfg(feature = "testing")]
    if let Some(allowance) = TEST_EXPANSION_ALLOWANCE.get() {
        return allowance;
    }
    EXPANSION_ALLOWANCE
}

#[cfg(feature = "testing")]
thread_local! {
    static TEST_EXPANSION_ALLOWANCE: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Override the expansion allowance for new index builds on this thread
/// until the guard drops. Use a fresh Salsa database for each allowance
/// because the override doesn't invalidate cached indexes.
#[cfg(feature = "testing")]
pub fn limit_expansion_allowance(allowance: u32) -> ExpansionAllowanceGuard {
    let previous = TEST_EXPANSION_ALLOWANCE.replace(Some(allowance));
    ExpansionAllowanceGuard {
        previous,
        thread: PhantomData,
    }
}

/// Restores the thread's previous allowance on drop. See
/// [`limit_expansion_allowance()`]. Not `Send`, so it can't be dropped on
/// another thread and restore that thread's override instead.
#[cfg(feature = "testing")]
pub struct ExpansionAllowanceGuard {
    previous: Option<u32>,
    thread: PhantomData<*const ()>,
}

#[cfg(feature = "testing")]
impl Drop for ExpansionAllowanceGuard {
    fn drop(&mut self) {
        TEST_EXPANSION_ALLOWANCE.set(self.previous);
    }
}

/// Charge one unit per `source()` group, one per target and one per
/// exported name. An unresolved path counts as a target. Repeated files
/// count again, including their exports. A `source()` into a private or
/// untracked frame costs the same, although the walk replays at most its
/// attaches.
fn expansion_charge(files: &[SourcedFile]) -> u32 {
    let entries = saturating_u32(files.len());
    files
        .iter()
        .filter_map(|file| file.target.as_ref())
        .fold(entries.saturating_add(1), |charge, target| {
            charge.saturating_add(saturating_u32(target.exports.len()))
        })
}

fn denial_reason(limit: ResourceLimit) -> &'static str {
    match limit {
        ResourceLimit::BodyBytes => "its body exceeds what remains of the allowance",
        ResourceLimit::Expansion => "the file's expansion allowance is spent",
        ResourceLimit::Depth => "too many helper bodies are being evaluated",
    }
}

fn saturating_u32(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// The scan selects the callee at the call head. A write in an argument
/// can't change which helper this call enters.
pub(super) enum HelperPlan {
    /// No helper evaluation. The usual call rules apply, including any
    /// effects declared for the callee.
    Ordinary,
    /// The scan knows the literal but can't enter it here. It treats the
    /// call as unannotated. Missing the body's effects also makes the
    /// results of enclosing evaluations and pending entries unknown.
    Refused,
    Enter(HelperEntry),
}

pub(super) struct HelperEntry {
    function: KnownFunction,
    definition: RFunctionDefinition,
    formals: Vec<EntryFormal>,
    /// Only the call that opened the allowance has already reserved its
    /// body's bytes. It must close the allowance even if it never runs.
    opened_bytes: bool,
    /// Save `ScanState::helper_refusals` before the arguments run so a
    /// refusal there counts even though the body isn't active yet.
    refusals: u32,
    /// For a call that starts an evaluation, the packages attached at the
    /// call head. Arguments can change what the body sees (see
    /// [`SemanticIndexBuilder::sees_entry_attaches()`]). `None` if the call
    /// shares an enclosing evaluation's record.
    entry_attaches: Option<OperationInput>,
    /// The lookups that let bare lookup skip a non-function to reach the
    /// helper (see `CalleeResolution::skip_producers`).
    skip: Lookups,
}

struct EntryFormal {
    name: String,
    site: TextRange,
    actual: ActualValue,
}

impl HelperPlan {
    pub(super) fn enters(&self) -> bool {
        matches!(self, Self::Enter(_))
    }

    /// The actuals whose results the entry reads from their visit.
    pub(super) fn visited_actuals(&self) -> FxHashSet<TextRange> {
        match self {
            Self::Enter(entry) => entry
                .formals
                .iter()
                .filter_map(|formal| formal.actual.visited())
                .collect(),
            Self::Ordinary | Self::Refused => FxHashSet::default(),
        }
    }
}

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Evaluate a known helper in the caller's flow so later code sees its
    /// global imports and attaches. The walk replays those effects at `call`.
    ///
    /// The walk indexes the body's sites at the definition, from the body's
    /// own lazy scan. Use scratch records here so evaluating a call doesn't
    /// overwrite those sites. Only the dynamic source and attach flags pass
    /// from the scratch records to the file's records. The scan separately
    /// keeps the flow after the call, the operations for replay, the lookups
    /// the evaluation consumed and the observations for the body's own scan
    /// (`observed_calls`).
    ///
    /// Each entry gets fresh scratch records, so a body entered twice in one
    /// evaluation doesn't add to the sites of its first entry.
    ///
    /// Return the helper's result, or an unknown value for a refusal.
    /// Return `None` for an ordinary call or when the arguments make a
    /// planned entry unreachable.
    ///
    /// If the bodies entered for one outer call exceed the allowance
    /// (default [`HELPER_ALLOWANCE`]), the entry that would exceed it adds
    /// no operation, as for an unannotated function. Oak misses writes that
    /// only evaluation would reveal, such as imports from a file sourced by
    /// the helper. Writes the file's own scan records for the helper, such
    /// as `<<-`, still count.
    pub(super) fn evaluate_helper(
        &mut self,
        call: &RCall,
        plan: HelperPlan,
        operands: &mut VisitedOperands,
    ) -> Option<FlowValue> {
        let entry = match plan {
            HelperPlan::Ordinary => return None,
            HelperPlan::Refused => {
                self.refuse_helper(call, "the call doesn't fit an entry");
                return Some(FlowValue::unknown());
            },
            HelperPlan::Enter(entry) => entry,
        };
        let opened_bytes = entry.opened_bytes;
        let result = self.enter_helper(call, entry, operands);
        if opened_bytes {
            self.scan.helper_bytes = None;
        }
        result
    }

    fn enter_helper(
        &mut self,
        call: &RCall,
        entry: HelperEntry,
        operands: &mut VisitedOperands,
    ) -> Option<FlowValue> {
        let HelperEntry {
            function,
            definition,
            formals,
            opened_bytes,
            refusals,
            entry_attaches,
            skip,
        } = entry;
        if self.scan.cursor.dead {
            return None;
        }
        let Ok(body) = definition.body() else {
            self.refuse_helper(call, "the definition has no body");
            return Some(FlowValue::unknown());
        };
        let formals = formals
            .into_iter()
            .map(|formal| BoundFormal {
                name: formal.name,
                site: formal.site,
                value: self.take_actual(formal.actual, operands),
            })
            .collect();
        if let Err(limit) = self.charge_body(&body, opened_bytes) {
            let range = call.syntax().text_trimmed_range();
            self.scan
                .resource_denial
                .get_or_insert(ResourceDenial { call: range, limit });
            self.refuse_helper(call, denial_reason(limit));
            return Some(FlowValue::unknown());
        }
        let entered = EnteredHelper {
            call: call.syntax().text_trimmed_range(),
            function,
            body,
            frame: frame_identity(&definition),
            formals,
        };
        let effects_before = self.scan.escaping_effects;
        let result = match entry_attaches {
            Some(attaches) => self.enter_outer_helper(call, entered, refusals, attaches),
            None => self.run_entered_helper(entered, refusals),
        };
        Some(self.consume_entry_skip(skip, effects_before, result))
    }

    /// Bare lookup reached this helper by skipping a non-function. If a
    /// sourcing file masks a lookup in `skip`, that value could instead
    /// be the callee. Record the lookups for the inherited-shadow lint
    /// and carry them with the result.
    ///
    /// If an effect may escape the helper's frame, the skip also controls
    /// writes. As for a declared writer, `scan_file()` then withholds even
    /// unrelated constants from sourcing files (see `consume_effect_skip()`).
    fn consume_entry_skip(
        &mut self,
        skip: Lookups,
        effects_before: u32,
        result: FlowValue,
    ) -> FlowValue {
        if skip.is_empty() {
            return result;
        }
        if self.scan.escaping_effects != effects_before {
            self.scan.import_dependent_write = true;
        }
        self.record_callee_imports(skip.imports().cloned().collect::<Vec<_>>());
        result.with_lookups(skip)
    }

    /// Return the first limit that rules out entry. The outer call reserved
    /// its body's bytes before scanning its arguments. If no allowance is
    /// open, the body alone exceeded the limit.
    ///
    /// Check [`EXPANSION_ALLOWANCE`] after the arguments because they can
    /// spend the last unit before the body runs.
    ///
    /// Check [`HELPER_DEPTH`] here too, once the entry has matched its
    /// formals and its arguments haven't made it unreachable. Of these two
    /// checks, only recursion rules out entry at planning time: it is a
    /// limit of the model rather than of work.
    ///
    /// Only a call refused here for lack of bytes, expansion units or depth
    /// can produce a [`ResourceDenial`]. Spending the last unit isn't a
    /// refusal, and [`HelperPlan::Refused`] never requests an allowance.
    fn charge_body(
        &mut self,
        body: &AnyRExpression,
        opened_bytes: bool,
    ) -> Result<(), ResourceLimit> {
        let Some(bytes) = self.scan.helper_bytes else {
            return Err(ResourceLimit::BodyBytes);
        };
        if self.scan.expansion_remaining == 0 {
            return Err(ResourceLimit::Expansion);
        }
        if opened_bytes {
            return Ok(());
        }
        let active = self
            .scan
            .invocation
            .as_ref()
            .map_or(0, |invocation| invocation.active.len());
        if active >= HELPER_DEPTH {
            return Err(ResourceLimit::Depth);
        }
        let Some(remaining) = bytes.checked_sub(body_cost(body)) else {
            return Err(ResourceLimit::BodyBytes);
        };
        self.scan.helper_bytes = Some(remaining);
        Ok(())
    }

    /// Evaluate a helper at a call outside any evaluation, with a record of
    /// its operations for the walk to replay at `call`. The helpers its
    /// evaluation enters join that record (see `run_entered_helper()`).
    fn enter_outer_helper(
        &mut self,
        call: &RCall,
        entered: EnteredHelper,
        refusals: u32,
        entry_attaches: OperationInput,
    ) -> FlowValue {
        let outer_writes = std::mem::take(&mut self.scan.bound_so_far.writes);
        let entry_chain = self.scan.attached_so_far.chain_end();
        self.scan.invocation = Some(ActiveInvocation {
            ops: Vec::new(),
            writes: HelperWrites::new(),
            active: Vec::new(),
            consumed: ConsumedLookups {
                call: call.syntax().text_trimmed_range(),
                entry_attaches,
                ..ConsumedLookups::default()
            },
        });

        let result = self.run_entered_helper(entered, refusals);

        let invocation = self.scan.invocation.take();
        let exit = std::mem::replace(&mut self.scan.bound_so_far.writes, outer_writes);
        let Some(ActiveInvocation {
            ops,
            writes,
            active,
            consumed,
        }) = invocation
        else {
            return result;
        };
        stdext::soft_assert!(active.is_empty());
        self.record_callee_imports(consumed.produced_outside);
        self.records.record_evaluated_dependencies(consumed.in_body);
        if ops.is_empty() {
            return result;
        }
        // Every path through the body extends the chosen order at entry,
        // so the helper's own attaches are the suffix after it.
        let attaches = &self.scan.attached_so_far;
        stdext::soft_assert!(attaches.extends(&entry_chain));
        let chosen_at_exit: FxHashSet<AttachOccurrence> = attaches
            .packages_since(entry_chain.len)
            .map(|(_, occurrence)| occurrence)
            .collect();
        #[cfg(feature = "testing")]
        {
            self.records.retained_exit_attaches += chosen_at_exit.len();
        }
        self.records
            .call_records
            .entry(call.syntax().text_trimmed_range())
            .or_default()
            .invocation = Some(Box::new(InvocationRecord {
            ops,
            origins: writes.finish(exit),
            chosen_at_exit,
        }));
        result
    }

    /// Push this body onto the active stack for recursion and depth checks.
    /// Its operations share the outer call's replay order, but its sites
    /// go into fresh scratch records. Only the dynamic source and attach
    /// flags pass from those records to the caller's records.
    ///
    /// Even if a refusal in an argument rules out an exact result, scan the
    /// body for effects. `refusals` is the count before the arguments ran.
    fn run_entered_helper(&mut self, entered: EnteredHelper, refusals: u32) -> FlowValue {
        let active = entered.active_entry();
        // The helpers share one write log. Mark it after the arguments run
        // so only writes by this body and the helpers it calls count here.
        let mut body_start = None;
        if let Some(invocation) = self.scan.invocation.as_mut() {
            // `can_enter_here()` refuses entry in a loop, so no loop of the
            // evaluation's `HelperWrites` is open when a body starts.
            stdext::soft_assert!(!invocation.writes.in_loop());
            body_start = Some(invocation.writes.position());
            invocation.active.push(active);
        }
        let EnteredHelper {
            call,
            function,
            body,
            frame,
            formals,
        } = entered;
        let outer_records = std::mem::take(&mut self.records);
        let result = self
            .scan_helper_body(function, &body, frame, formals)
            .unwrap_or_else(FlowValue::unknown);
        let inner_records = std::mem::replace(&mut self.records, outer_records);
        self.records.has_dynamic_source |= inner_records.has_dynamic_source;
        self.records.has_dynamic_attach |= inner_records.has_dynamic_attach;
        let entry = self
            .scan
            .invocation
            .as_mut()
            .and_then(|record| record.active.pop());
        if let (Some(_), Some(body_start)) = (&entry, body_start) {
            self.observe_exit_imports(call, body_start);
        }
        let interrupted = entry.is_none() || self.scan.helper_refusals != refusals;
        result.into_helper_result(interrupted)
    }

    /// A global import reaches every enclosing body being evaluated. In
    /// `f <- function(x) { g(x); source(p) }`, the written `g(x)` hides what
    /// `g()` sourced from `f`'s own scan. So keep, at `call`, the global
    /// imports of the body that may supply their name where the body
    /// returns, for the enclosing body's own scan of that call (see
    /// `scan_observed_imports()`). The outermost call needs none, since the
    /// walk replays its record. Imports made before `body_start` can still
    /// reach the exit, but they don't belong to `call`.
    ///
    /// Keep only the names that reach the exit. In `source('a.R');
    /// source('b.R')`, `b.R` replaces `a.R`'s `y`, which must not come back
    /// at the written call. Different evaluations of one call may end with
    /// different names of the same file, so a site keeps the union.
    fn observe_exit_imports(&mut self, call: TextRange, body_start: WritePosition) {
        if self.scan.cursor.dead {
            return;
        }
        let Some(invocation) = &self.scan.invocation else {
            return;
        };
        if invocation.active.is_empty() {
            return;
        }
        let imports = invocation
            .writes
            .imports_reaching(&self.scan.bound_so_far.writes, body_start);
        let mut by_file: FxIndexMap<&Url, FxIndexSet<&str>> = FxIndexMap::default();
        for (url, name) in imports {
            by_file.entry(url).or_default().insert(name);
        }
        if by_file.is_empty() {
            return;
        }
        let observations = self.scan.observed_calls.entry(call).or_default();
        for (url, names) in by_file {
            let file = ObservedFile {
                frame: ObservedFrame::Global,
                url: url.clone(),
            };
            let kept = observations.imports.entry(file).or_default();
            if names.iter().any(|name| !kept.contains(*name)) {
                Rc::make_mut(kept).extend(names.into_iter().map(String::from));
            }
        }
    }

    /// A refusal makes every enclosing helper's result unknown, whether
    /// its body is active or its arguments are still running (see
    /// `ScanState::helper_refusals`). Keep earlier effects, the refused
    /// call's argument effects and unrelated facts.
    fn refuse_helper(&mut self, call: &RCall, reason: &str) {
        if self.scan.cursor.dead {
            return;
        }
        let range = call.syntax().text_trimmed_range();
        if self.scan.helper_bytes.is_none() {
            log::trace!("Not entering the helper called at {range:?}: {reason}");
            return;
        }
        log::trace!(
            "Not entering the helper called at {range:?}: {reason}. The helpers being evaluated have unknown results"
        );
        self.scan.helper_refusals += 1;
    }

    /// Tag an import lookup with the outer call of the active evaluation,
    /// if any, so a later consumer can compare it where it ran.
    pub(super) fn evaluated_lookup(
        &self,
        resolution: &CalleeResolution,
    ) -> Option<EvaluatedLookup> {
        let invocation = self.scan.invocation.as_ref()?;
        Some(EvaluatedLookup {
            call: invocation.consumed.call,
            sees_entry_attaches: self.sees_entry_attaches(resolution),
        })
    }

    /// Can the inherited-shadow check use the attaches at the helper call's
    /// start to compare this import lookup in the body? Changes made by
    /// the arguments count just like changes made by the body.
    ///
    /// Compare identities only. Any change to the chosen chain rules out
    /// the comparison, even if the package doesn't supply this name. A change
    /// to the possible set matters only if a possible attach can affect the
    /// lookup. Check for competition, not a witness. An attach in a loop or
    /// of an unconfirmed package can compete without a witness.
    fn sees_entry_attaches(&self, resolution: &CalleeResolution) -> bool {
        let Some(invocation) = &self.scan.invocation else {
            return false;
        };
        let change = self
            .scan
            .attached_so_far
            .changed_since(&invocation.consumed.entry_attaches);
        !change.chosen && !(change.possible && resolution.has_possible_attach())
    }

    /// Keep the import lookups the helper being evaluated consumes, which
    /// the scratch records would drop. Record lookups made outside any
    /// evaluation at their original sites. For a lookup made inside an
    /// evaluation, use its outer call only if the attaches there can stand
    /// in for those at the lookup. Passing the value as an operand or a
    /// formal, or returning it, doesn't change where the lookup ran.
    pub(super) fn consume_in_evaluation(&mut self, import: CalleeImport) {
        let Some(invocation) = &mut self.scan.invocation else {
            return;
        };
        let Some(evaluation) = import.evaluation else {
            invocation.consumed.produced_outside.push(import);
            return;
        };
        if evaluation.sees_entry_attaches {
            invocation
                .consumed
                .in_body
                .push(evaluated_dependency(import, evaluation.call));
        }
    }

    /// Keep the head lookup of `call`, a call in the body of the helper
    /// being evaluated, when the evaluation consumed the call's own effects
    /// (see `CallRecord::consumes_effects()`).
    pub(super) fn record_evaluated_effects(
        &mut self,
        call: &RCall,
        head: &CallHead,
        resolution: &CalleeResolution,
    ) {
        let Some(evaluation) = resolution
            .evaluation
            .filter(|evaluation| evaluation.sees_entry_attaches)
        else {
            return;
        };
        let CallHead::Bare { name, range, kind } = head else {
            return;
        };
        let call_range = call.syntax().text_trimmed_range();
        let consumes_effects = self
            .records
            .call_records
            .get(&call_range)
            .is_some_and(|call| call.consumes_effects());
        if !consumes_effects {
            return;
        }
        let Some(invocation) = &mut self.scan.invocation else {
            return;
        };
        invocation.consumed.in_body.push(CalleeDependency {
            name: name.to_string(),
            range: call_range,
            frame_reads: FrameReads::default(),
            usage: CalleeUsage::Effects,
            site: CalleeSite::ScanOnly {
                head: *range,
                kind: *kind,
            },
            continuation: resolution.continuation,
            evaluated_at: Some(evaluation.call),
        });
    }

    /// Save the callee that this evaluation selected at `call` for argument
    /// matching in the body's own scan, unless an earlier evaluation
    /// selected the same one. A call without arguments has no treatment to
    /// compare and no argument lookups, so only its attach witnesses count.
    pub(super) fn observe_call(&mut self, call: &RCall, resolution: &CalleeResolution) {
        let Some(body) = self
            .scan
            .invocation
            .as_ref()
            .and_then(|invocation| invocation.active.last())
            .map(|entry| entry.body)
        else {
            return;
        };
        if self.scan.cursor.dead {
            return;
        }
        let has_arguments = call
            .arguments()
            .is_ok_and(|arguments| arguments.items().len() != 0);
        let callees = has_arguments.then(|| resolution.observed_callees());
        let mut witnesses = resolution
            .attach_witnesses_within(body)
            .filter(|attach| attach.declaration.is_some())
            .peekable();
        if callees.is_none() && witnesses.peek().is_none() {
            return;
        }
        let observations = self
            .scan
            .observed_calls
            .entry(call.syntax().text_trimmed_range())
            .or_default();
        for callee in callees.into_iter().flatten() {
            observations.add_callee(callee);
        }
        for attach in witnesses {
            let known = observations.witnesses.iter().any(|seen| {
                seen.attach_range == attach.attach_range && seen.package == attach.package
            });
            if !known {
                observations.witnesses.push(attach.clone());
            }
        }
    }

    /// Save that this evaluation ran `block`, the argument of `quoted` that
    /// an enclosing `eval()` evaluates in the caller's frame. The body's own
    /// scan joins it with the other callees at `quoted`, as it would an
    /// ordinary callee that evaluates the argument. `directly_returned_expr()`
    /// already resolved `quoted`'s head and consumed its skip.
    pub(super) fn observe_evaluated_block(&mut self, quoted: &RCall, block: TextRange) {
        if self.scan.invocation.is_none() || self.scan.cursor.dead {
            return;
        }
        self.scan
            .observed_calls
            .entry(quoted.syntax().text_trimmed_range())
            .or_default()
            .add_callee(ObservedCallee::EvaluatedBlock { block });
    }

    /// Only a live bare call that selects one function literal can enter
    /// a helper. Its defining frame must be reachable so free names resolve
    /// there even when the caller uses an alias in another frame.
    ///
    /// Refuse entry while the scan has a lazy scope open, such as an
    /// `on.exit()` hook. A function body's own scan has none open, so it can
    /// enter helpers. Also refuse entry in delayed values. Delayed writes
    /// rule out entry unless the call is in a live argument or operand. For
    /// example, Oak can enter `g()` in both `h({ g() })` and `1 + g()` (see
    /// [`Self::runs_at_scan_point()`]).
    ///
    /// Refuse entry in unordered code, which includes loop conditions, loop
    /// bodies and argument defaults. In a loop, for example, a later
    /// iteration can follow a rebinding (see
    /// [`Self::has_ordinary_rebinding()`]).
    ///
    /// `f(x) <- v` calls `` `f<-`() ``, not `f()`. Treating the skipped
    /// `f()` as a refusal would make an enclosing helper's result unknown
    /// (see [`ResultUse::Replaced`]).
    ///
    /// Refuse an active literal, since the effects of a recursive call
    /// need a fixed point. Also refuse a match without exactly one value per
    /// formal. Defaults and `...` also rule out entry. [`Self::charge_body()`]
    /// checks [`HELPER_DEPTH`] after the arguments run. A call or identifier
    /// supplies its value when the scan visits that argument (see
    /// [`Self::read_actual()`]).
    pub(super) fn plan_helper_entry(
        &mut self,
        call: &RCall,
        head: &CallHead,
        resolution: &CalleeResolution,
        target: ResultUse,
    ) -> HelperPlan {
        if matches!(target, ResultUse::Replaced) {
            return HelperPlan::Ordinary;
        }
        let CallHead::Bare {
            name,
            kind: UseKind::Function,
            ..
        } = head
        else {
            return HelperPlan::Ordinary;
        };
        let Some(function) = resolution.local_function else {
            return HelperPlan::Ordinary;
        };
        if self.scan.cursor.dead {
            return HelperPlan::Ordinary;
        }
        if self.live_literal(function).is_none() || !self.can_enter_here(name) {
            return HelperPlan::Refused;
        }
        if let Some(invocation) = &self.scan.invocation {
            let active = invocation
                .active
                .iter()
                .any(|entry| entry.literal == function.range());
            if active {
                return HelperPlan::Refused;
            }
        }
        let Some(definition) = function_definition(call, function.range()) else {
            return HelperPlan::Refused;
        };
        let Some(formals) = supplied_formals(&definition, call) else {
            return HelperPlan::Refused;
        };
        let formals = formals
            .into_iter()
            .map(|(name, site, value)| EntryFormal {
                name,
                site,
                actual: self.read_actual(&value),
            })
            .collect();
        let entry_attaches = self
            .scan
            .invocation
            .is_none()
            .then(|| self.scan.attached_so_far.operation_input());
        HelperPlan::Enter(HelperEntry {
            function,
            opened_bytes: self.open_bytes(&definition),
            definition,
            formals,
            refusals: self.scan.helper_refusals,
            entry_attaches,
            skip: resolution.skip_producers.clone(),
        })
    }

    /// Return whether this call opened a byte allowance. Nested calls share
    /// the allowance and reserve no bytes until they enter their bodies.
    /// If the outer body alone exceeds the limit, leave the allowance closed
    /// so helpers in its arguments can open their own. [`Self::charge_body()`]
    /// then refuses the outer call.
    fn open_bytes(&mut self, definition: &RFunctionDefinition) -> bool {
        if self.scan.helper_bytes.is_some() {
            return false;
        }
        let cost = definition.body().map_or(0, |body| body_cost(&body));
        self.scan.helper_bytes = self.scan.helper_allowance.checked_sub(cost);
        self.scan.helper_bytes.is_some()
    }

    fn can_enter_here(&self, name: &str) -> bool {
        self.runs_at_scan_point() && !self.has_ordinary_rebinding(name)
    }

    /// Open a loop in the active invocation, if any.
    pub(super) fn record_invocation_loop_entry(&mut self) {
        let Some(invocation) = self.scan.invocation.as_mut() else {
            return;
        };
        invocation.writes.enter_loop(&self.scan.bound_so_far.writes);
    }

    /// Close the innermost loop of the active invocation, if any. Carry the
    /// writes that reach `header`, the loop's back edge, into `exit` and
    /// `returned`, the writes of the paths that leave the loop, wherever
    /// they still depend on the loop's entry.
    pub(super) fn record_invocation_loop_exit(
        &mut self,
        header: Option<&WriteFlow>,
        exit: Option<&mut WriteFlow>,
        returned: Option<&mut WriteFlow>,
    ) {
        let Some(invocation) = self.scan.invocation.as_mut() else {
            return;
        };
        let mut exits: SmallVec<[&mut WriteFlow; 2]> =
            [exit, returned].into_iter().flatten().collect();
        invocation.writes.leave_loop(header, &mut exits);
    }

    pub(super) fn record_invocation_op(&mut self, kind: impl FnOnce() -> EffectOpKind) {
        let Some(invocation) = self.scan.invocation.as_mut() else {
            return;
        };
        // Both operations recorded here can affect lookup outside the
        // helper. A package attach changes the search path and a global
        // `source()` can write to the global frame.
        self.scan.escaping_effects += 1;
        invocation.ops.push(kind());
    }

    /// A `<<-` adds a possible write on this path without replacing earlier
    /// writes. Replay uses `name` and `range` to find its deferred definition.
    ///
    /// Bypass [`Self::record_invocation_op()`] to avoid counting the write
    /// twice. `scan_assignment()` counts it when it invalidates the target.
    pub(super) fn record_invocation_deferred_write(&mut self, name: &str, range: TextRange) {
        let Some(invocation) = self.scan.invocation.as_mut() else {
            return;
        };
        let write = invocation
            .writes
            .record_deferred(&mut self.scan.bound_so_far.writes, name);
        invocation.ops.push(EffectOpKind::DeferredWrite {
            write,
            name: name.to_string(),
            range,
        });
    }

    /// Append the `source()` the scan just resolved at `range` to the
    /// active invocation. The walk takes the attach input from the
    /// operation, since the walk never visits the call's own site in the
    /// file's flow.
    ///
    /// Only `source()` groups generated by helper evaluation count. Charge
    /// the whole group after applying its targets, even if it costs more
    /// than the remaining allowance. The limit applies at the next entry.
    pub(super) fn record_invocation_source(
        &mut self,
        range: TextRange,
        destination: SourceDestination,
    ) {
        let Some(record) = self.records.call_records.get_mut(&range) else {
            return;
        };
        // Copy rather than move: `record_evaluated_effects()` runs after the
        // call's effects and reads `consumes_effects()` from these files.
        let files = record.source.clone();
        let input = record.operation_input.take();
        let single_file = record.single_file;
        let charge = expansion_charge(&files);
        self.scan.expansion_remaining = self.scan.expansion_remaining.saturating_sub(charge);
        let kind = match destination {
            SourceDestination::FileFrame | SourceDestination::DeferredGlobal => {
                self.observe_imports(range, ObservedFrame::Global, &files);
                // The walk ranks the call at load time (see
                // `emit_source_operation()`). The helper evaluation opens
                // lexical frames without changing `current_scope`, so this
                // reads the load-time context of the outer call, as the walk
                // does when it issues ranks.
                let ranked = self.enclosing_lazy_scope(self.current_scope).is_none();
                let Some(invocation) = self.scan.invocation.as_mut() else {
                    return;
                };
                let mut source = invocation
                    .writes
                    .start_source(&mut self.scan.bound_so_far.writes, ranked);
                let files = files
                    .into_iter()
                    .map(|file| {
                        EmittedFile::new(file, |url, exports| {
                            EmittedExports::Replayed(source.record_target(url.clone(), exports))
                        })
                    })
                    .collect();
                let rank = source.rank();
                EffectOpKind::Source {
                    in_loop: invocation.writes.in_loop(),
                    rank,
                    files,
                    input,
                    single_file,
                    destination,
                }
            },
            SourceDestination::Current | SourceDestination::Untracked => {
                // The body scan may never reach this call. Unlike imports,
                // the link between files needs only the URL, even if Oak
                // can't identify the frame or the file defines no names.
                let private_sources = self.scan.private_sources.entry(range).or_default();
                for target in files.iter().filter_map(|file| file.target.as_ref()) {
                    if !private_sources.contains(&target.url) {
                        private_sources.insert(target.url.clone());
                    }
                }
                let frame = self.current_frame_identity();
                if let (SourceDestination::Current, Some(frame)) = (destination, frame) {
                    self.observe_imports(range, ObservedFrame::Private(frame), &files);
                }
                // `record_source_resolution()` counts writes that may
                // escape the frame. If the destination is untracked or a
                // file is unresolved, we can't rule out other such writes.
                // Count that possibility here only if there's no package
                // attach for `record_invocation_op()` to count.
                let may_escape = destination == SourceDestination::Untracked ||
                    files.iter().any(|file| file.target.is_none());
                let mut attaches: SmallVec<[AttachedPackage; 1]> = files
                    .into_iter()
                    .filter_map(|file| file.target)
                    .flat_map(|target| target.attaches)
                    .collect();
                if attaches.is_empty() {
                    if may_escape {
                        self.scan.escaping_effects += 1;
                    }
                    return;
                }
                // The record keeps the list until the walk replays the call,
                // and collecting it can reserve almost twice its length.
                attaches.shrink_to_fit();
                EffectOpKind::Attach(attaches)
            },
        };
        self.record_invocation_op(|| kind);
    }

    /// Keep the files that a `source()` at `range` in the helper's body
    /// sourced into `frame`, for the body's own scan of that call. Each
    /// file is kept once per call and frame, even when this call sources
    /// it twice, as `c("a.R", "a.R")` does. A global import also reaches
    /// the enclosing bodies being evaluated, which keep it at their calls
    /// when the helper returns (see `observe_exit_imports()`).
    fn observe_imports(&mut self, range: TextRange, frame: ObservedFrame, files: &[SourcedFile]) {
        let observations = self.scan.observed_calls.entry(range).or_default();
        for target in files.iter().filter_map(|file| file.target.as_ref()) {
            let file = ObservedFile {
                frame,
                url: target.url.clone(),
            };
            observations.imports.entry(file).or_insert_with(|| {
                let names = target.exports.iter().map(|(name, _)| name.clone());
                Rc::new(names.collect())
            });
        }
    }

    /// Emit at `call` the operations the scan recorded for the helper it
    /// evaluated there, then set the caller's flow from the writes that
    /// reach the helper's exit and each ranked `source()`.
    ///
    /// The emitted imports publish their definitions once each, in
    /// operation order, but leave the flow as it was before the call. So
    /// the rows recorded at the ranked calls still hold the caller's
    /// bindings from before the call, and the projection sets both the rows
    /// and the flow after the call from those.
    pub(super) fn replay_invocation(&mut self, call: &RCall, record: InvocationRecord) {
        let InvocationRecord {
            ops,
            mut origins,
            chosen_at_exit,
        } = record;
        let owner = self.invocation_owner();
        let mut ranks: Vec<(SourceRank, WriteRank)> = Vec::new();
        let range = call.syntax().text_trimmed_range();
        for kind in ops {
            match kind {
                EffectOpKind::Attach(attaches) => {
                    for attach in attaches {
                        let region =
                            self.replayed_attach_region(attach.occurrence, &chosen_at_exit);
                        self.push_attach(attach, region, range);
                    }
                },
                EffectOpKind::Source {
                    files,
                    input,
                    single_file,
                    destination,
                    in_loop,
                    rank,
                } => {
                    stdext::soft_assert!(self.import_owner(Some(destination)) == owner);
                    let replay = SourceReplay {
                        chosen_at_exit: &chosen_at_exit,
                        in_loop,
                        writes: &mut origins,
                    };
                    let emitted = self.emit_source_operation(
                        call,
                        files,
                        single_file,
                        owner,
                        input,
                        Some(replay),
                    );
                    match (emitted, rank) {
                        (Some(emitted), Some(rank)) => ranks.push((emitted, rank)),
                        (None, None) => {},
                        _ => stdext::debug_panic!(
                            "The walk and the evaluation disagree on whether a `source()` at {range:?} is ranked"
                        ),
                    }
                },
                EffectOpKind::DeferredWrite { write, name, range } => {
                    let definition = self.deferred_write_definition(&name, range);
                    origins.bind_deferred(write, definition);
                },
            }
        }
        origins.assert_complete();

        // Dead code records index entries only, so the flow stays as it is.
        if self.walk.cursor.dead {
            return;
        }
        self.project_writes(owner, &origins, &ranks);
    }

    /// The frame whose flow the helper's writes change at the call, from
    /// where the call is: the file scope at load time, or the global view
    /// of the calling body. Every global `source()` of the evaluation
    /// imports into it.
    fn invocation_owner(&self) -> ImportOwner {
        let destination = match self.enclosing_lazy_scope(self.current_scope) {
            None => SourceDestination::FileFrame,
            Some(_) => SourceDestination::DeferredGlobal,
        };
        self.import_owner(Some(destination))
    }

    /// Set the flow of each name the helper writes after the call, and at
    /// each `source()` the call ranked, from the writes the evaluation
    /// tracked. Only file scope ranks `source()` calls, and a body's global
    /// view has none. Both owners take the file scope's symbols.
    fn project_writes(
        &mut self,
        owner: ImportOwner,
        origins: &WriteOrigins,
        ranks: &[(SourceRank, WriteRank)],
    ) {
        let file = ScopeId::from(0);
        let symbols = &self.walk.symbol_tables[file];
        match owner {
            ImportOwner::Scope(scope) if scope == file => {
                origins.project_into_flow(&mut self.walk.use_def_maps[file], symbols, ranks);
            },
            ImportOwner::Scope(scope) => {
                stdext::debug_panic!("A helper call writes to {scope:?}, not to file scope");
            },
            ImportOwner::BodyGlobals(body) => {
                stdext::soft_assert!(ranks.is_empty());
                let Some(view) = self.walk.global_views.get_mut(&body) else {
                    return;
                };
                origins.project_into_view(view, symbols);
            },
        }
    }

    /// The definition of the `<<-` to `name` at `range`. Indexing the
    /// helper's body recorded it in the file frame as a deferred write,
    /// which an ordered write or an import may since have replaced. The
    /// call makes it possible again after the writes that precede it in the
    /// helper. A `<<-` that targets another frame has no deferred write in
    /// the file frame, so it has no definition here.
    ///
    /// A call inside a function body leaves the file frame's flow alone,
    /// since that flow stands at the body's definition.
    fn deferred_write_definition(&self, name: &str, range: TextRange) -> Option<DefinitionId> {
        if self.enclosing_lazy_scope(self.current_scope).is_some() {
            return None;
        }
        let file = ScopeId::from(0);
        let symbol = self.walk.symbol_tables[file].id(name)?;
        let definitions = &self.walk.definitions[file];
        self.walk.use_def_maps[file]
            .deferred_writes(symbol)
            .iter()
            .copied()
            .find(|&def_id| definitions[def_id].range == range)
    }

    /// Treat an attach in the chosen order at the helper's exit as an
    /// attach at the outer call. Other attaches have no known region there.
    /// Replay needs no coverage argument because `record_attach()` adds
    /// only fully covered attaches to the chosen order.
    pub(super) fn replayed_attach_region(
        &self,
        occurrence: AttachOccurrence,
        chosen_at_exit: &FxHashSet<AttachOccurrence>,
    ) -> AttachRegion {
        if !chosen_at_exit.contains(&occurrence) {
            return AttachRegion::Unknown;
        }
        self.attach_region(occurrence, Some(PathCoverage::Full))
    }
}

/// A helper the scan enters, once the call's arguments have run.
struct EnteredHelper {
    call: TextRange,
    function: KnownFunction,
    body: AnyRExpression,
    frame: TextRange,
    formals: Vec<BoundFormal>,
}

impl EnteredHelper {
    fn active_entry(&self) -> ActiveEntry {
        ActiveEntry {
            literal: self.function.range(),
            body: self.body.syntax().text_trimmed_range(),
        }
    }
}

fn body_cost(body: &AnyRExpression) -> u32 {
    u32::from(body.syntax().text_trimmed_range().len())
}

/// The function literal at `range` in the tree that holds `call`.
fn function_definition(call: &RCall, range: TextRange) -> Option<RFunctionDefinition> {
    let root = call.syntax().ancestors().last()?;
    if !root.text_range_with_trivia().contains_range(range) {
        return None;
    }
    root.covering_element(range)
        .ancestors()
        .filter_map(RFunctionDefinition::cast)
        .find(|function| function.syntax().text_trimmed_range() == range)
}

/// Each formal of `definition` with the site of its parameter and the
/// actual `call` supplies for it, in the formals' order. `None` unless
/// the parameter list is complete, has no default and no `...`, and the
/// call supplies one value for each formal and nothing else.
fn supplied_formals(
    definition: &RFunctionDefinition,
    call: &RCall,
) -> Option<Vec<(String, TextRange, AnyRExpression)>> {
    let parameters = definition.parameters().ok()?;
    let (sites, complete) = map_formals(&parameters, |formal, parameter| {
        let plain = !formal.is_dots() && parameter.default().is_none();
        plain.then(|| parameter.syntax().text_trimmed_range())
    });
    if !complete {
        return None;
    }
    let signature = Signature::from_function(definition);
    let matched = match_arguments(&signature, call);
    let all_placed = matched
        .arguments()
        .all(|argument| argument.formal.is_some() && argument.value.is_some());
    if matched.is_rejected() ||
        matched.forwards_dots() ||
        matched.missing().next().is_some() ||
        !all_placed
    {
        return None;
    }
    signature
        .formals()
        .iter()
        .zip(sites)
        .enumerate()
        .map(|(index, (formal, site))| {
            let value = matched.get_at(index)?;
            Some((formal.name().to_string(), site?, value.clone()))
        })
        .collect()
}

/// The dependency an import lookup made by an evaluation records, with
/// the outer call it ran under as its evaluation point.
pub(super) fn evaluated_dependency(import: CalleeImport, call: TextRange) -> CalleeDependency {
    CalleeDependency {
        name: import.name,
        range: import.call_range,
        frame_reads: FrameReads::default(),
        usage: CalleeUsage::Value,
        site: CalleeSite::ScanOnly {
            head: import.head,
            kind: import.kind,
        },
        continuation: import.continuation,
        evaluated_at: Some(call),
    }
}

#[cfg(test)]
mod tests {
    use super::initial_expansion_allowance;
    use super::limit_expansion_allowance;
    use super::EXPANSION_ALLOWANCE;

    #[test]
    fn test_a_lowered_expansion_allowance_ends_with_its_guard() {
        assert_eq!(initial_expansion_allowance(), EXPANSION_ALLOWANCE);
        let outer = limit_expansion_allowance(5);
        assert_eq!(initial_expansion_allowance(), 5);
        let inner = limit_expansion_allowance(0);
        assert_eq!(initial_expansion_allowance(), 0);
        drop(inner);
        assert_eq!(initial_expansion_allowance(), 5);
        drop(outer);
        assert_eq!(initial_expansion_allowance(), EXPANSION_ALLOWANCE);
    }
}
