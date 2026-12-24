//! What evaluations of a helper tell the scan of its written body about each
//! call there.

use std::rc::Rc;

use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use indexmap::IndexMap;
use indexmap::IndexSet;
use rustc_hash::FxBuildHasher;
use rustc_hash::FxHashSet;
use url::Url;

use crate::effects::CalleeResolution;
use crate::effects::DroppedAttach;
use crate::effects::ObservedCallee;
use crate::resolver::ImportsResolver;
use crate::semantic_index::builder::records::SourcedFile;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::use_def_map::WritePosition;

type FxIndexMap<K, V> = IndexMap<K, V, FxBuildHasher>;
type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

/// Callees and imports observed across evaluations of one call in a
/// helper's body.
#[derive(Default)]
pub(in crate::semantic_index::builder) struct CallObservations {
    /// Each distinct callee that evaluations selected at a call with
    /// arguments, in the order first selected. The body's own scan matches
    /// each against the written call, so the first that accepts the call
    /// supplies the representative treatment.
    pub(in crate::semantic_index::builder) callees: Vec<ObservedCallee>,
    /// Dropped attaches in the body that challenged an observed callee and
    /// supply a declaration. An attach can explain an ambiguity in the
    /// body's own scan only if that scan also considers the function it
    /// supplies (see [`CalleeResolution::explain_attach_dispute()`]).
    pub(in crate::semantic_index::builder) witnesses: Vec<DroppedAttach>,
    /// The files that evaluations sourced at this call into the global
    /// frame or into a frame with a written identity, each once per frame,
    /// in the order first sourced. At a call that entered a helper, the
    /// files whose global imports reach that helper's exit, in the order
    /// first seen there, with the names that reach it in some evaluation.
    /// The body's own scan adds them as possible imports (see
    /// `scan_observed_imports()`).
    pub(in crate::semantic_index::builder) imports:
        FxIndexMap<ObservedFile, Rc<FxIndexSet<String>>>,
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
pub(in crate::semantic_index::builder) struct ObservedFile {
    pub(in crate::semantic_index::builder) frame: ObservedFrame,
    pub(in crate::semantic_index::builder) url: Url,
}

/// The names imported from one file, in the order first observed. At a
/// helper call, a name counts only if it reaches the helper's exit in at
/// least one evaluation.
pub(in crate::semantic_index::builder) struct ObservedImport {
    pub(in crate::semantic_index::builder) file: ObservedFile,
    pub(in crate::semantic_index::builder) names: Rc<FxIndexSet<String>>,
}

impl ObservedImport {
    /// Omit names the body's own scan already imports from this file into
    /// the global frame. Keep private imports even if the same name also
    /// reaches the global frame. Return `None` if no names remain.
    pub(in crate::semantic_index::builder) fn without_global(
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
pub(in crate::semantic_index::builder) enum ObservedFrame {
    /// At the helper call, the import goes to the script's file frame
    /// ([`SourceDestination::FileFrame`]) or the calling body's global view
    /// ([`SourceDestination::DeferredGlobal`]). The helper's own scan
    /// places it in the helper's global view in either case.
    ///
    /// [`SourceDestination::FileFrame`]: crate::semantic_index::builder::records::SourceDestination::FileFrame
    /// [`SourceDestination::DeferredGlobal`]: crate::semantic_index::builder::records::SourceDestination::DeferredGlobal
    Global,
    /// The frame with this written identity (see
    /// `current_frame_identity()`).
    Private(TextRange),
}

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// A global import reaches every enclosing body being evaluated. In
    /// `f <- function(x) { g(x); source(p) }`, the written `g(x)` hides what
    /// `g()` sourced from `f`'s own scan. So keep, at `call`, the global
    /// imports of the body that may supply their name where the body
    /// returns, for the enclosing body's own scan of that call (see
    /// `scan_observed_imports()`). The outermost call needs none, since the
    /// walk applies its effects. Imports made before `body_start` can still
    /// reach the exit, but they don't belong to `call`.
    ///
    /// Keep only the names that reach the exit. In `source('a.R');
    /// source('b.R')`, `b.R` replaces `a.R`'s `y`, which must not come back
    /// at the written call. Different evaluations of one call may end with
    /// different names of the same file, so a site keeps the union.
    pub(super) fn observe_exit_imports(&mut self, call: TextRange, body_start: WritePosition) {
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

    /// Save the callee that this evaluation selected at `call` for argument
    /// matching in the body's own scan, unless an earlier evaluation
    /// selected the same one. A call without arguments has no treatment to
    /// compare and no argument lookups, so only its attach witnesses count.
    pub(in crate::semantic_index::builder) fn observe_call(
        &mut self,
        call: &RCall,
        resolution: &CalleeResolution,
    ) {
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
    pub(in crate::semantic_index::builder) fn observe_evaluated_block(
        &mut self,
        quoted: &RCall,
        block: TextRange,
    ) {
        if self.scan.invocation.is_none() || self.scan.cursor.dead {
            return;
        }
        self.scan
            .observed_calls
            .entry(quoted.syntax().text_trimmed_range())
            .or_default()
            .add_callee(ObservedCallee::EvaluatedBlock { block });
    }

    /// Keep the files that a `source()` at `range` in the helper's body
    /// sourced into `frame`, for the body's own scan of that call. Each
    /// file is kept once per call and frame, even when this call sources
    /// it twice, as `c("a.R", "a.R")` does. A global import also reaches
    /// the enclosing bodies being evaluated, which keep it at their calls
    /// when the helper returns (see `observe_exit_imports()`).
    pub(super) fn observe_imports(
        &mut self,
        range: TextRange,
        frame: ObservedFrame,
        files: &[SourcedFile],
    ) {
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
}
