use std::borrow::Cow;

use aether_path::FilePath;
use aether_syntax::RSyntaxNode;
#[cfg(feature = "testing")]
use biome_rowan::TextRange;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use oak_index::semantic_index::SemanticDiagnostic;
use oak_index::semantic_index::SemanticIndex;
#[cfg(feature = "testing")]
use oak_index::value::Value;

use crate::db::notebook_by_cell;
use crate::db::root_by_file;
use crate::diagnostic::AnalysisLimitFinding;
use crate::diagnostic::DiagnosticFinding;
use crate::environment::file_environment;
use crate::environment::workspace_anchor;
use crate::file_diagnostics::inherited_shadow_diagnostics;
use crate::file_imports::CollationView;
use crate::file_revision::report_untracked_if_zero;
use crate::imports::SalsaImportsResolver;
use crate::load_context::loader;
use crate::parse::parse_text;
use crate::parse::OakParse;
use crate::recovery::record;
use crate::recovery::Recovery;
use crate::stub_declaration_table;
use crate::AnalysisLimitReason;
use crate::Db;
use crate::Environment;
use crate::FileRevision;
use crate::Name;
use crate::Package;
use crate::Root;
use crate::SourceDb;

/// A source file tracked by Salsa.
///
/// The file's content is not stored directly. Instead, `source_text()` is a
/// lazy tracked query that returns either the editor's in-memory buffer
/// (`source_text_override`) or reads the file from disk. The `revision` input
/// drives cache invalidation for the disk-read path: bumping it forces
/// `source_text()` to re-read the file without storing the bytes as a salsa
/// input.
///
/// The `path` field is a [`FilePath`], so the type system enforces "everything
/// inside Salsa is a canonical path".
///
/// `package` is a back-pointer to the [`Package`] this file belongs to, or
/// `None` for standalone scripts. Inverse of `Package.files`, so queries
/// answering "what package owns this file?" don't walk the forward edge.
/// Files with `package == None` are either standalone scripts under a
/// workspace root or orphan files not registered anywhere.
///
/// # Placement invariant
///
/// `File.package` and the file's physical location in a `Vec<File>` are
/// expected to agree. A file with `package == Some(pkg)` should live in
/// `pkg.files`. A file with `package == None` should live in either some
/// `root.scripts` or `orphan_root().files`. The salsa setters (`set_path`,
/// `set_revision`, `set_source_text_override`, `set_package`) are `pub` because
/// field visibility couples to setter visibility in salsa but calling
/// `set_package` directly leaves the file in its old bucket and silently breaks
/// this invariant.
///
/// The scanner crate (`oak_scan`) wraps these setters in helpers that
/// maintain placement (move the file between `pkg.files`,
/// `root.scripts`, and `orphan_root().files` as `package` changes).
/// Callers that go around the helpers and use the salsa setters
/// directly must maintain placement themselves.
#[salsa::input(debug)]
pub struct File {
    #[returns(ref)]
    pub path: FilePath,
    #[returns(copy)]
    pub revision: FileRevision,
    #[returns(ref)]
    pub source_text_override: Option<String>,
    /// **Placement invariant.** Call this setter only through
    /// `oak_scan`'s helpers; see the type-level doc above.
    #[returns(copy)]
    pub package: Option<Package>,
}

