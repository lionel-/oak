//! A sourcing file seen from the file it sources, as of its `source()` calls.

use biome_rowan::TextSize;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SourceRank;

use crate::file_bindings::merged_kind;
use crate::BindingKind;
use crate::Db;
use crate::Definition;
use crate::File;
use crate::Name;

/// A sourcing file's bindings at one or more load-time `source()` calls of the
/// same target. Lookup in the target uses definitions that reach these calls,
/// not the sourcing file's end-of-file definitions, because later assignments
/// have not run yet.
///
/// Stores call ranks rather than names, definitions or offsets. Edits that
/// preserve these ranks leave the view equal, even if bindings or offsets
/// change. Name lookup reads [`File::binding_at_source_call()`], tracked
/// separately for each name at each call. Completions read
/// [`File::listing_at_source_calls()`], tracked once for the whole view.
///
/// Built only by [`build_inherited_layers()`](super::build_inherited_layers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCallView {
    file: File,
    // Sorted, deduplicated and non-empty.
    ranks: Vec<SourceRank>,
}

impl SourceCallView {
    /// Returns `None` if `offsets` is empty or any offset is not a load-time
    /// `source()` call in `file`.
    pub(super) fn at_calls(db: &dyn Db, file: File, offsets: &[TextSize]) -> Option<Self> {
        let index = file.semantic_index(db);
        let mut ranks = offsets
            .iter()
            .map(|&offset| index.source_rank(offset))
            .collect::<Option<Vec<_>>>()?;
        if ranks.is_empty() {
            return None;
        }
        ranks.sort_unstable();
        ranks.dedup();
        Some(Self { file, ranks })
    }

    /// The file holding the `source()` calls.
    pub fn file(&self) -> File {
        self.file
    }

    /// Joins `name`'s definitions and boundness across the view's calls in
    /// rank order.
    pub(crate) fn binding<'db>(&self, db: &'db dyn Db, name: Name<'db>) -> SourceCallBinding<'db> {
        let mut definitions: Vec<Definition<'db>> = Vec::new();
        let mut bound_somewhere = false;
        let mut bound_everywhere = true;
        for &rank in &self.ranks {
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
        self.file.listing_at_source_calls(db, self.ranks.clone())
    }
}

/// A name in [`SourceCallView::listing()`].
#[derive(Debug, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct ListedName<'db> {
    pub(crate) name: Name<'db>,
    /// Definitions at the latest call first, and within one call the latest
    /// definition first, without duplicates. Each comes with its kind: for a
    /// definition in the sourcing file, the kind merged across every
    /// definition of the name at the view's calls (unknown when an earlier
    /// `source()` import reaches a call). A definition forwarded from another
    /// file takes that file's [`File::bindings()`] kind.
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

    /// Whether the name is bound on every path to every call. The layer's
    /// certainty separately describes whether the calls themselves run.
    pub(crate) fn is_definite(&self) -> bool {
        self.boundness == Boundness::Definite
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

/// The bindings of a name at one `source()` call, from
/// [`File::binding_at_source_call()`].
#[derive(Debug, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct BindingAtSourceCall<'db> {
    /// See [`SourceCallBinding::definitions`].
    definitions: Vec<Definition<'db>>,
    /// The name is bound on every path to the call.
    definite: bool,
}

#[salsa::tracked]
impl<'db> File {
    /// The file-scope bindings of `name` at load-time `source()` call `rank`,
    /// as [`Definition`] entities. Imports resolve through their target's
    /// exports. Returns `None` if no definition reaches the call.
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
    pub(crate) fn binding_at_source_call(
        self,
        db: &'db dyn Db,
        rank: SourceRank,
        name: Name<'db>,
    ) -> Option<BindingAtSourceCall<'db>> {
        let index = self.semantic_index(db);
        let bindings = index.bindings_at_source(rank, name.text(db))?;
        let mut definitions: Vec<Definition<'db>> = Vec::new();
        for &def_id in bindings.definitions() {
            for definition in self.resolve_definition(db, ScopeId::from(0), def_id) {
                if !definitions.contains(&definition) {
                    definitions.push(definition);
                }
            }
        }
        Some(BindingAtSourceCall {
            definitions,
            definite: !bindings.may_be_unbound(),
        })
    }

    /// The names with definitions at load-time `source()` calls `ranks`, sorted
    /// by name, as described in [`ListedName`]. A name bound only to an import
    /// that resolves to nothing is omitted.
    ///
    /// One memo per view keeps retained memory proportional to the view's
    /// names. Assembling the listing from [`File::binding_at_source_call()`]
    /// would retain one memo per name and call. Like that query, this one
    /// isolates tracked callers from the `no_eq` semantic index, and needs no
    /// cycle handler for the same reasons: it reads [`File::resolve_definition()`]
    /// and the [`File::bindings()`] of the files that forwarded definitions
    /// come from, neither of which builds import layers.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn listing_at_source_calls(
        self,
        db: &'db dyn Db,
        ranks: Vec<SourceRank>,
    ) -> Vec<ListedName<'db>> {
        let index = self.semantic_index(db);
        let root = self.parse(db).syntax();
        let file_scope = ScopeId::from(0);
        let defs = index.definitions(file_scope);

        let mut names: Vec<&str> = ranks
            .iter()
            .flat_map(|&rank| index.names_at_source(rank))
            .collect();
        names.sort_unstable();
        names.dedup();

        let mut listing = Vec::with_capacity(names.len());
        for text in names {
            let mut definitions: Vec<Definition<'db>> = Vec::new();
            let mut kinds: Vec<&DefinitionKind> = Vec::new();
            for &rank in ranks.iter().rev() {
                let Some(at_call) = index.bindings_at_source(rank, text) else {
                    continue;
                };
                kinds.extend(
                    at_call
                        .definitions()
                        .iter()
                        .map(|&def_id| defs[def_id].kind()),
                );
                // `resolve_definition()` puts an import's runtime winner last.
                for &def_id in at_call.definitions().iter().rev() {
                    for definition in self
                        .resolve_definition(db, file_scope, def_id)
                        .into_iter()
                        .rev()
                    {
                        if !definitions.contains(&definition) {
                            definitions.push(definition);
                        }
                    }
                }
            }
            if definitions.is_empty() {
                continue;
            }

            let own_kind = merged_kind(kinds.into_iter(), &root);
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
