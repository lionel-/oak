use std::cell::OnceCell;
use std::iter;

use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::use_def_map::Bindings;
use oak_semantic::ScopeId;
use oak_semantic::UseId;

use crate::file_imports::CollationView;
use crate::file_imports::LookupLayer;
use crate::Db;
use crate::File;
use crate::Name;

/// The sources that can supply the name at one use, in lookup order, for
/// [`LookupWalk`](crate::lookup_walk::LookupWalk), which evaluates them and
/// decides where each path stops.
///
/// Lookup runs through three stages, each built only when the walk asks for
/// it.
///
/// 1. [`UseLookup::lexical()`] covers non-file scopes, innermost first,
///    and reads the semantic index only.
/// 2. [`UseLookup::environment()`] places this file's top-level bindings at
///    its load position among the loader's other files.
/// 3. [`UseLookup::alternatives()`] supplies one chain of [`LookupLayer`]s
///    per context the walk asks for: the file's own fallback, and each
///    sourcing context when this file's own top level may leave the name
///    unbound. Readers union results across the walk's paths.
///
/// Each path stops at the first definite binding certainly in front of
/// the use. Given the same evidence and kind of use, all readers stop at
/// the same step. A projection selects definitions, not coverage. At a missing
/// base position ([`LookupLayer::MissingBase`]), a stub declaration binds
/// the name for every reader but gives goto no target.
///
/// A conditional write under a pattern or unrestricted export leaves later
/// layers reachable. Explicit and listed exports and matching `importFrom()`
/// entries bind the name even when its value is unknown.
///
/// At a value use a dataset masks an attached export. The index does not
/// distinguish use kinds, so goto and the supplier report resolve exports
/// first for every use. A dataset alone does not stop either reader. A
/// definite export stops both even if a dataset of the same name would mask
/// that export in R and a call would look for a function in a later layer.
pub struct UseLookup<'db> {
    db: &'db dyn Db,
    file: File,
    index: &'db SemanticIndex,
    scope: ScopeId,
    use_id: UseId,
    name: Name<'db>,
    top_level: OnceCell<Option<&'db Bindings>>,
}

/// A lexical environment can supply a name even without a snapshot of a
/// write, when Oak cannot identify the environment.
pub(crate) struct LexicalScope<'db> {
    pub(crate) scope: ScopeId,
    pub(crate) bindings: Option<&'db Bindings>,
    pub(crate) unidentified: bool,
}

/// A source of the [`UseLookup::environment()`] chain.
pub(crate) enum EnvironmentSource<'db> {
    /// This file's top-level bindings that reach the use.
    OwnTopLevel(&'db Bindings),
    /// Another file in the loader environment chain, such as a collation
    /// sibling, a Shiny `R/` file, a testthat helper or a notebook cell. It is
    /// read through its end-of-file exports.
    Sibling(File),
}

impl File {
    /// Prepare name lookup at the use `use_id` of `scope`. Preparing reads
    /// only this file's semantic index, and a lookup that a non-file scope
    /// binds on every path reads no other file.
    pub fn use_lookup<'db>(self, db: &'db dyn Db, scope: ScopeId, use_id: UseId) -> UseLookup<'db> {
        let index = self.semantic_index(db);
        let symbol = index.uses(scope)[use_id].symbol();
        let name = Name::new(db, index.symbols(scope).symbol(symbol).name());
        UseLookup {
            db,
            file: self,
            index,
            scope,
            use_id,
            name,
            top_level: OnceCell::new(),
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

    pub fn name(&self) -> Name<'db> {
        self.name
    }

    /// Non-file scopes, innermost first. The snapshot chain skips ancestors
    /// without writes, so match it to the scope chain to retain unidentified
    /// environments even when they have no writes. Stop after the first
    /// definite binding, just as the snapshot chain does.
    pub(crate) fn lexical(&self) -> impl Iterator<Item = LexicalScope<'db>> + 'db {
        let index = self.index;
        let mut snapshots = index.reaching_bindings(self.scope, self.use_id).peekable();
        let mut ancestors = index.ancestor_scope_ids(self.scope);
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
                    bound = bindings.is_some_and(|bindings| !bindings.may_be_unbound());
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

    /// The file-scope bindings that reach the use, or `None` when a non-file
    /// scope definitely binds the name or no file-scope snapshot exists.
    /// The bindings can be empty or may be unbound on some paths.
    ///
    /// A definite binding here ends every sourcing path at this file's own
    /// top level at the latest, even if a later sibling stops
    /// [`Self::environment()`] before this file is reached. A lazy use's path
    /// from a top-level caller can end earlier, at the caller's end-of-file
    /// binding.
    pub(crate) fn top_level(&self) -> Option<&'db Bindings> {
        *self.top_level.get_or_init(|| {
            self.index
                .reaching_bindings(self.scope, self.use_id)
                .find(|(scope, _)| is_file_scope(*scope))
                .map(|(_, bindings)| bindings)
        })
    }

    /// Loader environments in child-to-parent lookup order, with files in
    /// reverse load order within each environment. This file contributes its
    /// [`Self::top_level()`] bindings at its load position. A file no loader
    /// runs contributes only its own bindings.
    ///
    /// An eager use excludes later files in its own loader environment.
    /// Parent environments remain visible because they have already loaded.
    pub(crate) fn environment(&self) -> impl Iterator<Item = EnvironmentSource<'db>> + 'db {
        let file = self.file;
        let top_level = self.top_level();
        let layers = file.cross_file_layers(self.db, self.collation_view());
        layers
            .environments
            .lookup_files()
            .filter_map(move |member| {
                if member == file {
                    top_level.map(EnvironmentSource::OwnTopLevel)
                } else {
                    Some(EnvironmentSource::Sibling(member))
                }
            })
    }

    /// One chain of [`LookupLayer`]s per context, each paired with the
    /// sourcing file that gives it (`None` for the file's own context).
    /// A sourcing file can supply multiple chains for distinct calls and
    /// search-path tails. `own_fallback` includes the file's own fallback
    /// context, and `sourcing` includes the sourcing contexts.
    pub(crate) fn alternatives(
        &self,
        own_fallback: bool,
        sourcing: bool,
    ) -> Vec<(Option<File>, Vec<LookupLayer>)> {
        let offset = self.index.uses(self.scope)[self.use_id].range().start();
        self.file
            .lookup_alternatives_in_scope(self.db, self.scope, offset, own_fallback, sourcing)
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

fn is_file_scope(scope: ScopeId) -> bool {
    scope == ScopeId::from(0)
}