#[salsa::tracked]
impl File {
    /// The file's source text. Returns the editor's in-memory buffer if one is
    /// set (`source_text_override`), otherwise reads from disk.
    ///
    /// Tracked and LRU-bounded so the string isn't pinned forever the way an
    /// input field would be. The body reads `revision` and
    /// `source_text_override` through `db`, so salsa invalidates this memo when
    /// the watcher bumps the revision or the editor sets/clears the override,
    /// and a re-read picks up the new bytes.
    ///
    /// A virtual path or an unreadable file yields empty text (matches ty).
    #[salsa::tracked(returns(ref), lru = 128)]
    pub fn source_text(self, db: &dyn SourceDb) -> String {
        if let Some(text) = self.source_text_override(db) {
            return text.clone();
        }

        // Depend on `revision()` so a bump forces a re-read
        report_untracked_if_zero(db, self.revision(db));

        let FilePath::File(path) = self.path(db) else {
            // Our virtual documents (e.g. untitled://) are push-based, the
            // editor writes them to the source override field via
            // `upsert_editor`. If we ever do lazy virtual documents, that is
            // where we'd hook them up. Until then it would be unexpected to
            // reach here.
            log::warn!("Can't read virtual document `{}`", self.path(db));
            return String::new();
        };

        match db.read_to_string(path.as_path()) {
            Ok(text) => text,
            Err(err) => {
                // A file we were asked to analyze but can't read (permissions,
                // transient I/O) becomes empty source. Log so the failure isn't
                // wholly silent, otherwise downstream diagnostics and symbols
                // would just come back empty with no explanation.
                log::error!("Failed to read `{path}`: {err:?}");
                String::new()
            },
        }
    }

    /// Parse this file's contents into an R syntax tree.
    ///
    /// `OakParse` and this query are crate-internal. Downstream crates use
    /// [`Self::syntax_tree()`], whose callers are inventoried by
    /// `oak_tidy::accessor_callers()`.
    ///
    /// `lru = 128` caps the number of live parse trees to 128. Matches
    /// rust-analyzer's default for its analogous `parse(file_id)` query.
    /// Rowan's green tree shares structure across edits, so eviction frees
    /// memory cleanly. Derived queries (e.g. `semantic_index`) store
    /// `AstPtr`s rather than tree nodes, so they don't pin an evicted tree.
    #[salsa::tracked(returns(ref), lru = 128)]
    pub(crate) fn parse(self, db: &dyn SourceDb) -> OakParse {
        OakParse::new(parse_text(self.source_text(db)))
    }

    /// Root node of this file's syntax tree, from the LRU-cached `parse()`.
    ///
    /// Nodes are request-local. A result that outlives the request holds
    /// text, ranges or `AstPtr`s, never nodes: a retained node keeps its
    /// whole tree alive after `parse()`'s LRU evicts it, and a tracked query
    /// returning nodes would pin a tree for as long as its memo lives.
    ///
    /// Prefer a narrow query such as `Identifier::classify()` or
    /// [`Self::definition_at()`] when it answers the question. Its unchanged
    /// result can stop invalidation from propagating to callers. Non-test
    /// callers outside `oak_db` are listed in an
    /// `oak_tidy::accessor_callers()` snapshot.
    pub fn syntax_tree(self, db: &dyn SourceDb) -> RSyntaxNode {
        self.parse(db).syntax()
    }

    /// Line index for this file, mapping byte offsets to `(line, column)`.
    ///
    /// Computed straight from `source_text()`, so it doesn't depend on a syntax
    /// tree. The LSP needs it for every offset <-> position translation. No
    /// `lru`: it's small and almost every request needs it, so it stays
    /// resident for the file's lifetime. Follows ty and rust-analyzer, which
    /// both compute the line index as a query off the source text rather than
    /// storing it on the file input.
    #[salsa::tracked(returns(ref))]
    pub fn line_index(self, db: &dyn Db) -> biome_line_index::LineIndex {
        biome_line_index::LineIndex::new(self.source_text(db).as_str())
    }

