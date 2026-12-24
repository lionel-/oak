//! Applies the effects the scan recorded for a call or binding operator: its own,
//! those of a helper evaluated there, and possible imports seen while evaluating
//! the enclosing helper.

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstPtr;
use biome_rowan::TextRange;
use itertools::Either;
use oak_index_vec::Idx;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use url::Url;

use crate::effects::AssignBinding;
use crate::resolver::ExportFact;
use crate::resolver::ImportsResolver;
use crate::semantic_index::builder::attaches::OperationInput;
use crate::semantic_index::builder::control::LoopVisitor;
use crate::semantic_index::builder::control::Walk;
use crate::semantic_index::builder::invocation::EffectOpKind;
use crate::semantic_index::builder::invocation::InvocationRecord;
use crate::semantic_index::builder::invocation::ObservedFrame;
use crate::semantic_index::builder::invocation::ObservedImport;
use crate::semantic_index::builder::records::AttachedPackage;
use crate::semantic_index::builder::records::CallRecord;
use crate::semantic_index::builder::records::SourceDestination;
use crate::semantic_index::builder::records::SourcedFile;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::AttachRegion;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::DefinitionId;
use crate::semantic_index::DefinitionKind;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::ScopeId;
use crate::semantic_index::SemanticCall;
use crate::semantic_index::SemanticCallKind;
use crate::semantic_index::SourceRank;
use crate::semantic_index::SymbolFlags;
use crate::source_operation::SourceOperationLink;
use crate::use_def_map::HelperWriteId;
use crate::use_def_map::RecordedExports;
use crate::use_def_map::Write;
use crate::use_def_map::WriteOrigins;
use crate::use_def_map::WriteRank;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    // Handle effects recognised by the scan and emit semantic calls
    pub(super) fn walk_semantic_call(&mut self, call: &aether_syntax::RCall, record: CallRecord) {
        let CallRecord {
            attach,
            source,
            operation_input,
            single_file,
            destination,
            observed_imports,
            assign,
            invocation,
            return_early,
            continuation: _,
            arguments: _,
            lookups: _,
            frame_reads: _,
            transfers_control: _,
        } = record;

        if let Some((attach, coverage)) = attach {
            self.walk_attach_call(call, attach, coverage);
        }
        if !source.is_empty() {
            self.walk_source_call(call, source, single_file, destination, operation_input);
        }
        if !assign.is_empty() {
            self.walk_assign_call(call, assign);
        }
        if let Some(invocation) = invocation {
            self.replay_invocation(call, *invocation);
        }
        // Evaluating the enclosing helper at a call site can resolve files
        // that the body's own scan misses. Add their possible imports last
        // so a definite write by this call or a helper it enters can't
        // erase them.
        self.add_observed_imports(call, observed_imports);
        // As in the scan, writes by the arguments and the call itself
        // must reach the return target.
        if let Some(transfer) = return_early {
            LoopVisitor::<Walk>::return_early(self, transfer);
        }
    }

    fn walk_attach_call(
        &mut self,
        call: &aether_syntax::RCall,
        attach: AttachedPackage,
        coverage: Option<PathCoverage>,
    ) {
        // A runtime attach is global. Index it in the call's scope: a lazy
        // body need not run, and a disputed eager call need not attach.
        let range = call.syntax().text_trimmed_range();
        let region = self.attach_region(attach.occurrence, coverage);
        self.push_attach(attach, region, range);
    }

    /// Each emitted occurrence needs its own slot, even when two targets
    /// of one `sourceDir()` call forward the same package.
    fn push_attach(&mut self, attach: AttachedPackage, region: AttachRegion, range: TextRange) {
        let AttachedPackage {
            package,
            occurrence,
        } = attach;
        let slot = self.walk.semantic_calls.len();
        let previous = self.walk.attach_slots.insert(occurrence, slot);
        stdext::soft_assert!(previous.is_none());
        self.walk.semantic_calls.push(SemanticCall {
            kind: SemanticCallKind::Attach {
                package: package.into_string(),
                region,
            },
            range,
            scope: self.current_scope,
            operation: None,
        });
    }

    /// An interval can only describe a known effect. The scan records both
    /// whether the attach runs and where its enclosing control region ends.
    fn attach_region(
        &self,
        occurrence: AttachOccurrence,
        coverage: Option<PathCoverage>,
    ) -> AttachRegion {
        if coverage != Some(PathCoverage::Full) {
            return AttachRegion::Unknown;
        }
        match self.records.attach_effect_ends.get(&occurrence) {
            Some(&end) => AttachRegion::Conditional { end },
            None => AttachRegion::Unconditional,
        }
    }

    // `source("file.R")` creates `DefinitionKind::Import` forwarding
    // bindings for the target file's exports. They shadow earlier bindings
    // like ordinary definitions, but `resolve_definition()` follows them to
    // their definitions in the sourced file.
    //
    // Uses in the call stay in its syntactic scope. `File::sourced_by_at_top_level()`
    // needs the scope that receives the imports instead, so the `Source`
    // record uses that scope. For example, `local(source("a.R"))` in a
    // standalone script imports into file scope.
    //
    // If the scan can't resolve `local`, it records no paths. If it knows
    // the destination but can't track its frame (`SourceDestination::Untracked`),
    // the walk records the imports in the calling scope.
    //
    // Reuse the scan's targets so the walk doesn't have to extract paths
    // or resolve files again.
    fn walk_source_call(
        &mut self,
        call: &aether_syntax::RCall,
        sourced: Vec<SourcedFile>,
        single_file: bool,
        destination: Option<SourceDestination>,
        input: Option<OperationInput>,
    ) {
        let owner = self.import_owner(destination);
        let files = sourced
            .into_iter()
            .map(|file| EmittedFile::new(file, |_, exports| EmittedExports::Direct(exports)));
        self.emit_source_operation(call, files, single_file, owner, input, None);
    }

    /// Files that evaluations of the enclosing helper sourced at `call`, or
    /// under a helper they entered there, add possible imports after the
    /// call's own, even when the scan resolved no path (see
    /// `scan_observed_imports()`).
    ///
    /// An observation adds possible `Import` definitions to the current
    /// scope or the body's global view, not another `Source` record or
    /// operation rank. Replay at the helper call accounts for the packages
    /// the file attaches.
    fn add_observed_imports(&mut self, call: &aether_syntax::RCall, observed: Vec<ObservedImport>) {
        for ObservedImport { file, names } in observed {
            let destination = match file.frame {
                ObservedFrame::Global => SourceDestination::DeferredGlobal,
                ObservedFrame::Private(_) => SourceDestination::Current,
            };
            let owner = self.import_owner(Some(destination));
            for name in names.iter() {
                let write = Write::Immediate(Some(PathCoverage::Partial));
                self.add_import(call, owner, &file.url, name, write);
            }
        }
    }

    /// Where the walk records imports for the scan's `destination`. In dead
    /// code a deferred global import gets only an index entry in the calling
    /// scope, not a write to the body's global view.
    ///
    /// A body has a view of the global frame only if its scan records a
    /// global import: from one of its own global `source()` calls, from a
    /// global `source()` of a helper the body calls and the scan evaluates,
    /// or observed when the scan evaluated the body at one of its calls
    /// (see `scan_observed_imports()`). A call with no imports, for example
    /// one whose path doesn't resolve, needs none.
    fn import_owner(&self, destination: Option<SourceDestination>) -> ImportOwner {
        match destination {
            Some(SourceDestination::FileFrame) => ImportOwner::Scope(ScopeId::from(0)),
            Some(SourceDestination::DeferredGlobal) if !self.walk.cursor.dead => {
                match self.enclosing_lazy_scope(self.current_scope) {
                    Some(body) => ImportOwner::BodyGlobals(body),
                    None => {
                        stdext::debug_panic!("A global import in a body has no body");
                        ImportOwner::Scope(self.current_scope)
                    },
                }
            },
            Some(
                SourceDestination::Current |
                SourceDestination::Untracked |
                SourceDestination::DeferredGlobal,
            ) |
            None => ImportOwner::Scope(self.current_scope),
        }
    }

    /// Each target of one `source()` gets a `Source` slot, imports into
    /// `owner` and any attaches it forwards. At load time the targets share
    /// a rank, which this returns. During replay, `call` is the helper call
    /// and `replay` describes the call in the helper's body.
    fn emit_source_operation(
        &mut self,
        call: &aether_syntax::RCall,
        files: impl IntoIterator<Item = EmittedFile>,
        single_file: bool,
        owner: ImportOwner,
        input: Option<OperationInput>,
        mut replay: Option<SourceReplay<'_>>,
    ) -> Option<SourceRank> {
        let range = call.syntax().text_trimmed_range();
        // For a body's global view, keep the call's syntactic scope, even
        // inside an eager block. File scope would imply a load-time import.
        let (record_scope, owner_scope) = match owner {
            ImportOwner::Scope(scope) => (scope, Some(scope)),
            ImportOwner::BodyGlobals(_) => (self.current_scope, None),
        };

        // Only a call that runs at load time pins down what the sourced
        // file's top level can see. One inside a function body might never
        // run, or might run after the rest of this file, so we record
        // nothing there and let the sourced file fall back to whole-file
        // exports. Record before adding imports so the snapshot excludes
        // writes from this execution of the call.
        let rank = self
            .enclosing_lazy_scope(self.current_scope)
            .is_none()
            .then(|| self.walk.use_def_maps[ScopeId::from(0)].record_source_call());
        // All targets share one rank and one attach input. The first
        // `Source` slot marks where that input ends, since even the first
        // target can forward attaches between `Source` slots.
        if let Some(rank) = rank {
            let input = input.unwrap_or_default();
            stdext::soft_assert!(rank.index() == self.walk.source_operations.len());
            let first_source_slot = self.walk.semantic_calls.len();
            self.walk.source_operations.push((first_source_slot, input));
        }
        // A direct call marks where later writes in the caller's file
        // frame begin. A global `source()` in an eager block can mark that
        // point too. In a loop, a write after one call can precede the next,
        // even if the loop surrounds the block.
        let direct = rank.filter(|_| {
            single_file &&
                owner_scope == Some(ScopeId::from(0)) &&
                self.walk.loops == 0 &&
                !replay.as_ref().is_some_and(|replay| replay.in_loop) &&
                !self.walk.cursor.dead
        });

        for (
            position,
            EmittedFile {
                path,
                target,
                coverage,
            },
        ) in files.into_iter().enumerate()
        {
            // Record every sourced file, independent of whether it resolved.
            // `resolved` pins the canonical URL when resolution succeeded so
            // reflective queries (diagnostics for unresolved `source()`,
            // file-dependency views) read the outcome without re-resolving.
            let resolved = target.as_ref().map(|target| target.url.clone());
            self.walk.semantic_calls.push(SemanticCall {
                kind: SemanticCallKind::Source { path, resolved },
                range,
                scope: record_scope,
                operation: rank.map(|rank| SourceOperationLink { rank, position }),
            });

            let Some(EmittedTarget {
                url: file,
                exports,
                callees,
                attaches,
            }) = target
            else {
                continue;
            };
            stdext::soft_assert!(
                matches!(exports, EmittedExports::Replayed(_)) == replay.is_some()
            );

            for (name, write, helper_write) in exports.into_writes() {
                let proof = callees.get(&name);
                let id = self.add_import(call, owner, &file, &name, write);
                if let (Some(replay), Some(helper_write), Some((_, definition))) =
                    (replay.as_mut(), helper_write, id)
                {
                    replay.writes.bind_import(helper_write, definition);
                }
                // `record_source_resolution()` kept only the proofs that
                // hold in the destination.
                if let (Some(id), Some(proof)) = (id, proof) {
                    self.walk.independent_skips.insert(id, *proof.indexed());
                }
            }

            // A sourced `library()` attaches to R's global search path. Model it
            // as an `Attach` in this `source()` call's scope so import resolution
            // handles it like a local `library()` call.
            for attach in attaches {
                let region = match &replay {
                    Some(replay) => {
                        self.replayed_attach_region(attach.occurrence, replay.chosen_at_exit)
                    },
                    None => self.attach_region(attach.occurrence, coverage),
                };
                self.push_attach(attach, region, range);
            }
            // The call's own imports aren't later writes. Start the suffix
            // only after publishing them.
            if let Some(rank) = direct {
                self.walk.use_def_maps[ScopeId::from(0)].finish_direct_source(rank, file);
            }
        }
        rank
    }

    /// Add the `Import` definition of `name` from `file` that `call` makes
    /// in `owner`. Returns the frame scope and definition, if any.
    fn add_import(
        &mut self,
        call: &aether_syntax::RCall,
        owner: ImportOwner,
        file: &Url,
        name: &str,
        write: Write,
    ) -> Option<(ScopeId, DefinitionId)> {
        // Empty range: R's `source()` imports names implicitly (unlike
        // Python's `from x import y` where `y` appears in the text).
        // There's no text span to assign to these definitions.
        let name_range = TextRange::empty(call.syntax().text_trimmed_range().start());
        let kind = DefinitionKind::Import {
            call: AstPtr::new(call),
            file: file.clone(),
            name: name.to_string(),
        };
        match owner {
            ImportOwner::Scope(owner) => self
                .add_definition_in(owner, name, SymbolFlags::IS_BOUND, kind, name_range, write)
                .map(|id| (owner, id)),
            ImportOwner::BodyGlobals(body) => {
                let id = self.add_body_global_import(body, name, kind, name_range, write);
                Some((ScopeId::from(0), id))
            },
        }
    }

    // `assign("x", value)` binds `x` in the current scope, the same as `x <-
    // value` would. We record a `DefinitionKind::Assign` def so it feeds the
    // use-def map, `exports()`, and goto exactly like a syntactic assignment.
    // The name is not chased to its value, so an `assign("f", local)` def
    // carries no NSE, just like `f <- local`.
    fn walk_assign_call(
        &mut self,
        call: &aether_syntax::RCall,
        bindings: Vec<(AssignBinding, Option<PathCoverage>)>,
    ) {
        self.add_assign_definitions(&AnyRExpression::RCall(call.clone()), bindings);
    }

    /// Emit the `Assign` definition for a binding operator (e.g. `x %<>% f()`) the
    /// scan recognized, after its operands were collected as uses.
    pub(super) fn walk_assign_operator(&mut self, bin: &RBinaryExpression) {
        let range = bin.syntax().text_trimmed_range();
        let bindings = match self.records.call_records.get(&range) {
            Some(record) if !record.assign.is_empty() => record.assign.clone(),
            _ => return,
        };

        self.add_assign_definitions(&AnyRExpression::RBinaryExpression(bin.clone()), bindings);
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
    fn replay_invocation(&mut self, call: &RCall, record: InvocationRecord) {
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
    fn replayed_attach_region(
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

/// A [`SourcedFile`] with the information the walk needs to publish its
/// exports, either directly or when replaying a helper call.
pub(in crate::semantic_index::builder) struct EmittedFile {
    path: String,
    coverage: Option<PathCoverage>,
    /// `None` if the path didn't resolve.
    target: Option<EmittedTarget>,
}

struct EmittedTarget {
    url: Url,
    exports: EmittedExports,
    callees: FxHashMap<String, ExportFact<CalleeKind>>,
    attaches: Vec<AttachedPackage>,
}

pub(in crate::semantic_index::builder) enum EmittedExports {
    /// A direct `source()` updates the flow as the walk adds each import.
    Direct(Vec<(String, Option<PathCoverage>)>),
    /// For a `source()` in a helper, the walk publishes definitions without
    /// changing the caller's flow. Once all definitions are available,
    /// [`SemanticIndexBuilder::replay_invocation()`] applies the writes that
    /// reach each ranked call and the helper's exit.
    Replayed(RecordedExports),
}

impl EmittedFile {
    pub(in crate::semantic_index::builder) fn new(
        file: SourcedFile,
        exports: impl FnOnce(&Url, Vec<(String, Option<PathCoverage>)>) -> EmittedExports,
    ) -> Self {
        let target = file.target.map(|target| EmittedTarget {
            exports: exports(&target.url, target.exports),
            url: target.url,
            callees: target.callees,
            attaches: target.attaches,
        });
        Self {
            path: file.path,
            coverage: file.coverage,
            target,
        }
    }
}

impl EmittedExports {
    /// Each export's name and effect on the flow. During replay, the ID links
    /// the import definition to the write recorded by the scan.
    fn into_writes(self) -> impl Iterator<Item = (String, Write, Option<HelperWriteId>)> {
        match self {
            Self::Direct(exports) => Either::Left(
                exports
                    .into_iter()
                    .map(|(name, coverage)| (name, Write::Immediate(coverage), None)),
            ),
            Self::Replayed(exports) => Either::Right(
                exports
                    .into_writes()
                    .map(|(name, id)| (name, Write::PublishOnly, Some(id))),
            ),
        }
    }
}

/// Where [`SemanticIndexBuilder::emit_source_operation()`] records a
/// call's imports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImportOwner {
    /// The flow of this scope.
    Scope(ScopeId),
    /// The view of the global frame of this function body (see
    /// [`SourceDestination::DeferredGlobal`]).
    BodyGlobals(ScopeId),
}

/// What [`SemanticIndexBuilder::emit_source_operation()`] needs to emit a
/// `source()` of a helper at its call.
struct SourceReplay<'a> {
    /// The attaches still in effect when the helper returns.
    chosen_at_exit: &'a FxHashSet<AttachOccurrence>,
    in_loop: bool,
    /// Maps each import's [`HelperWriteId`] to the definition the walk creates.
    writes: &'a mut WriteOrigins,
}
