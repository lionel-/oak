//! The scan evaluates a known helper at its call. The walk indexes the
//! body at its definition, so at the call it needs a record of the effects
//! that reach beyond the helper's frame.
//!
//! The record includes attaches and global `source()` calls. Even when the
//! caller doesn't receive a file's imports, the packages it attaches still
//! reach the search path. The walk emits the operations once, in order, and
//! then sets the caller's flow from the writes the scan tracked for each
//! name (see [`WriteOrigins`]).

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
use super::scan::frame_identity;
use super::scan::AttachedPackage;
use super::scan::SourceDestination;
use super::scan::SourcedFile;
use super::walk::EmittedExports;
use super::walk::EmittedFile;
use super::walk::ImportOwner;
use super::CallHead;
use super::SemanticIndexBuilder;
use crate::effects::CalleeResolution;
use crate::effects::DroppedAttach;
use crate::effects::FrameReads;
use crate::effects::ObservedCallee;
use crate::resolver::ImportsResolver;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::AttachRegion;
use crate::semantic_index::CalleeContinuation;
use crate::semantic_index::CalleeDependency;
use crate::semantic_index::CalleeSite;
use crate::semantic_index::CalleeUsage;
use crate::semantic_index::DefinitionId;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::ScopeId;
use crate::semantic_index::SourceRank;
use crate::semantic_index::UseKind;
use crate::use_def_map::HelperWriteId;
use crate::use_def_map::HelperWrites;
use crate::use_def_map::WriteFlow;
use crate::use_def_map::WriteOrigins;
use crate::use_def_map::WriteRank;
use crate::value_eval::CalleeImport;

type FxIndexMap<K, V> = IndexMap<K, V, FxBuildHasher>;
type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

/// The evaluation the scan is running, with its scratch state. Nothing here
/// outlives the evaluation except what [`InvocationRecord`] keeps.
pub(super) struct ActiveInvocation {
    ops: Vec<EffectOpKind>,
    writes: HelperWrites,
    body: TextRange,
    /// The lookups the evaluation consumed, for the file's records.
    consumed: ConsumedLookups,
}