    /// Build this file's `SemanticIndex` from the parse tree.
    ///
    /// This is a coarse query that invalidates downstream on every edit
    /// (`AstPtr` ranges inside `Definition`s shift). External consumers should
    /// go through the narrow queries: `exports()`, `imports()`,
    /// `resolve_export()`, `attached_packages()` to shield themselves from
    /// edit changes.
    ///
    /// Cross-file symbol resolution (`source()` injection, NSE resolution)
    /// is driven by [`SalsaImportsResolver`].
    ///
    /// `cycle_result` is required because `source()` cycles produce a
    /// dependency graph through both `semantic_index` and `exports`:
    /// `semantic_index(A) -> SalsaImportsResolver -> exports(B) ->
    /// semantic_index(B) -> SalsaImportsResolver -> exports(A) ->
    /// semantic_index(A)`.
    ///
    /// The two handlers behave differently:
    ///
    /// - `semantic_index` (this query, custom rebuild): rebuilds the file with
    ///   `NoopImportsResolver`. Scopes, use-def maps, and function bodies remain
    ///   available. Resolver-dependent data, including `library()` attachments
    ///   and `source()` sites, is omitted. The rebuild reports unknown writes
    ///   and no constants to sourcing files (see
    ///   [`SemanticIndex::recovered_from_source_cycle()`]), whichever query
    ///   was Salsa's repeated key.
    ///
    /// - `exports` (FallbackImmediate, empty): the file contributes no names
    ///   for the revision.
    ///
    /// `FallbackImmediate` causes *every* participant in the cycle to fall
    /// back, not just the one salsa re-entered. This means both ends of a
    /// mutual `source()` pair rebuild under Noop and none of the source effects
    /// resolve. A [`SemanticDiagnostic::SourceCycle`] is raised to document
    /// this state.
    ///
    /// `no_eq` skips salsa's `values_equal` check after recomputation.
    /// Backdating at this level never triggered in practice anyway: `AstPtr`
    /// ranges inside `Definition`s typically shift on edits.
    #[salsa::tracked(returns(ref), no_eq, cycle_result = semantic_index_cycle_result)]
    pub(crate) fn semantic_index(self, db: &dyn Db) -> SemanticIndex {
        build_semantic_index(self, db)
    }

