use std::cell::OnceCell;
use std::iter;

use oak_index::semantic_index::SemanticIndex;
use oak_index::semantic_index::UseKind;
use oak_index::use_def_map::Bindings;
use oak_index::ScopeId;
use oak_index::ScopedUseId;
use oak_index::UseId;

use crate::file_imports::same_attach_view;
use crate::file_imports::CollationView;
use crate::file_imports::LookupLayer;
use crate::file_imports::ReplayContext;
use crate::file_imports::SourcingPath;
use crate::lookup_counts::count_work;
use crate::Db;
use crate::File;
use crate::Name;
use crate::Scope;

/// The sources that can supply the name at one use, in lookup order, for
/// [`LookupWalk`](crate::lookup_walk::LookupWalk), which evaluates them and
/// decides where each path stops.
///
/// Lookup runs through three stages, each built only when the walk asks for
/// it.
///
/// 1. [`UseLookup::lexical()`] covers non-file scopes, innermost first,
///    and reads the semantic index only.
/// 2. [`UseLookup::environments()`] places this file's top-level bindings at
///    their load position among the loader's other files, grouped by frame.
/// 3. [`UseLookup::alternatives()`] supplies one chain of [`LookupLayer`]s
///    per context the walk asks for: the file's own fallback and the sourcing
///    contexts. Readers union results across the walk's paths.
///
/// A definite binding stops lookup within its frame. At a callee use, a
/// non-function member can take lookup to the next frame. Typed readers classify
/// the members. Untyped readers normally stop at a definite binding. Both
/// continue past the outermost scope the scan skipped at this call head
/// and all intervening scopes (see [`SemanticIndex::observed_skip()`]).
/// An attached dataset replaces any same-named export and binds a value
/// use but not a callee.
///
/// Package coverage is independent of the reader. A declaration binds
/// its name at a missing base position ([`LookupLayer::MissingBase`]) or
/// in installed base without export names, but gives goto no target of
/// its own. Otherwise a conditional write under a pattern
/// or unrestricted export leaves later layers reachable. Explicit and listed
/// exports and matching `importFrom()` entries bind the name even when its
/// value is unknown.
pub struct UseLookup<'db> {
    db: &'db dyn Db,
    file: File,
    index: &'db SemanticIndex,
    scope: ScopeId,
    use_id: UseId,
    kind: UseKind,
    name: Name<'db>,
    observed_skip: Option<ScopeId>,
    #[cfg(feature = "testing")]
    pub(crate) trace: crate::lookup_walk::WalkTrace,
    top_level: OnceCell<Option<&'db Bindings>>,
}

/// A lexical environment can supply a name even without a snapshot of a
/// write, when Oak cannot identify the environment.
pub(crate) struct LexicalScope<'db> {
    pub(crate) scope: ScopeId,
    pub(crate) bindings: Option<&'db Bindings>,
    pub(crate) unidentified: bool,
}

/// A source of the [`UseLookup::environments()`] chain.
pub(crate) enum EnvironmentSource<'db> {
    /// This file's top-level bindings that reach the use.
    OwnTopLevel(&'db Bindings),
    /// Another file in the loader environment chain, such as a collation
    /// sibling, a Shiny `R/` file, a testthat helper or a notebook cell. It is
    /// read through its end-of-file exports.
    Sibling(File),
}

impl Scope<'_> {
    /// Whether a walk at either use would read the same name, reaching
    /// writes and search path. Even a lazy body can rebind a local or
    /// attach a package between calls. Eager enclosing snapshots can
    /// differ as well, including behind a definite non-function.
    ///
    /// Even identical snapshots don't imply identical skips. In
    /// `h <- function(p) { p(); return(0); p() }; h(1)`, only the first
    /// `p()` runs and skips the parameter.
    pub fn same_lookup(self, db: &dyn Db, left: UseId, right: UseId) -> bool {
        count_work!(SnapshotComparison);
        let index = self.file(db).semantic_index(db);
        let scope = self.scope_id(db);
        let first = &index.uses(scope)[left];
        let second = &index.uses(scope)[right];
        first.symbol() == second.symbol() &&
            first.kind() == second.kind() &&
            index.observed_skip(scope, left) == index.observed_skip(scope, right) &&
            index
                .binding_snapshots(scope, left)
                .eq(index.binding_snapshots(scope, right)) &&
            same_attach_view(index, scope, first, second)
    }
}

impl File {
    /// Prepare name lookup at the use `use_id` of `scope`. Preparing reads
    /// only this file's semantic index.
    pub fn use_lookup<'db>(self, db: &'db dyn Db, scope: ScopeId, use_id: UseId) -> UseLookup<'db> {
        let index = self.semantic_index(db);
        let site = &index.uses(scope)[use_id];
        let name = Name::new(db, index.symbols(scope).symbol(site.symbol()).name());
        UseLookup {
            db,
            file: self,
            index,
            scope,
            use_id,
            kind: site.kind(),
            name,
            observed_skip: index.observed_skip(scope, use_id),
            top_level: OnceCell::new(),
            #[cfg(feature = "testing")]
            trace: Default::default(),
        }
    }
}

