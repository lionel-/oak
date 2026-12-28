//! What `source()` calls write and attach, and which frame receives the
//! writes. This includes possible imports observed by helper evaluations.

use biome_rowan::AstNode;
use biome_rowan::TextRange;
use rustc_hash::FxHashSet;
use url::Url;

use super::arguments::VisitedOperands;
use super::flow::FlowValue;
use super::flow::TrackedFrame;
use super::ScanOrder;
use crate::effects::DeferredSource;
use crate::effects::EffectSite;
use crate::effects::Lookups;
use crate::effects::SelectedEnv;
use crate::effects::SourceEffect;
use crate::effects::SourcePath;
use crate::effects::SourceTarget;
use crate::effects::StaticValue;
use crate::resolver::ImportsResolver;
use crate::resolver::SourceContext;
use crate::resolver::SourceMiss;
use crate::resolver::SourceResolution;
use crate::resolver::WriteKinds;
use crate::semantic_index::builder::attaches::OperationInput;
use crate::semantic_index::builder::effects_resolve::LocalCompetitor;
use crate::semantic_index::builder::invocation::InvocationRecord;
use crate::semantic_index::builder::invocation::ObservedFrame;
use crate::semantic_index::builder::invocation::ObservedImport;
use crate::semantic_index::builder::records::AttachedPackage;
use crate::semantic_index::builder::records::SourceDestination;
use crate::semantic_index::builder::records::SourcedFile;
use crate::semantic_index::builder::records::SourcedTarget;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::semantic_index::AttachSite;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::ScopeId;
use crate::semantic_index::ScopeKind;
use crate::semantic_index::UseKind;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// A deferred `source()` depends on the lookups that produced its
    /// path operand, even when the value doesn't resolve to a path.
    ///
    /// Only a nonempty list of paths identifies a target. Then, as for a
    /// statically known path, commit the destination's evidence and report
    /// any local competitor saved by `resolve_effects()`. Without a target
    /// neither can explain an indexing decision.
    pub(super) fn resolve_deferred_source(
        &mut self,
        deferred: DeferredSource,
        competitor: Option<LocalCompetitor>,
        operands: &mut VisitedOperands,
    ) -> Option<SourceEffect> {
        let DeferredSource {
            operand,
            target,
            env,
            destination,
        } = deferred;
        let range = operand.syntax().text_trimmed_range();
        let Some(value) = operands.take(range) else {
            log::trace!("Source path at {range:?} unresolved: the call wasn't visited");
            return None;
        };
        if !value.lookups().is_empty() && !self.scan.cursor.dead {
            self.scan.import_dependent_write = true;
        }
        self.record_callee_imports(value.lookups().imports().cloned().collect::<Vec<_>>());
        let FlowValue::Static(data) = value else {
            log::trace!("Source path at {range:?} unresolved: the call has no static value");
            return None;
        };
        let Some(resolved) = DeferredSource::resolve(target, env, data.value().clone()) else {
            log::trace!("Source path at {range:?} unresolved: the call's value is not one path");
            return None;
        };
        if resolved.paths.is_empty() {
            return Some(resolved);
        }
        let (imports, imported_frame) = destination.into_parts();
        if (imported_frame || !imports.is_empty()) && !self.scan.cursor.dead {
            self.scan.import_dependent_write = true;
        }
        self.record_callee_imports(imports);
        if let Some(LocalCompetitor {
            name,
            kind,
            call_range,
            site,
        }) = competitor
        {
            self.report_local_competitor(&name, kind, call_range, site);
        }
        Some(resolved)
    }

    /// Resolve the paths of one `source()` call and keep each with its
    /// resolution. The walk emits one `Source` semantic call per file from
    /// them. [`Self::scan_source_call()`] applies what each file writes as it
    /// goes, so a later callee in this scope sees the sourced names.
    pub(super) fn scan_sources(
        &mut self,
        source: SourceEffect,
        range: TextRange,
        coverage: Option<PathCoverage>,
    ) -> ScannedSource {
        let SourceEffect { paths, env } = source;
        let destination = self.source_destination(env);
        // Attaches in the arguments reach the sourced files but not
        // the call head. Keep this input separate from the candidates
        // at the head's offset, and exclude the targets' own effects.
        let input = self
            .in_eager_attach_flow()
            .then(|| self.scan.attached_so_far.operation_input());
        let single_path = paths.len() == 1;
        let mut single_file = false;
        let mut files = Vec::new();
        for sourced in paths {
            let (targets, is_file) =
                self.scan_source_call(&sourced, range, env, destination, coverage);
            single_file = single_path && is_file;

            // Nothing resolved, so keep the path as written for a consumer
            // to report. A directory that holds no scanned R files lands
            // here too.
            if targets.is_empty() {
                files.push(SourcedFile {
                    path: sourced.path,
                    coverage,
                    target: None,
                });
                continue;
            }

            files.extend(targets.into_iter().map(|target| SourcedFile {
                path: sourced.path.clone(),
                coverage,
                target: Some(target),
            }));
        }
        ScannedSource {
            destination,
            files,
            input,
            single_file,
        }
    }

    /// Resolve one path and apply each target's effects in load order.
    /// A file yields at most one target, a directory one per indexed R
    /// file. An unresolved path or a deferred reload of the file being
    /// indexed yields no targets. The flag is `true` for a file and
    /// `false` for a directory, regardless of the number of targets.
    fn scan_source_call(
        &mut self,
        sourced: &SourcePath,
        source_range: TextRange,
        env: SelectedEnv,
        destination: SourceDestination,
        coverage: Option<PathCoverage>,
    ) -> (Vec<SourcedTarget>, bool) {
        // A function can source its own file without creating a load-time
        // cycle. Evaluating a helper doesn't imply a load-time call. The
        // scan can also enter a helper inside an uncalled function.
        let context = if self.in_eager_attach_flow() {
            SourceContext::Loading
        } else {
            SourceContext::Deferred
        };

        // FileOrDir prefers a file. A directory with only one entry is
        // still a directory, not a direct call of that file. Only a missing
        // file falls back to a directory: a deferred reload names this file.
        let (resolutions, is_file) = match sourced.target {
            SourceTarget::Dir(walk) => {
                (self.resolver.resolve_source_dir(&sourced.path, walk), false)
            },
            SourceTarget::File | SourceTarget::FileOrDir(_) => {
                match self.resolver.resolve_source(&sourced.path, context) {
                    Ok(resolution) => (vec![resolution], true),
                    Err(SourceMiss::DeferredSelf) => {
                        log::trace!(
                            "Source call at {source_range:?}: {:?} reloads the file being indexed from deferred code, which isn't followed",
                            sourced.path
                        );
                        self.scan.deferred_self_reload.get_or_insert(source_range);
                        return (Vec::new(), true);
                    },
                    Err(SourceMiss::NotFound) => match sourced.target {
                        SourceTarget::FileOrDir(walk) => {
                            (self.resolver.resolve_source_dir(&sourced.path, walk), false)
                        },
                        _ => (Vec::new(), true),
                    },
                }
            },
        };
        if resolutions.is_empty() {
            log::trace!(
                "Source call at {source_range:?}: no indexed R file resolved for {:?}",
                sourced.path
            );
        }

        let targets = resolutions
            .into_iter()
            .map(|resolution| {
                self.note_sourced_global_writes(&resolution, env);
                self.record_source_resolution(resolution, source_range, env, destination, coverage)
            })
            .collect();
        (targets, is_file)
    }

    /// The body's own scan may not resolve a path that a helper call did.
    /// Add those files as possible imports at `range`, a `source()` or a
    /// call that entered a helper. Oak may not have seen every call, so an
    /// observation cannot replace an earlier binding or establish a value
    /// or callee kind. Files this scan already resolved at the call, or
    /// imported through a helper it entered there, keep their ordinary
    /// coverage.
    ///
    /// The destination must match the body's global view or the same private
    /// frame (see [`Self::current_frame_identity()`]). If this scan found no
    /// destination, as for `source(path)` with an unknown `path`, use each
    /// observed destination the scan can identify. An explicitly untracked
    /// destination accepts no observations. Keep the observations for later
    /// visits in a loop.
    ///
    /// `sourced` is what this scan resolved for a direct `source()` at the
    /// call, and `entered` the record of a helper it entered there. A call
    /// that enters a helper has no declared effects, so at most one is `Some`.
    pub(in crate::semantic_index::builder) fn scan_observed_imports(
        &mut self,
        range: TextRange,
        sourced: Option<&ScannedSource>,
        entered: Option<&InvocationRecord>,
    ) {
        let Some(observations) = self.scan.observed_calls.get(&range) else {
            return;
        };
        if observations.imports.is_empty() || self.scan.invocation.is_some() {
            return;
        }
        let any_global = observations
            .imports
            .keys()
            .any(|file| file.frame == ObservedFrame::Global);
        let destination = sourced.map(|sourced| sourced.destination);
        // The evaluation found the global frame only where the file frame
        // is global, so the check here adds no dependency on loader
        // membership.
        let global = match destination {
            Some(SourceDestination::DeferredGlobal) => true,
            None => any_global && self.in_body_blocks() && self.resolver.file_frame_is_global(),
            Some(_) => false,
        };
        let private = match destination {
            Some(SourceDestination::Current) | None => self.current_frame_identity(),
            Some(_) => None,
        };
        let placement = |frame: ObservedFrame| match frame {
            ObservedFrame::Global => global.then_some(TrackedFrame::File),
            ObservedFrame::Private(frame) => {
                (private == Some(frame)).then_some(TrackedFrame::Current)
            },
        };

        // Fetch again: `file_frame_is_global()` above takes `&mut self`, and
        // calling it before the first fetch would read loader membership for
        // calls with no global observation.
        let Some(observations) = self.scan.observed_calls.get(&range) else {
            return;
        };
        let resolved: FxHashSet<_> = sourced
            .iter()
            .flat_map(|sourced| &sourced.files)
            .filter_map(|file| file.target.as_ref().map(|target| &target.url))
            .collect();
        // A helper this scan entered at the call imports into the same
        // global frame as the observed evaluations. A name it imports from
        // the same file at its exit needs no possible import. Any other
        // name still does, even from a file the helper sourced, since an
        // evaluation may source the file again after a later import
        // replaced that name.
        let entered: FxHashSet<(&Url, &str)> = match entered {
            Some(invocation) if global => invocation.exit_imports(),
            _ => FxHashSet::default(),
        };
        let added: Vec<ObservedImport> = observations
            .imports
            .iter()
            .filter(|(file, _)| placement(file.frame).is_some() && !resolved.contains(&file.url))
            .filter_map(|(file, names)| ObservedImport::without_global(file, names, &entered))
            .collect();

        let site = EffectSite::Witness(range);
        let kind = CalleeKind::Unknown;
        for import in &added {
            let Some(tracked) = placement(import.file.frame) else {
                continue;
            };
            for name in import.names.iter() {
                self.note_write_in(tracked, name);
                self.scan.bound_so_far.possible_write(
                    tracked,
                    name,
                    kind,
                    site,
                    Lookups::default(),
                );
                self.record_sites_in(
                    tracked,
                    name.clone(),
                    site,
                    kind.competes(UseKind::Function).then_some(site),
                );
            }
        }
        self.records
            .call_records
            .entry(range)
            .or_default()
            .observed_imports = added;
    }

    /// Match a private `source()` destination across a helper evaluation
    /// and the body's own scan by the range of the innermost open scope
    /// that owns bindings (see [`OpenScope::frame`]). With no such scope,
    /// use the function scope's range, which is [`frame_identity()`]. File scope and blocks whose frame may be
    /// shared or unidentified have no private frame identity.
    ///
    /// [`OpenScope::frame`]: super::OpenScope::frame
    /// [`frame_identity()`]: super::frame_identity
    pub(in crate::semantic_index::builder) fn current_frame_identity(&self) -> Option<TextRange> {
        let innermost = self
            .scan
            .open_scopes
            .iter()
            .rev()
            .find(|scope| scope.kind.owns_bindings());
        match innermost {
            Some(scope) => scope.frame,
            None => {
                let scope = &self.scopes[self.current_scope];
                (scope.kind == ScopeKind::Function).then_some(scope.range)
            },
        }
    }

    /// Where the selected environment is relative to the frame being scanned.
    pub(super) fn source_destination(&self, env: SelectedEnv) -> SourceDestination {
        if env.is_caller(self.scan_scope_is_global()) {
            SourceDestination::Current
        } else if self.in_file_blocks() && self.resolver.file_frame_is_global() {
            SourceDestination::FileFrame
        } else if self.in_body_blocks() && self.resolver.file_frame_is_global() {
            SourceDestination::DeferredGlobal
        } else {
            SourceDestination::Untracked
        }
    }

    /// Whether only eager `Nested` blocks separate the call from file scope.
    /// A disputed block qualifies. If a global `source()` runs in it, the
    /// destination is still global. Coverage records whether the import is
    /// definite, independently of where it belongs.
    ///
    /// An unidentified environment, as in `with(e, ...)`, doesn't qualify
    /// because its scope is the distinct `ScopeKind::UnidentifiedNested`
    /// variant, not `ScopeKind::Nse(EvalEnv::Nested, _)`.
    pub(super) fn in_file_blocks(&self) -> bool {
        self.current_scope == ScopeId::from(0) && self.in_eager_nested_blocks()
    }

    /// Whether only eager `Nested` blocks separate the call from the
    /// function body being scanned, as [`Self::in_file_blocks()`] requires
    /// for file scope. A helper evaluated in the body qualifies too: its
    /// body is scanned as such a block in the body's flow.
    pub(super) fn in_body_blocks(&self) -> bool {
        self.scopes[self.current_scope].kind == ScopeKind::Function && self.in_eager_nested_blocks()
    }

    fn in_eager_nested_blocks(&self) -> bool {
        self.scan
            .open_scopes
            .iter()
            .all(|scope| scope.kind == ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager))
    }

    /// Whether a scope between the function body being scanned and the
    /// file scope may bind `name`, earlier or later than the body's
    /// definition. A lookup from the body then finds that binding before
    /// the global one.
    fn inherited_local_may_bind(&self, name: &str) -> bool {
        self.ancestor_scope_ids(self.current_scope)
            .skip(1)
            .take_while(|scope| *scope != ScopeId::from(0))
            .any(|scope| self.scope_binds_anywhere(scope, name))
    }

    /// Both forms of `source()` forward the file's [`WriteKinds::GLOBAL`]
    /// targets. A global `source()` also makes the file's own frame global,
    /// so its exports, non-exported writes and delayed writes count too.
    /// Calls in function bodies don't contribute to [`WriteKinds::GLOBAL`].
    fn note_sourced_global_writes(&mut self, resolution: &SourceResolution, env: SelectedEnv) {
        if self.scan.cursor.dead || self.current_scope != ScopeId::from(0) {
            return;
        }
        let writes = &resolution.writes;
        let kinds = match env {
            SelectedEnv::Global => {
                for (name, _) in &resolution.exports {
                    self.scan.global_writes.insert(name);
                }
                WriteKinds::NON_EXPORTED
                    .union(WriteKinds::LAZY)
                    .union(WriteKinds::GLOBAL)
            },
            SelectedEnv::Caller => WriteKinds::GLOBAL,
        };
        for (name, target_kinds) in writes.targets() {
            if target_kinds.intersects(kinds) {
                self.scan.global_writes.insert(name);
            }
        }
        if writes.incomplete().intersects(kinds) {
            self.scan.global_writes.mark_incomplete();
        }
    }

    /// Apply what running a sourced file writes. Its top-level code may
    /// modify some names and binds its exports, establishing the constants
    /// they hold when it ends. Its closures may assign their `<<-` targets at
    /// any later time, so these join the file's own `<<-` targets. Its
    /// delayed writes may assign their targets at any later time in the frame
    /// it runs in, so they veto those names there. A file with dynamic
    /// exports may bind any name, without invalidating known bindings.
    ///
    /// Constants describe the frame the sourced code runs in, so they are
    /// established only when the scan tracks that frame (see
    /// [`SourceDestination`]).
    ///
    /// When the file runs in a private frame, [`WriteKinds::GLOBAL`] marks
    /// names it may write elsewhere. The report doesn't say whether it also
    /// binds those names privately. The scan therefore treats each as a
    /// possible write in both frames and trusts no constant for either.
    ///
    /// Trust a constant or callee kind marked [`ExportFact::requires_global_frame`]
    /// only when the imports reach this file's frame and that frame is global.
    /// Keep the requirement on the imported fact. A call that selects the
    /// global environment, such as `source(p)`, adds the same requirement
    /// because its writes would bypass a private file frame.
    ///
    /// [`ExportFact::requires_global_frame`]: crate::resolver::ExportFact::requires_global_frame
    fn record_source_resolution(
        &mut self,
        resolution: SourceResolution,
        source_range: TextRange,
        env: SelectedEnv,
        destination: SourceDestination,
        coverage: Option<PathCoverage>,
    ) -> SourcedTarget {
        let SourceResolution {
            url,
            mut exports,
            packages,
            writes,
            constants,
            mut callees,
        } = resolution;
        // The scan treats file scope as global here. Only a source into
        // a nested caller needs separate handling for global writes.
        let private = destination == SourceDestination::Current && !self.scan_scope_is_global();
        // In a function body, `TrackedFrame::File` is the inherited frame,
        // which stands for the global frame as well as the frames between.
        let frame = match destination {
            SourceDestination::FileFrame | SourceDestination::DeferredGlobal => TrackedFrame::File,
            SourceDestination::Current | SourceDestination::Untracked => TrackedFrame::Current,
        };
        // A frame the scan doesn't track may still be reached by lookups
        // from here, so a delayed write landing there vetoes its target
        // file-wide, as a `<<-` target does.
        let (super_kinds, veto_kinds) = match destination {
            SourceDestination::Current |
            SourceDestination::FileFrame |
            SourceDestination::DeferredGlobal => (WriteKinds::SUPER, WriteKinds::LAZY),
            SourceDestination::Untracked => (
                WriteKinds::SUPER.union(WriteKinds::LAZY),
                WriteKinds::empty(),
            ),
        };
        let own_kinds = WriteKinds::NON_EXPORTED
            .union(WriteKinds::SUPER)
            .union(WriteKinds::LAZY)
            .union(WriteKinds::UNPLACED);
        let frame_kinds = if private {
            own_kinds
        } else {
            own_kinds.union(WriteKinds::GLOBAL)
        };
        // `note_sourced_global_writes()` reports a forwarded global write
        // as `GLOBAL`. When the frame write needs no summary to reach its
        // frame, keep a write that is only global out of the summary, so it
        // isn't also reported as `NON_EXPORTED`: a file sourcing this one
        // privately would then invalidate frames the write can't reach.
        let summarized_kinds =
            if destination != SourceDestination::Untracked && self.in_file_blocks() {
                own_kinds
            } else {
                frame_kinds
            };
        // An unplaced write, as in `assign("p", v, envir = e)` or
        // `evalq(p <- v, e)`, may land in the current frame or any frame
        // enclosing it, wherever the file runs. With a `FileFrame` or
        // `DeferredGlobal` destination, apply it to the current frame too.
        // On block exit, invalidate the values it could have changed in an
        // enclosing frame.
        //
        // With a `FileFrame` or `DeferredGlobal` destination, every other
        // kind lands in the global frame: the file runs in the global
        // environment, so its `<<-` and `inherits = TRUE` writes reach no
        // other frame. With a `Current` destination, `<<-` from the file's
        // closures and from its `local()` blocks, which `NON_EXPORTED`
        // includes, can reach frames enclosing the current one, so these
        // escape too. Delayed writes veto the name in the frame the file
        // runs in. Global writes are handled separately. With an untracked
        // destination, any of these writes could escape.
        let global_destination = matches!(
            destination,
            SourceDestination::FileFrame | SourceDestination::DeferredGlobal
        );
        let escape_kinds = match destination {
            SourceDestination::Current => WriteKinds::NON_EXPORTED
                .union(WriteKinds::SUPER)
                .union(WriteKinds::UNPLACED),
            SourceDestination::FileFrame | SourceDestination::DeferredGlobal => {
                WriteKinds::UNPLACED
            },
            SourceDestination::Untracked => frame_kinds,
        };
        for (name, kinds) in writes.targets() {
            if kinds.intersects(super_kinds) {
                self.scan.super_targets.insert(name);
            }
            if kinds.intersects(veto_kinds) {
                self.scan.bound_so_far.veto(frame, name);
            }
            if kinds.intersects(summarized_kinds) {
                self.possible_write_in(frame, name);
            } else if kinds.intersects(frame_kinds) {
                self.possible_write_unsummarized(frame, name);
            }
            if global_destination && kinds.contains(WriteKinds::UNPLACED) {
                self.possible_write_in(TrackedFrame::Current, name);
            }
            if kinds.contains(WriteKinds::UNPLACED) {
                self.note_unplaced_write(Some(name));
            }
            if kinds.intersects(escape_kinds) {
                self.mark_untracked(name);
            }
            if private && kinds.contains(WriteKinds::GLOBAL) {
                self.possible_write_in(TrackedFrame::Current, name);
                self.possible_global_write(name, kinds.contains(WriteKinds::LAZY));
            }
        }
        if writes.incomplete().intersects(super_kinds) {
            self.scan.super_targets.mark_incomplete();
        }
        if writes.incomplete().intersects(veto_kinds) {
            self.scan.bound_so_far.veto_all(frame);
        }
        if writes.incomplete().contains(WriteKinds::UNPLACED) {
            self.note_unplaced_write(None);
        }
        // A write the report can't name may escape the frame like the
        // named targets above.
        let escapes_unnamed = writes.incomplete().intersects(escape_kinds) ||
            (private && writes.incomplete().contains(WriteKinds::GLOBAL));
        if escapes_unnamed && !self.scan.cursor.dead {
            self.scan.escaping_effects += 1;
        }

        // Checking whether the file frame is global makes the index depend
        // on loader membership. Avoid that dependency here unless an imported
        // constant or callee kind needs the check.
        let qualified = constants
            .values()
            .any(|constant| constant.requires_global_frame) ||
            callees.values().any(|callee| callee.requires_global_frame);
        let global_frame = qualified &&
            match destination {
                SourceDestination::FileFrame | SourceDestination::DeferredGlobal => true,
                SourceDestination::Current => {
                    self.scan_scope_is_global() && self.resolver.file_frame_is_global()
                },
                SourceDestination::Untracked => false,
            };
        let selects_global = env == SelectedEnv::Global;

        // Sourced names originate in another file, so they have no binding site
        // here. Anchor the overwrite range at the `source()` call instead.
        // Cache caller-relative coverage so the walk uses the same decision.
        for (name, export_coverage) in &mut exports {
            let in_doubt = private && writes.kinds(name).contains(WriteKinds::GLOBAL);
            // A binding between the body and the global frame hides the
            // import from the body without undoing it, so the name stays
            // bound but neither its value nor its callee kind holds.
            let shadowed = destination == SourceDestination::DeferredGlobal &&
                self.inherited_local_may_bind(name);
            let tracked = destination != SourceDestination::Untracked && !in_doubt && !shadowed;
            let callee = callees.get(name).copied().unwrap_or_default();
            let kind = if tracked &&
                !self.is_vetoed_in(frame, name) &&
                self.scan.visit.order == ScanOrder::AtSite &&
                self.scan.visit.write_timing == EvalTiming::Eager
            {
                callee.holds_in(global_frame).copied().unwrap_or_default()
            } else {
                CalleeKind::Unknown
            };
            let kind_lookups =
                Lookups::requiring_global_frame(selects_global || callee.requires_global_frame);
            if destination == SourceDestination::Untracked {
                self.mark_untracked(name);
            }
            if !kind.skips(UseKind::Function) {
                callees.remove(name);
            }
            // Even full coverage in the sourced file can't rule out an
            // earlier binding here if the export may be global instead.
            *export_coverage = if in_doubt {
                None
            } else {
                compose_source_coverage(coverage, *export_coverage)
            };
            if *export_coverage != Some(PathCoverage::Full) {
                let site = EffectSite::from_coverage(*export_coverage, source_range);
                self.note_write_in(frame, name);
                self.scan
                    .bound_so_far
                    .possible_write(frame, name, kind, site, kind_lookups);
                self.record_sites_in(
                    frame,
                    name.clone(),
                    site,
                    kind.competes(UseKind::Function).then_some(site),
                );
                continue;
            }
            let constant = if tracked && self.scan.visit.order == ScanOrder::AtSite {
                constants.get(name).and_then(|constant| {
                    let value = constant.holds_in(global_frame)?;
                    Some((value, constant.requires_global_frame))
                })
            } else {
                None
            };
            let value = match constant {
                Some((value, requires_global_frame)) => FlowValue::Static(StaticValue::sourced(
                    value.clone(),
                    selects_global || requires_global_frame,
                )),
                None => FlowValue::Other(kind, kind_lookups),
            };
            self.record_binding_in(frame, name.clone(), source_range, |_| value);
        }

        if writes.has_dynamic_exports() {
            self.unknown_write();
        }

        let mut attaches = Vec::with_capacity(packages.len());
        for package in packages {
            // A function or lazy NSE scope has no pinned caller. Its
            // forwarded packages can mask a callee but cannot establish a
            // new declaration. File hooks share the file's arena scope.
            let mask_only = coverage == Some(PathCoverage::Full) &&
                self.scopes[self.current_scope].kind.is_lazy();
            // Full coverage applies only to paths that reach the call. A
            // forwarded attach can still end at the close of an `if` arm.
            let occurrence = self.record_attach(&package, source_range, coverage);
            if mask_only {
                self.scan.mask_only_attaches.insert(occurrence);
                self.scan.attached_so_far.include(AttachSite {
                    package: package.clone(),
                    range: source_range,
                    occurrence,
                });
            }
            attaches.push(AttachedPackage {
                package: package.into_boxed_str(),
                occurrence,
            });
        }
        SourcedTarget {
            url,
            exports,
            callees,
            attaches,
        }
    }

    /// Account for a global write reported by a file sourced into a private
    /// frame. If only eager blocks separate the call from a global file
    /// frame, the write can change that frame but not the intervening ones.
    /// This holds even for disputed blocks (see [`Self::source_destination()`]).
    /// In a function body of a script, the write changes the inherited
    /// frame, which stands for the global frame (see
    /// [`SourceDestination::DeferredGlobal`]).
    /// If the file frame is global but the scan can't update it directly,
    /// as in a hook, propagate the invalidation on each block exit. Without
    /// a tracked destination, a delayed write must veto the name file-wide.
    ///
    /// [`Self::note_sourced_global_writes()`] already reports the write as
    /// [`WriteKinds::GLOBAL`]. Adding it to the file frame's summary could
    /// also report it as [`WriteKinds::NON_EXPORTED`], making importers
    /// invalidate intervening frames the global write can't reach.
    fn possible_global_write(&mut self, name: &str, lazy: bool) {
        if !self.scan.cursor.dead {
            self.scan.escaping_effects += 1;
        }
        let in_blocks = self.in_file_blocks() || self.in_body_blocks();
        if in_blocks && self.resolver.file_frame_is_global() {
            self.possible_write_unsummarized(TrackedFrame::File, name);
            if lazy {
                self.scan.bound_so_far.veto(TrackedFrame::File, name);
            }
            return;
        }
        if self.current_scope == ScopeId::from(0) && self.resolver.file_frame_is_global() {
            self.mark_untracked(name);
        }
        if lazy {
            self.scan.super_targets.insert(name);
        }
    }
}