    /// Package names from unconditional `library()` / `require()` attaches in
    /// eager scopes, including those propagated through `source()` chains (see
    /// [`SemanticIndex::attached_packages()`]). Results follow the order in
    /// which the walk records the attaches, not lookup order. A newly
    /// attached package shadows earlier packages that export the same name.
    ///
    /// Collation successors, `source()` callers, and later notebook cells use
    /// this query, so guarded attaches such as `if (flag) library(p)` and
    /// attaches in lazy scopes do not contribute to their search paths.
    /// For dependency discovery regardless of context, use
    /// [`Self::attached_packages_anywhere()`].
    ///
    /// In `R/` collation, `cross_file_layers()` queries each predecessor's
    /// `attached_packages()`. Resolving a predecessor's `source()` can re-enter
    /// this query through `cross_file_layers()`, so recovery belongs here.
    #[salsa::tracked(returns(ref), cycle_result = attached_packages_cycle_result)]
    pub fn attached_packages(self, db: &dyn Db) -> Vec<Name<'_>> {
        self.semantic_index(db)
            .attached_packages()
            .into_iter()
            .map(|s| Name::new(db, s))
            .collect()
    }

    /// Package names from every recorded `library()` / `require()` attach,
    /// including guarded attaches and those in lazy scopes (see
    /// [`SemanticIndex::attached_packages_anywhere()`]).
    ///
    /// Includes calls that may not run. Used for workspace
    /// dependency discovery, where a package attached only inside a function
    /// or an `if` arm still counts as a dependency. For unconditional attaches
    /// in eager scopes, use [`Self::attached_packages()`].
    ///
    /// Defensive fallback. No query that can be part of a cycle reads this one:
    /// [`Self::semantic_index`] and [`Self::cross_file_layers`] don't, and its
    /// own readers, `used_packages()` and `all_workspace_file_dependencies()`,
    /// only feed workspace dependency discovery outside anything
    /// `semantic_index()` reaches. The fuzz campaign's cycle handler floor lists
    /// this handler as unreachable and fails if it fires
    /// (`fuzz::oracle::handlers`). If a dependency re-enters it,
    /// [`attached_packages_anywhere_cycle_result`] returns no packages rather
    /// than panicking.
    #[salsa::tracked(returns(ref), cycle_result = attached_packages_anywhere_cycle_result)]
    pub fn attached_packages_anywhere(self, db: &dyn Db) -> Vec<Name<'_>> {
        self.semantic_index(db)
            .attached_packages_anywhere()
            .into_iter()
            .map(|s| Name::new(db, s))
            .collect()
    }

    /// Package names from `::` / `:::` accesses in this file
    ///
    /// Packages are sorted by name and are unique. This maximizes the ability to
    /// backdate after small file edits.
    #[salsa::tracked(returns(ref))]
    fn namespace_accessed_packages(self, db: &dyn Db) -> Vec<Name<'_>> {
        // Sort and dedup on `&str` before converting to `Name`, avoids unnecessary
        // database accesses
        let mut names: Vec<&str> = self
            .semantic_index(db)
            .namespace_accesses()
            .iter()
            .map(|access| access.package())
            .collect();
        names.sort();
        names.dedup();
        names.into_iter().map(|name| Name::new(db, name)).collect()
    }

    /// All packages used in this file
    ///
    /// Sources:
    /// - [Self::attached_packages_anywhere()], i.e. `library()` or `require()`
    ///   anywhere in the file (a package attached only inside a function is
    ///   still a dependency)
    /// - [Self::namespace_accessed_packages()], i.e. `::` or `:::`
    ///
    /// Packages are sorted by name and are unique. This maximizes the ability to
    /// backdate after small file edits.
    #[salsa::tracked(returns(ref))]
    pub fn used_packages(self, db: &dyn Db) -> Vec<Name<'_>> {
        let mut names: Vec<Name<'_>> = Vec::new();
        names.extend(self.attached_packages_anywhere(db));
        names.extend(self.namespace_accessed_packages(db));
        names.sort_by_cached_key(|package| package.text(db));
        names.dedup();
        names
    }

    /// What this file's analysis found to report, in report order. The
    /// findings carry facts, not wording: `oak_diagnostics` turns them into
    /// reports and selects which ones to publish.
    ///
    /// Not keyed on user configuration, so the memo isn't duplicated per
    /// setting combination.
    ///
    /// Ranges shift whenever text above them changes, so unlike
    /// `attached_packages()` and friends this query can't backdate.
    #[salsa::tracked(returns(ref))]
    pub fn diagnostics(self, db: &dyn Db) -> Vec<DiagnosticFinding> {
        let index = self.semantic_index(db);
        let layers = self.cross_file_layers(db, CollationView::Eager);

        // Repeating `library()` for a package attached before this file runs
        // is a no-op, even if the file's environment can't find the package.
        // Package tests can inherit `Depends` attachments while using a
        // different library.
        //
        // This filter belongs outside `semantic_index()`. If `b.R` attaches
        // only through qualified calls such as `base::require(q)`, reading
        // `cross_file_layers()` while indexing it can re-enter the index of
        // `a.R`, which sources `b.R`. Cycle recovery then drops the definitions
        // from that `source()` call.
        let attached_before_file = layers.attached_before_own(db);
        // Let `analysis_limit_reason()` handle the rebuild marker so a
        // refused call in the rebuilt index doesn't produce a second report.
        let mut diagnostics: Vec<DiagnosticFinding> = index
            .diagnostics()
            .iter()
            .filter(|diagnostic| **diagnostic != SemanticDiagnostic::SourceCycle)
            .filter_map(|diagnostic| {
                without_attached_before_file(diagnostic, &attached_before_file)
            })
            .map(|diagnostic| DiagnosticFinding::Semantic(diagnostic.into_owned()))
            .collect();

        // `cross_file_layers()` records cycle recovery on its result because it cannot
        // emit a `SemanticDiagnostic`. Report that recovery here unless
        // `semantic_index()` rebuilt the file without imports. In that case
        // the file already has an analysis limit.
        if !index.rebuilt_without_imports() && layers.recovered_source_cycle() {
            diagnostics.push(DiagnosticFinding::SourceCycle {
                loader: loader(db, self),
            });
        }

        diagnostics.extend(
            inherited_shadow_diagnostics(db, self)
                .into_iter()
                .map(DiagnosticFinding::InheritedShadow),
        );

        // Keep this query independent of limits in unrelated files.
        // `oak_diagnostics` checks `workspace_analysis_limit()` when it
        // decides which findings to publish.
        let limit = match self.analysis_limit_reason(db) {
            Some(AnalysisLimitReason::Denied(denial)) => {
                Some(AnalysisLimitFinding::Denied { call: denial.call })
            },
            Some(AnalysisLimitReason::RebuiltWithoutImports) => {
                Some(AnalysisLimitFinding::RebuiltWithoutImports {
                    loader: loader(db, self),
                })
            },
            None => None,
        };
        diagnostics.extend(limit.map(DiagnosticFinding::AnalysisLimit));
        diagnostics
    }

    /// The root containing this file, if any.
    ///
    /// Packaged files ask the db which live root holds the package via
    /// [`SourceDb::root_by_package`]. That branch covers library files too, which
    /// normally have a package. It also keeps the common case cheap: it
    /// depends on each root's package list, not its full file set.
    ///
    /// Unpackaged files go through `root_by_file()`, the deepest root whose
    /// scan actually reached the file. If no scan reached it (an editor
    /// buffer opened before any scan, so it sits in orphan), we fall back
    /// to a URL-prefix lookup so the file still resolves to the workspace
    /// folder it lives under.
    ///
    /// Returns `None` if no live root lists the file's package, or if the file
    /// is in `OrphanRoot` and its URL falls outside every workspace folder.
    ///
    /// Callers that need to distinguish workspace from library roots
    /// inspect `root.kind(db)`.
    #[salsa::tracked(returns(copy))]
    pub fn root(self, db: &dyn SourceDb) -> Option<Root> {
        if let Some(pkg) = self.package(db) {
            return db.root_by_package(pkg);
        }
        root_by_file(db, self).or_else(|| root_by_path(db, self.path(db)))
    }

    /// Anchor directory for relative paths written in this file, such as
    /// `source("path")` arguments. `None` for a file with no filesystem path,
    /// such as an untitled document.
    ///
    /// Use the nearest enclosing environment directory within the workspace
    /// root, or the workspace root if there is none. R resolves relative paths
    /// against `getwd()`, so this assumes a session started in that directory
    /// to load its `.Rprofile` or `.Renviron`. See
    /// [`Root::environment_dirs()`](crate::Root::environment_dirs).
    ///
    /// Do not retry missing paths against the workspace root. That would
    /// resolve code intended for a different working directory and
    /// environment. Outside a workspace root, use the file's parent directory.
    ///
    /// Per-file anchoring approximates R's working directory. When a `source()`
    /// chain crosses environment directories, each file uses its own anchor
    /// here. R's `source()` calls leave `getwd()` unchanged by default, so
    /// nested calls instead use the session's working directory and can
    /// resolve different files.
    ///
    /// [`File::environment()`] uses the same workspace anchor to select a live
    /// environment. If none exists there, environment lookup falls back without
    /// changing this anchor.
    ///
    /// Reads only source inputs and [`File::root()`]. Neither depends on
    /// [`File::semantic_index()`], so resolving an anchor while building that
    /// index does not re-enter the semantic-index query.
    pub fn anchor_dir(self, db: &dyn SourceDb) -> Option<Utf8PathBuf> {
        let Some(anchor) = workspace_anchor(db, self) else {
            return Some(self.path(db).as_path()?.parent()?.to_path_buf());
        };

        // Workspace roots are file URLs by construction.
        anchor.dir(db).as_path().map(Utf8Path::to_path_buf)
    }

    /// The environment selected for this file's library lookup.
    ///
    /// A workspace file uses its nearest enclosing environment directory in
    /// [`Root::environment_dirs()`], or its root if no directory encloses it.
    /// If that directory has no live environment, lookup falls back to the
    /// root's environment, then to
    /// [`DbInputs::default_environment()`](crate::DbInputs::default_environment).
    /// Notebook cells select the workspace directory from their notebook's
    /// path. Library files use their library's [`Root::home_environment()`],
    /// the same as their package. Other files without a workspace root and
    /// virtual documents other than notebook cells use the default.
    ///
    /// Relative `source()` paths use the same workspace directory, even when
    /// environment lookup falls back. Notebook cells have no `source()` anchor
    /// because their own URIs are virtual. This query reads no semantic queries,
    /// so semantic queries can call it without introducing a cycle through it.
    #[salsa::tracked(returns(copy))]
    pub fn environment(self, db: &dyn SourceDb) -> Environment {
        file_environment(db, self)
    }

    /// The cells before this one in its open notebook, in document order.
    /// Empty when this file is not a notebook cell.
    ///
    /// Document order approximates run order, as in
    /// [`crate::load_context`]. Callers outside the resolver, such as Ark's
    /// diagnostics, use this to see what earlier cells attach.
    pub fn earlier_notebook_cells(self, db: &dyn SourceDb) -> &[File] {
        let Some(notebook) = notebook_by_cell(db, self) else {
            return &[];
        };
        let cells = notebook.cells(db);
        let index = cells.iter().position(|cell| *cell == self).unwrap_or(0);
        &cells[..index]
    }
}

