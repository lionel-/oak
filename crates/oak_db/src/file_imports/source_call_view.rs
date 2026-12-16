//! A sourcing file seen from the file it sources, as of its `source()` calls.

use std::iter;

use oak_semantic::semantic_index::CalleeKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::DefinitionId;
use rustc_hash::FxHashSet;

use crate::definition::trace_replacements_locally;
use crate::definition::LocalReplacementTrace;
use crate::definition::OriginOrder;
use crate::file_bindings::merged_kind;
use crate::lookup_counts::count_work;
use crate::BindingKind;
use crate::Db;
use crate::Definition;
use crate::File;
use crate::Name;

/// A sourcing file's bindings at one or more load-time `source()` calls of the
/// same target. Eager reads in the target see only the definitions that
/// reach these calls. Lazy reads can also see later writes.
///
/// Stores call ranks rather than names, definitions or offsets. Edits that
/// preserve these ranks leave the view equal, even if bindings or offsets
/// change. Name lookup reads [`File::binding_at_source_call()`], tracked
/// separately for each name at each call. Completions read
/// [`File::listing_at_source_calls()`], tracked once for the whole view.
///
/// Built by `PinnedCalls::call_view()` for eager reads and by
/// [`File::lazy_source_calls()`] for deferred reads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceCallView {
    file: File,
    first: SourceRank,
    rest: Vec<SourceRank>,
}

impl SourceCallView {
    /// The view at the calls `first` and `rest` in `file`.
    pub(super) fn at_calls(
        file: File,
        first: SourceRank,
        rest: impl IntoIterator<Item = SourceRank>,
    ) -> Self {
        // SourcingEdges groups the sites in walk order and keeps only
        // the first occurrence of a target within one call.
        let rest: Vec<_> = rest.into_iter().collect();
        stdext::soft_assert!(iter::once(&first)
            .chain(&rest)
            .is_sorted_by(|left, right| left < right));
        count_work!(SourceCallView);
        Self { file, first, rest }
    }

    /// The file holding the `source()` calls.
    pub fn file(&self) -> File {
        self.file
    }

    /// The ranks of the `source()` calls, sorted. A rank is a position among
    /// the load-time calls in the current version of the file, so a rank kept
    /// across an edit can name a different call.
    pub fn ranks(&self) -> impl Iterator<Item = SourceRank> + '_ {
        iter::once(self.first).chain(self.rest.iter().copied())
    }

    pub(crate) fn first_rank(&self) -> SourceRank {
        self.first
    }

    /// The inherited-shadow lint needs only presence and independent skip
    /// evidence at these ranks, never the caller's final value or a type.
    pub(crate) fn callee(&self, db: &dyn Db, name: &str) -> Option<(bool, CalleeKind)> {
        let index = self.file.semantic_index(db);
        let mut definite = true;
        let kind = self
            .ranks()
            .filter_map(|rank| {
                let bindings = index.bindings_at_source(rank, name);
                definite &= bindings.is_some_and(|bindings| !bindings.may_be_unbound());
                bindings.map(|bindings| index.binding_kind(ScopeId::from(0), bindings))
            })
            .reduce(CalleeKind::join)?;
        Some((definite, kind))
    }

    /// Whether `name` is bound at the view's calls as a lookup walk covers
    /// it, joined from [`File::source_call_binds()`] at each call: `binds`
    /// when some definition resolves at some call, `bound` when the name is
    /// bound on every path to every call.
    pub(crate) fn binds(&self, db: &dyn Db, name: Name<'_>) -> SourceCallBinds {
        let mut binds = false;
        let mut bound = true;
        for rank in self.ranks() {
            count_work!(SourceCallBinding);
            let at_call = self.file.source_call_binds(db, rank, name);
            binds |= at_call.binds;
            bound &= at_call.bound;
        }
        SourceCallBinds { binds, bound }
    }

    /// `name`'s definitions at the view's calls, as [`Self::binding()`]
    /// joins them, for a reader that asks for a step's candidates.
    pub(crate) fn definitions<'db>(
        &self,
        db: &'db dyn Db,
        name: Name<'db>,
    ) -> Vec<Definition<'db>> {
        count_work!(SourceCallCandidates, 1 + self.rest.len());
        self.join(db, name).definitions
    }

    /// Joins `name`'s definitions and boundness across the view's calls in
    /// rank order.
    pub(crate) fn binding<'db>(&self, db: &'db dyn Db, name: Name<'db>) -> SourceCallBinding<'db> {
        count_work!(SourceCallBinding, 1 + self.rest.len());
        self.join(db, name)
    }

    fn join<'db>(&self, db: &'db dyn Db, name: Name<'db>) -> SourceCallBinding<'db> {
        let mut definitions: Vec<Definition<'db>> = Vec::new();
        let mut bound_somewhere = false;
        let mut bound_everywhere = true;
        for rank in self.ranks() {
            let Some(at_call) = self.file.binding_at_source_call(db, rank, name) else {
                bound_everywhere = false;
                continue;
            };
            bound_somewhere = true;
            bound_everywhere &= at_call.definite;
            for definition in &at_call.definitions {
                if !definitions.contains(definition) {
                    definitions.push(*definition);
                }
            }
        }
        let boundness = match (bound_somewhere, bound_everywhere) {
            (false, _) => Boundness::Unbound,
            (true, false) => Boundness::Possible,
            (true, true) => Boundness::Definite,
        };
        SourceCallBinding {
            definitions,
            boundness,
        }
    }

    /// The names with definitions at the view's calls, each with its
    /// definitions and kinds, for completions. See
    /// [`File::listing_at_source_calls()`].
    pub(crate) fn listing<'db>(&self, db: &'db dyn Db) -> &'db [ListedName<'db>] {
        self.file
            .listing_at_source_calls(db, self.ranks().collect())
    }
}