/// The operations of one invocation in the order the scan made them, and
/// the writes that reach the helper's exit and its ranked `source()` calls.
pub(super) struct InvocationRecord {
    ops: Vec<EffectOpKind>,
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

/// The import lookups an evaluation consumed, as owned evidence that
/// outlives the scratch records (see [`CalleeDependency::evaluated_at()`]).
/// A lookup in the body is kept only if it saw the attaches the call
/// entered the helper with (see `sees_entry_attaches()`).
#[derive(Default)]
struct ConsumedLookups {
    /// The outer call, not the call whose head the body looked up.
    call: TextRange,
    /// The attaches reaching the call.
    entry_attaches: OperationInput,
    /// The lookups the body made, with the call as their evaluation point.
    in_body: Vec<CalleeDependency>,
    /// Deduplicate `in_body` within this invocation. Only argument lookups
    /// need frame reads in the key, and the evaluation publishes none.
    seen: FxHashSet<(TextRange, CalleeUsage, CalleeContinuation)>,
    /// Lookups that produced values outside the body. Consuming those
    /// values in the helper records the lookups at their original sites,
    /// just as a direct use would.
    produced_outside: Vec<CalleeImport>,
}

impl ConsumedLookups {
    fn record(&mut self, dependency: CalleeDependency) {
        let key = (dependency.range, dependency.usage, dependency.continuation);
        if self.seen.insert(key) {
            self.in_body.push(dependency);
        }
    }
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
    /// in the order first sourced. The body's own scan adds them as
    /// possible imports (see `scan_observed_imports()`).
    pub(super) imports: FxIndexMap<ObservedFile, FxIndexSet<String>>,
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

/// The names imported from one file, in the order first observed.
pub(super) struct ObservedImport {
    pub(super) file: ObservedFile,
    pub(super) names: FxIndexSet<String>,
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

/// Maximum size in bytes of the trimmed body at each call outside a helper
/// evaluation. Comments and strings inside the body count. The scan checks
/// the size after resolving the head and finding the literal but before
/// entering the body. This limit is independent of the static value limits
/// and does not bound evaluation time.
pub(super) const HELPER_ALLOWANCE: u32 = 32 * 1024;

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
    /// If the body exceeds the per-call limit (default [`HELPER_ALLOWANCE`]),
    /// the call adds no operation, as for an unannotated function. Oak misses
    /// writes that only evaluation would reveal, such as imports from a file
    /// sourced by the helper. Writes the file's own scan records for the
    /// helper, such as `<<-`, still count.
    pub(super) fn evaluate_helper(
        &mut self,
        call: &RCall,
        head: &CallHead,
        resolution: &CalleeResolution,
    ) {
        let Some(function) = self.helper_at_call(call, head, resolution) else {
            return;
        };
        let Ok(body) = function.body() else {
            return;
        };
        let cost = u32::from(body.syntax().text_trimmed_range().len());
        if cost > self.scan.helper_allowance {
            log::trace!(
                "Not evaluating the helper called at {:?}: its body has {cost} bytes, more than the allowance of {}",
                call.syntax().text_trimmed_range(),
                self.scan.helper_allowance
            );
            return;
        }
        let outer_records = std::mem::take(&mut self.records);
        let outer_writes = std::mem::take(&mut self.scan.bound_so_far.writes);
        let entry_chain = self.scan.attached_so_far.chain_end();
        self.scan.invocation = Some(ActiveInvocation {
            ops: Vec::new(),
            writes: HelperWrites::new(),
            body: body.syntax().text_trimmed_range(),
            consumed: ConsumedLookups {
                call: call.syntax().text_trimmed_range(),
                entry_attaches: self.scan.attached_so_far.operation_input(),
                ..ConsumedLookups::default()
            },
        });

        self.scan_fresh_block(&body, frame_identity(&function));

        let invocation = self.scan.invocation.take();
        let exit = std::mem::replace(&mut self.scan.bound_so_far.writes, outer_writes);
        let inner_records = std::mem::replace(&mut self.records, outer_records);
        self.records.has_dynamic_source |= inner_records.has_dynamic_source;
        self.records.has_dynamic_attach |= inner_records.has_dynamic_attach;
        let Some(ActiveInvocation {
            ops,
            writes,
            consumed,
            ..
        }) = invocation
        else {
            return;
        };
        self.record_callee_imports(consumed.produced_outside);
        self.records.record_evaluated_dependencies(consumed.in_body);
        if ops.is_empty() {
            return;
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
    }

    /// Can the inherited-shadow check use the attaches at the helper call
    /// to compare this import lookup in the body?
    ///
    /// Compare identities only. Any change to the chosen chain rules out
    /// the comparison, even if the package doesn't supply this name. A change
    /// to the possible set matters only if a possible attach can affect the
    /// lookup. Check for competition, not a witness. An attach in a loop or
    /// of an unconfirmed package can compete without a witness.
    pub(super) fn sees_entry_attaches(&self, resolution: &CalleeResolution) -> bool {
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
    /// the scratch records would drop. A value produced outside the body
    /// had its lookup there, so the file's records take it as they would
    /// from a direct consumer. A lookup in the body is kept with the call
    /// as its evaluation point, if it read the call's attaches.
    pub(super) fn consume_in_evaluation(&mut self, import: CalleeImport) {
        let Some(invocation) = &mut self.scan.invocation else {
            return;
        };
        if !invocation.body.contains_range(import.call_range) {
            invocation.consumed.produced_outside.push(import);
            return;
        }
        if !import.sees_entry_attaches {
            return;
        }
        let call = invocation.consumed.call;
        invocation.consumed.record(CalleeDependency {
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
        });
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
        if !resolution.sees_entry_attaches {
            return;
        }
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
        let evaluated_at = invocation.consumed.call;
        invocation.consumed.record(CalleeDependency {
            name: name.to_string(),
            range: call_range,
            frame_reads: FrameReads::default(),
            usage: CalleeUsage::Effects,
            site: CalleeSite::ScanOnly {
                head: *range,
                kind: *kind,
            },
            continuation: resolution.continuation,
            evaluated_at: Some(evaluated_at),
        });
    }

    /// Save the callee that this evaluation selected at `call` for argument
    /// matching in the body's own scan, unless an earlier evaluation
    /// selected the same one. A call without arguments has no treatment to
    /// compare and no argument lookups, so only its attach witnesses count.
    pub(super) fn observe_call(&mut self, call: &RCall, resolution: &CalleeResolution) {
        let Some(invocation) = &self.scan.invocation else {
            return;
        };
        if self.scan.cursor.dead {
            return;
        }
        let body = invocation.body;
        let has_arguments = call
            .arguments()
            .is_ok_and(|arguments| arguments.items().len() != 0);
        let callee = has_arguments.then(|| resolution.observed_callee());
        let mut witnesses = resolution
            .attach_witnesses_within(body)
            .filter(|attach| attach.declaration.is_some())
            .peekable();
        if callee.is_none() && witnesses.peek().is_none() {
            return;
        }
        let observations = self
            .scan
            .observed_calls
            .entry(call.syntax().text_trimmed_range())
            .or_default();
        if let Some(callee) = callee {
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

    /// Only evaluate a bare call that selects one literal defined in the
    /// caller's frame (file scope, a function body or an eager block). Even
    /// a local alias of an outer function would resolve free names in the
    /// defining frame, not the caller's.
    ///
    /// Both argument and parameter lists must be empty. Within the current
    /// scan unit, skip nested helper evaluations, dead code, lazy regions
    /// and delayed values. `has_ordinary_rebinding()` also rules out calls
    /// in unordered code such as loops, where a later iteration can follow
    /// a rebinding.
    fn helper_at_call(
        &self,
        call: &RCall,
        head: &CallHead,
        resolution: &CalleeResolution,
    ) -> Option<RFunctionDefinition> {
        if self.scan.invocation.is_some() || self.scan.cursor.dead {
            return None;
        }
        if self
            .scan
            .open_scopes
            .iter()
            .any(|scope| scope.kind.is_lazy())
        {
            return None;
        }
        if self.scan.write_timing != EvalTiming::Eager || self.scan.in_delayed_value {
            return None;
        }
        let CallHead::Bare {
            name,
            kind: UseKind::Function,
            ..
        } = head
        else {
            return None;
        };
        let range = resolution.local_function?;
        if self.has_ordinary_rebinding(name) {
            return None;
        }
        if call.arguments().ok()?.items().len() != 0 {
            return None;
        }

        let root = call.syntax().ancestors().last()?;
        if !root.text_range_with_trivia().contains_range(range) {
            return None;
        }
        let function = root
            .covering_element(range)
            .ancestors()
            .filter_map(RFunctionDefinition::cast)
            .find(|function| function.syntax().text_trimmed_range() == range)?;
        if function.parameters().ok()?.items().len() != 0 {
            return None;
        }
        Some(function)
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
        invocation.ops.push(kind());
    }

    /// A `<<-` adds a possible write on this path without replacing earlier
    /// writes. Replay uses `name` and `range` to find its deferred definition.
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
                let frame = self.current_frame_identity();
                if let (SourceDestination::Current, Some(frame)) = (destination, frame) {
                    self.observe_imports(range, ObservedFrame::Private(frame), &files);
                }
                let mut attaches: SmallVec<[AttachedPackage; 1]> = files
                    .into_iter()
                    .filter_map(|file| file.target)
                    .flat_map(|target| target.attaches)
                    .collect();
                if attaches.is_empty() {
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
    /// file is kept once per frame, even when this call sources it twice,
    /// as `c("a.R", "a.R")` does.
    fn observe_imports(&mut self, range: TextRange, frame: ObservedFrame, files: &[SourcedFile]) {
        let observations = self.scan.observed_calls.entry(range).or_default();
        for target in files.iter().filter_map(|file| file.target.as_ref()) {
            let file = ObservedFile {
                frame,
                url: target.url.clone(),
            };
            observations.imports.entry(file).or_insert_with(|| {
                target
                    .exports
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect()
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