/// Repeated `library()` calls leave already-attached packages in place.
/// Exclude them from diagnostics here rather than in [`File::semantic_index()`]
/// to avoid a Salsa cycle (see [`File::diagnostics()`]). Return `None` if
/// nothing remains to report.
fn without_attached_before_file<'a>(
    diagnostic: &'a SemanticDiagnostic,
    attached_before_file: &[&str],
) -> Option<Cow<'a, SemanticDiagnostic>> {
    let attached_before = |package: &String| attached_before_file.contains(&package.as_str());

    match diagnostic {
        SemanticDiagnostic::UninstalledPackage { package, .. } if attached_before(package) => None,
        SemanticDiagnostic::AmbiguousAttachOrder {
            packages,
            consequence_packages,
            range,
        } if packages.iter().any(attached_before) => {
            let retain = |order: &[String]| -> Vec<String> {
                order
                    .iter()
                    .filter(|package| !attached_before(package))
                    .cloned()
                    .collect()
            };
            let packages = retain(packages);
            let consequence_packages = retain(consequence_packages);
            if packages.len() < 2 || packages == consequence_packages {
                return None;
            }
            Some(Cow::Owned(SemanticDiagnostic::AmbiguousAttachOrder {
                packages,
                consequence_packages,
                range: *range,
            }))
        },
        _ => Some(Cow::Borrowed(diagnostic)),
    }
}