impl<'db> UseLookup<'db> {
    pub(crate) fn db(&self) -> &'db dyn Db {
        self.db
    }

    pub(crate) fn file(&self) -> File {
        self.file
    }

    pub fn id(&self) -> ScopedUseId {
        ScopedUseId {
            scope: self.scope,
            use_id: self.use_id,
        }
    }

    pub fn name(&self) -> Name<'db> {
        self.name
    }

    pub(crate) fn kind(&self) -> UseKind {
        self.kind
    }

    /// Only [`LookupWalk`](crate::lookup_walk::LookupWalk) applies the
    /// skip from [`SemanticIndex::observed_skip()`].
    pub(crate) fn observed_skip(&self) -> Option<ScopeId> {
        self.observed_skip
    }

    /// For a bare call, the lookup walk decides whether to skip a definite
    /// binding that isn't a function. See [`lexical_scopes()`].
    pub(crate) fn lexical(&self) -> impl Iterator<Item = LexicalScope<'db>> + 'db {
        lexical_scopes(self.index, self.id(), self.kind())
    }

    /// The file-scope snapshot, if any. Callee lookup can reach it past a
    /// definite binding in a nested scope.
    pub(crate) fn top_level(&self) -> Option<&'db Bindings> {
        *self
            .top_level
            .get_or_init(|| top_level_bindings(self.index, self.id()))
    }

    /// Loader environments in child-to-parent lookup order, with files in
    /// reverse load order within each environment. This file contributes its
    /// [`Self::top_level()`] bindings at its load position. A file no loader
    /// runs contributes only its own bindings.
    ///
    /// An eager use excludes later files in its own loader environment.
    /// Parent environments remain visible because they have already loaded.
    pub(crate) fn environments(
        &self,
    ) -> impl Iterator<Item = impl Iterator<Item = EnvironmentSource<'db>> + 'db> + 'db {
        let file = self.file;
        let top_level = self.top_level();
        let layers = file.cross_file_layers(self.db, self.collation_view());
        layers.environments.lookup_frames().map(move |frame| {
            frame.filter_map(move |member| {
                if member == file {
                    top_level.map(EnvironmentSource::OwnTopLevel)
                } else {
                    Some(EnvironmentSource::Sibling(member))
                }
            })
        })
    }

    /// The positions for this name, once the walk reaches the attach band.
    pub(crate) fn attach_layers(&self, context: ReplayContext) -> &'db [LookupLayer<'db>] {
        self.file
            .attach_layers(self.db, self.scope, self.use_id, context)
    }

    /// One chain of [`LookupLayer`]s per context, each paired with the
    /// sourcing path that gives it (`None` for the file's own context).
    /// A sourcing file can supply multiple chains for distinct calls and
    /// search-path tails. `own_fallback` includes the file's own fallback
    /// context, and `sourcing` includes the sourcing contexts.
    pub(crate) fn alternatives(
        &self,
        own_fallback: bool,
        sourcing: bool,
    ) -> Vec<(Option<SourcingPath>, Vec<LookupLayer<'db>>)> {
        self.file.lookup_alternatives_in_scope(
            self.db,
            self.scope,
            self.use_id,
            own_fallback,
            sourcing,
        )
    }

    /// The files that give the use a sourcing context, without building any
    /// context's calls, views or tails.
    pub(crate) fn sourcing_context_files(&self) -> &'db [File] {
        self.file.sourcing_context_files(self.db)
    }

    /// Whether the use runs as its file's top level runs, rather than when a
    /// function or other lazy scope is called later.
    pub(crate) fn is_eager(&self) -> bool {
        self.index.scope_is_eager(self.scope)
    }

    fn collation_view(&self) -> CollationView {
        if self.is_eager() {
            CollationView::Eager
        } else {
            CollationView::Deferred
        }
    }
}

/// Non-file scopes that can supply the name at `site`, innermost first.
/// A value read stops at the first definite binding.
///
/// The snapshots omit ancestors without writes. The scope chain also
/// includes environments that can supply a name without a recorded write,
/// as in `with(data, x)`.
///
/// Reads only `index`, which need not be the one stored in the database.
pub(crate) fn lexical_scopes(
    index: &SemanticIndex,
    site: ScopedUseId,
    kind: UseKind,
) -> impl Iterator<Item = LexicalScope<'_>> + '_ {
    let value = kind == UseKind::Value;
    let mut snapshots = index.binding_snapshots(site.scope, site.use_id).peekable();
    let mut ancestors = index.ancestor_scope_ids(site.scope);
    let mut bound = false;
    iter::from_fn(move || {
        while !bound {
            let scope = ancestors.next()?;
            if is_file_scope(scope) {
                return None;
            }
            let bindings = snapshots
                .next_if(|(owner, _)| *owner == scope)
                .map(|(_, bindings)| bindings);
            let unidentified = index.scope(scope).kind().unidentified_environment();
            if bindings.is_some() || unidentified {
                bound = value && bindings.is_some_and(|bindings| !bindings.may_be_unbound());
                return Some(LexicalScope {
                    scope,
                    bindings,
                    unidentified,
                });
            }
        }
        None
    })
}

/// The file-scope bindings that reach the use at `site`, if any.
pub(crate) fn top_level_bindings(index: &SemanticIndex, site: ScopedUseId) -> Option<&Bindings> {
    index
        .binding_snapshots(site.scope, site.use_id)
        .find(|(scope, _)| is_file_scope(*scope))
        .map(|(_, bindings)| bindings)
}

fn is_file_scope(scope: ScopeId) -> bool {
    scope == ScopeId::from(0)
}