/// What the scan resolved for one `source()` call whose effects it applied,
/// for the call's `CallRecord` or, in a helper evaluation, for
/// `record_invocation_source()`. `files` and `input` are the record's
/// `source` and `operation_input`.
pub(in crate::semantic_index::builder) struct ScannedSource {
    pub(in crate::semantic_index::builder) destination: SourceDestination,
    pub(in crate::semantic_index::builder) files: Vec<SourcedFile>,
    pub(in crate::semantic_index::builder) input: Option<OperationInput>,
    pub(in crate::semantic_index::builder) single_file: bool,
}

/// Both the call and the export must execute. Two partial coverages alone
/// establish nothing about whether their paths overlap.
fn compose_source_coverage(
    call: Option<PathCoverage>,
    export: Option<PathCoverage>,
) -> Option<PathCoverage> {
    match (call, export) {
        (Some(PathCoverage::Full), other) | (other, Some(PathCoverage::Full)) => other,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::compose_source_coverage;
    use super::PathCoverage;

    #[test]
    fn source_coverage_composition() {
        let full = Some(PathCoverage::Full);
        let partial = Some(PathCoverage::Partial);
        for coverage in [full, partial, None] {
            assert_eq!(compose_source_coverage(full, coverage), coverage);
            assert_eq!(compose_source_coverage(coverage, full), coverage);
            assert_eq!(compose_source_coverage(None, coverage), None);
            assert_eq!(compose_source_coverage(coverage, None), None);
        }
        assert_eq!(compose_source_coverage(partial, partial), None);
    }
}