/// Find the workspace `Root` whose path is the longest-prefix ancestor
/// of `path`. Returns `None` for virtual documents and for paths outside
/// every workspace folder. [`File::root()`] uses this lookup when no scan has
/// reached the file. Environment lookup also uses it for a cell's notebook,
/// which is not represented by a [`File`].
pub(crate) fn root_by_path(db: &dyn SourceDb, path: &FilePath) -> Option<Root> {
    // Virtual documents (e.g. untitled scheme) don't have roots
    let path = path.as_path()?;
    db.workspace_roots()
        .roots(db)
        .iter()
        .filter_map(|root| {
            let root_path = root.path(db).as_path()?;
            path.starts_with(root_path).then_some((root_path, *root))
        })
        .max_by_key(|(root_path, _)| root_path.components().count())
        .map(|(_, r)| r)
}

fn build_semantic_index(file: File, db: &dyn Db) -> SemanticIndex {
    with_index_stack(file, db, || index_parsed(file, db, file.parse(db)))
}

/// Index `parsed` as if it were the contents of `file`. Other files, including
/// those that source `file`, still see the contents stored in the database.
///
/// Keep this index local to the request. Don't call this from a tracked
/// query. The proposed text isn't a database input.
pub(crate) fn build_proposed_index(file: File, db: &dyn Db, parsed: &OakParse) -> SemanticIndex {
    with_index_stack(file, db, || index_parsed(file, db, parsed))
}

