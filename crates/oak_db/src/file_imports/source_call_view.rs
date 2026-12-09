//! A sourcing file seen from the file it sources, as of its `source()` calls.

use biome_rowan::TextSize;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::SourceRank;

use crate::Db;
use crate::Definition;
use crate::File;
use crate::Name;

/// A sourcing file as of one or more of its load-time `source()` calls of the
/// same target. Lookup in the sourced file reads the definitions that reach
/// these calls, not the sourcing file's end-of-file definitions, since the
/// rest of the file hadn't run when the sourced file's top level did.
///
/// Holds the calls' ranks rather than names or definitions, so an import layer
/// holding the view stays equal across edits that keep the number and order of
/// the sourcing file's calls. Each lookup goes through the tracked
/// [`File::binding_at_source_call()`], which depends on one name at one call.
///
/// Built only by [`build_inherited_layers()`](super::build_inherited_layers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCallView {
    file: File,
    // Sorted, deduplicated and non-empty.
    ranks: Vec<SourceRank>,
}

impl SourceCallView {
    /// The view of `file` at its calls starting at `offsets`. `None` when
    /// `offsets` is empty or one of them is not a load-time call in `index`,
    /// `file`'s semantic index.
    pub(super) fn at_calls(
        index: &SemanticIndex,
        file: File,
        offsets: &[TextSize],
    ) -> Option<Self> {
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

    /// What `name` is bound to at the view's calls, joined over the calls in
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

    /// The names some definition reaches at one of the view's calls, sorted
    /// and deduplicated. Includes names bound only on some paths.
    pub(crate) fn names<'db>(&self, db: &'db dyn Db) -> Vec<&'db str> {
        let index = self.file.semantic_index(db);
        let mut names: Vec<&str> = self
            .ranks
            .iter()
            .flat_map(|&rank| index.names_at_source(rank))
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }
}

/// What a [`SourceCallView`] binds a name to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceCallBinding<'db> {
    /// The definitions that reach the calls, in rank order and then in the
    /// sourcing file's definition order, deduplicated. A definition made by
    /// an earlier `source()` call is replaced by the definitions it forwards
    /// to in that call's target, through the target's exports.
    ///
    /// Can be empty while the name is bound: an earlier `source()` call's
    /// forward that reaches no definition in its target still binds the name.
    pub(crate) definitions: Vec<Definition<'db>>,
    pub(crate) boundness: Boundness,
}

impl SourceCallBinding<'_> {
    /// Some definition of the name reaches one of the view's calls, even if
    /// none of [`Self::definitions`] resolved.
    pub(crate) fn is_bound(&self) -> bool {
        self.boundness != Boundness::Unbound
    }

    /// Bound on every path at every call of the view. Says nothing about
    /// whether the calls themselves run, which the layer's certainty decides.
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
    /// The file-scope bindings of `name` at this file's load-time `source()`
    /// call `rank`, with each definition minted as a [`Definition`] entity and
    /// each `source()` forward resolved into its target's exports. `None` when
    /// no definition of `name` reaches the call.
    ///
    /// Tracked as a firewall over the `no_eq` semantic index. It runs again
    /// after any edit to this file, but its value changes only when the
    /// definition entities or the boundness of `name` at that call change, so
    /// lookups in the sourced file stay cached across other edits.
    ///
    /// No cycle handler. Nothing this query reads builds import layers, so it
    /// cannot be reached again from inside itself. A `source()` cycle is
    /// broken inside its body by the handlers of `semantic_index()` and
    /// `exports()`, and forwards are resolved into exports only, never through
    /// the target's own use lookup.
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
}