/// Direct calls share a suffix starting at the earliest call. A caller
/// can also load the same file from a loop or a nested scope, where we
/// only know its end-of-file state.
#[derive(Debug, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum LazySourceCalls {
    Direct(SourceCallView),
    EndOfFile,
    Both(SourceCallView),
}

impl LazySourceCalls {
    /// A direct view comes first, then the end-of-file alternative, if any.
    pub(crate) fn views(&self) -> impl Iterator<Item = Option<&SourceCallView>> {
        let direct = match self {
            Self::Direct(view) | Self::Both(view) => Some(view),
            Self::EndOfFile => None,
        };
        let end = !matches!(self, Self::Direct(_));
        direct.into_iter().map(Some).chain(end.then_some(None))
    }
}

/// A name in [`SourceCallView::listing()`].
#[derive(Debug, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct ListedName<'db> {
    pub(crate) name: Name<'db>,
    /// Definitions at the latest call first, and within one call the latest
    /// definition first, without duplicates. A replacement write reaching a
    /// call is listed at the definitions it modifies, from
    /// [`trace_replacements_locally()`], as completions list replacements
    /// elsewhere: those of its own file, and those a `source()` import
    /// reaching its root forwards to. A definition the write's root could
    /// only find through full use lookup, such as a binding of a file that
    /// sources this one, is not listed.
    ///
    /// Each definition comes with its kind. A definition in the sourcing file
    /// takes the kind merged across every listed definition of the name. That
    /// kind is unknown when one of them lies in another file, as when an
    /// earlier `source()` import reaches a call or a replacement's root, or
    /// when a replacement's root may read a binding the trace doesn't list. A
    /// definition in another file takes that file's [`File::bindings()`]
    /// kind.
    pub(crate) bindings: Vec<(Definition<'db>, BindingKind)>,
}

/// What a [`SourceCallView`] binds a name to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceCallBinding<'db> {
    /// Reaching definitions in call-rank order, then definition order within
    /// the sourcing file, with duplicates omitted. An earlier `source()` call's
    /// import is replaced in place by definitions from its target's exports.
    ///
    /// This can be empty even when the name is bound. An import still counts
    /// as a binding if no target definition resolves.
    pub(crate) definitions: Vec<Definition<'db>>,
    pub(crate) boundness: Boundness,
}

impl SourceCallBinding<'_> {
    /// Whether a definition reaches at least one call, even if resolving
    /// imports leaves [`Self::definitions`] empty.
    pub(crate) fn is_bound(&self) -> bool {
        self.boundness != Boundness::Unbound
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Boundness {
    /// No definition of the name reaches any of the calls.
    Unbound,
    /// Some definition reaches a call, but the name may be unbound on a path
    /// to it or at another call.
    Possible,
    /// Bound on every path to every call.
    Definite,
}

/// Whether a name is bound at one `source()` call as a lookup walk covers it,
/// from [`File::source_call_binds()`], or at several, from
/// [`SourceCallView::binds()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct SourceCallBinds {
    /// Some definition of the name resolves at a call.
    pub(crate) binds: bool,
    /// The name is bound on every path to every call. Read only when
    /// [`Self::binds`].
    pub(crate) bound: bool,
}