/// Guard against stack overflow when `semantic_index` recurses across files.
fn with_index_stack(
    file: File,
    db: &dyn Db,
    build: impl FnOnce() -> SemanticIndex,
) -> SemanticIndex {
    #[cfg(test)]
    let _depth = recursion_depth::enter();

    if matches!(stacker::remaining_stack(), Some(left) if left < stdext::STACK_RED_ZONE) {
        log::trace!(
            "Deep cross-file recursion building semantic index for {}, growing the stack",
            file.path(db)
        );
    }

    stdext::ensure_stack(build)
}

fn index_parsed(file: File, db: &dyn Db, parsed: &OakParse) -> SemanticIndex {
    let resolver = SalsaImportsResolver::new(db, file);
    oak_index::build_index(&parsed.tree(), resolver)
}

fn attached_packages_cycle_result<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    file: File,
) -> Vec<Name<'db>> {
    record(db, Recovery::AttachedPackages(file));
    Vec::new()
}

fn attached_packages_anywhere_cycle_result<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    file: File,
) -> Vec<Name<'db>> {
    record(db, Recovery::AttachedPackagesAnywhere(file));
    Vec::new()
}

fn semantic_index_cycle_result(db: &dyn Db, _id: salsa::Id, file: File) -> SemanticIndex {
    record(db, Recovery::SemanticIndex(file));
    semantic_index_fallback(db, file)
}

fn semantic_index_fallback(db: &dyn SourceDb, file: File) -> SemanticIndex {
    log::warn!(
        "Cyclic `source()` detected at {}. Rebuilding without cross-file resolution.",
        file.path(db),
    );
    let parsed = file.parse(db);
    let resolver = oak_index::NoopImportsResolver::new(stub_declaration_table(db));
    oak_index::build_index(&parsed.tree(), resolver).recovered_from_source_cycle()
}

#[cfg(feature = "testing")]
impl File {
    /// Identifier ranges and values read by the scan's static evaluator.
    /// Used to check that inferred types contain the scan's known values.
    /// See [`SemanticIndex::static_reads()`].
    pub fn static_reads(self, db: &dyn Db) -> Vec<(TextRange, Value)> {
        self.semantic_index(db).static_reads().to_vec()
    }
}

/// Test-only recorder for the deepest `build_semantic_index` nesting.
#[cfg(test)]
pub(crate) mod recursion_depth {
    use std::cell::Cell;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    thread_local! {
        static CURRENT: Cell<usize> = const { Cell::new(0) };
    }
    static MAX: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn reset() {
        MAX.store(0, Ordering::Relaxed);
    }
    pub(crate) fn max() -> usize {
        MAX.load(Ordering::Relaxed)
    }

    /// Bumps the running depth on entry and records the peak. The returned guard
    /// decrements on drop.
    pub(crate) fn enter() -> Guard {
        let depth = CURRENT.with(|current| {
            let depth = current.get() + 1;
            current.set(depth);
            depth
        });
        MAX.fetch_max(depth, Ordering::Relaxed);
        Guard
    }

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            CURRENT.with(|current| current.set(current.get() - 1));
        }
    }
}