/// The bindings of a name at one `source()` call, from
/// [`File::binding_at_source_call()`].
#[derive(Debug, PartialEq, Eq, salsa::SalsaValue)]
pub struct BindingAtSourceCall<'db> {
    /// See [`SourceCallBinding::definitions`].
    definitions: Vec<Definition<'db>>,
    /// The name is bound on every path to the call.
    definite: bool,
}

impl<'db> BindingAtSourceCall<'db> {
    /// The definitions that reach the call, as
    /// [`SourceCallBinding::definitions`] describes them for one call.
    pub fn definitions(&self) -> &[Definition<'db>] {
        &self.definitions
    }

    /// Whether the name is bound on every path to the call.
    pub fn is_definite(&self) -> bool {
        self.definite
    }
}

#[salsa::tracked]
impl<'db> File {
    /// Keep offsets and the caller's index out of the lazy reader's
    /// dependencies. Neither index construction nor source-site resolution
    /// consults the lookup walk, so this query cannot re-enter itself.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn lazy_source_calls(self, db: &'db dyn Db, child: File) -> LazySourceCalls {
        self.sourcing_edges(db).lazy_calls(child)
    }

    /// Possible writes after a direct call, ordered then deferred. A later
    /// source contributes its exports, not the writes inside that file.
    /// Like `binding_at_source_call`, this only follows definitions through
    /// exports, never through use lookup, so it needs no cycle handler.
    #[salsa::tracked(returns(ref))]
    pub fn writes_after_source_call(
        self,
        db: &'db dyn Db,
        rank: SourceRank,
        name: Name<'db>,
    ) -> Vec<Definition<'db>> {
        let index = self.semantic_index(db);
        self.resolve_call_writes(db, index.writes_after_source(rank, name.text(db)))
    }

    /// Only presence affects coverage. Backdate changes of definition
    /// identity here, as at `source_call_binds`. No use lookup is involved.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn has_writes_after_source(
        self,
        db: &'db dyn Db,
        rank: SourceRank,
        name: Name<'db>,
    ) -> bool {
        !self.writes_after_source_call(db, rank, name).is_empty()
    }

    /// The file-scope bindings of `name` at load-time `source()` call `rank`,
    /// as [`Definition`] entities. Imports resolve through their target's
    /// exports. Returns `None` if no definition reaches the call.
    ///
    /// `rank` is a position among the load-time calls in the current version
    /// of the file, so after an edit that adds or removes a call before it,
    /// the same key names a different call.
    ///
    /// Isolates callers from the sourcing file's `no_eq` semantic index. After
    /// an edit, this query recomputes when next read, but Salsa backdates an
    /// equal result. Callers are invalidated through this query only if the
    /// returned definitions or boundness change.
    ///
    /// No cycle handler is needed here. [`File::resolve_definition()`] follows
    /// imports through target exports, not target use lookup, so it cannot
    /// re-enter this per-call query. Recursive `source()` dependencies are
    /// handled by [`File::semantic_index()`] and [`File::exports()`].
    #[salsa::tracked(returns(ref))]
    pub fn binding_at_source_call(
        self,
        db: &'db dyn Db,
        rank: SourceRank,
        name: Name<'db>,
    ) -> Option<BindingAtSourceCall<'db>> {
        let index = self.semantic_index(db);
        let bindings = index.bindings_at_source(rank, name.text(db))?;
        let definitions = self.resolve_call_writes(db, bindings.definitions().iter().copied());
        Some(BindingAtSourceCall {
            definitions,
            definite: !bindings.may_be_unbound(),
        })
    }

    /// Imports can forward the same site more than once. Keep its first
    /// position in the index's order.
    fn resolve_call_writes(
        self,
        db: &'db dyn Db,
        writes: impl Iterator<Item = DefinitionId>,
    ) -> Vec<Definition<'db>> {
        let mut seen = FxHashSet::default();
        writes
            .flat_map(|id| self.resolve_definition(db, ScopeId::from(0), id))
            .filter(|&definition| seen.insert(definition))
            .collect()
    }

    /// Whether `name` is bound at load-time `source()` call `rank`, as a
    /// lookup walk covers it: `binds` when some definition resolves there,
    /// `bound` when the name is bound on every path to the call. Derived from
    /// [`File::binding_at_source_call()`].
    ///
    /// The walk reads this for a sourcing-call step's coverage instead of the
    /// definitions, so a reader that never asks for a step's candidates, such
    /// as the value reader, doesn't depend on the sourcing file's definition
    /// identities. An edit that changes them but not these two answers, as
    /// `x <- 1` to `if (cond) x <- 1 else x <- 1` in front of the call,
    /// backdates here.
    ///
    /// Not on a cycle path of its own: only the lookup walk reads it, and
    /// neither semantic index construction nor `exports()` runs the walk. Its
    /// one read, `binding_at_source_call()`, needs no cycle handler (see
    /// there).
    #[salsa::tracked(returns(copy))]
    pub(crate) fn source_call_binds(
        self,
        db: &'db dyn Db,
        rank: SourceRank,
        name: Name<'db>,
    ) -> SourceCallBinds {
        match self.binding_at_source_call(db, rank, name) {
            Some(at_call) => SourceCallBinds {
                binds: !at_call.definitions.is_empty(),
                bound: at_call.definite,
            },
            None => SourceCallBinds {
                binds: false,
                bound: false,
            },
        }
    }

    /// The names with definitions at load-time `source()` calls `ranks`, sorted
    /// by name, as described in [`ListedName`]. A name is omitted when its
    /// imports resolve to nothing and its replacement writes modify no
    /// definition in their own files.
    ///
    /// One memo per view keeps retained memory proportional to the view's
    /// names. Assembling the listing from [`File::binding_at_source_call()`]
    /// would retain one memo per name and call. Like that query, this one
    /// isolates tracked callers from the `no_eq` semantic index, and needs no
    /// cycle handler for the same reasons: it reads [`File::resolve_definition()`],
    /// the semantic indexes behind [`trace_replacements_locally()`] and the
    /// [`File::bindings()`] of the files that forwarded definitions come from.
    /// None of these reads a listing or use lookup.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn listing_at_source_calls(
        self,
        db: &'db dyn Db,
        ranks: Vec<SourceRank>,
    ) -> Vec<ListedName<'db>> {
        let index = self.semantic_index(db);
        let root = self.parse(db).syntax();
        let file_scope = ScopeId::from(0);

        let mut names: Vec<&str> = ranks
            .iter()
            .flat_map(|&rank| index.names_at_source(rank))
            .collect();
        names.sort_unstable();
        names.dedup();

        let mut listing = Vec::with_capacity(names.len());
        for text in names {
            let mut traced = LocalReplacementTrace::default();
            for &rank in ranks.iter().rev() {
                let Some(at_call) = index.bindings_at_source(rank, text) else {
                    continue;
                };
                // `resolve_definition()` puts an import's runtime winner last.
                // Each reaching definition is traced on its own, latest
                // first, so a definition that also reaches the call through
                // an earlier import keeps its latest position. Within one
                // trace, a replacement's root can reach an origin through
                // several imports too, so the trace lists each origin at its
                // latest position.
                let reaching: Vec<Definition<'db>> = at_call
                    .definitions()
                    .iter()
                    .flat_map(|&def_id| self.resolve_definition(db, file_scope, def_id))
                    .collect();
                for definition in reaching.into_iter().rev() {
                    let at_definition =
                        trace_replacements_locally(db, [definition], OriginOrder::LatestFirst);
                    traced.leaves_file |= at_definition.leaves_file;
                    for origin in at_definition.origins {
                        if !traced.origins.contains(&origin) {
                            traced.origins.push(origin);
                        }
                    }
                }
            }
            if traced.origins.is_empty() {
                continue;
            }

            let own_kind = merged_kind(db, self, &root, &traced);
            let definitions = traced.origins;
            let bindings = definitions
                .into_iter()
                .map(|definition| {
                    let home = definition.file(db);
                    let kind = if home == self {
                        own_kind
                    } else {
                        home.bindings(db)
                            .get(definition.name(db).text(db))
                            .unwrap_or(BindingKind::Unknown)
                    };
                    (definition, kind)
                })
                .collect();
            listing.push(ListedName {
                name: Name::new(db, text),
                bindings,
            });
        }
        listing
    }
}
