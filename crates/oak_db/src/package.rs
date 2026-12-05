use std::io;
use std::sync::Arc;
use std::sync::LazyLock;

use aether_path::FilePath;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use oak_package_metadata::description::Description;
use oak_package_metadata::description::MacroDependencyFields;
use oak_package_metadata::description::Priority;
use oak_package_metadata::index::Index;
use oak_package_metadata::namespace::Namespace;
use regex::Regex;
use regex::RegexSet;
use rustc_hash::FxHashMap;
use salsa::Setter;
use stdext::result::ResultExt;

use crate::file_revision::report_untracked_if_zero;
use crate::package_rd::IndexedRdFile;
use crate::workspace::package_fetch_demand;
use crate::Db;
use crate::File;
use crate::FileRevision;
use crate::RootKind;
use crate::SourceDb;

/// An R package directory, installed in a library root or checked out in a
/// workspace root.
///
/// **Install-fact invariant.** Stored generated files and lazy names describe
/// the install the scanner last observed, which
/// [`Package::is_observed_install()`] reports. `oak_scan`'s observation
/// writer, `upsert_package_metadata()`, decides which facts each observation
/// makes obsolete and clears lazy names itself. Its callers in `oak_scan`
/// remove obsolete generated files in their membership write. A different
/// installed `DESCRIPTION` revision or a move into or out of an install makes
/// both obsolete. A different installed `INDEX` revision or a change in
/// lazy-data index presence makes lazy names obsolete and keeps stubs, whose
/// cache key comes from `DESCRIPTION`. See [`FactChange`]. Sidecar answers
/// for an older observation are dropped before they are merged. Selection
/// ([`SidecarFact::needs_request()`]) and lazy-data completeness
/// (`complete_lazy_data()`) trust a stored value without comparing revisions.
///
/// `oak_scan`'s `DbScan` writers are the supported path. The public setters
/// [`Self::set_generated_files()`], [`Self::set_lazy_data()`],
/// [`Self::set_export_names()`], and Salsa's `set_facts_revision()`,
/// `set_description_revision()`, `set_index_revision()` and
/// `set_has_lazy_data_index()` allow direct writes because `oak_scan` is a
/// separate crate, and because `oak_ide` tests and the fuzz harness call them
/// directly. Direct writers must follow the same invalidation rules and
/// supply facts for the observed install. Otherwise selection can skip
/// requests for stale stubs, and unknown-name diagnostics can treat stale
/// lazy names as complete.
#[salsa::input(debug)]
pub struct Package {
    /// URL of the package's `DESCRIPTION` file. Stable identity across
    /// rescans and workspace / library churn: scanners look up an
    /// existing `Package` by this URL before creating a new one. Two
    /// packages with the same `Package:` name can coexist on disk and the
    /// URL distinguishes them.
    ///
    /// The package's owning [`Root`] is not stored as a field. It is
    /// derived from live-graph containment via [`SourceDb::root_by_package`]: a
    /// package belongs to whichever `Root.packages` currently holds it.
    /// Workspace-vs-library is then `root.kind(db)`.
    #[returns(ref)]
    pub description_path: FilePath,
    // TODO(salsa): Expose a tracked `name_interned(db) -> Name<'db>`
    // method so `Environment::package_by_name()` and other lookups key on the
    // interned id rather than the string. Can't store `Name<'db>` on
    // `Package` directly because salsa inputs are lifetime-free.
    #[returns(ref)]
    pub name: String,
    /// Mtime of the package's `DESCRIPTION` file, or [`FileRevision::zero`]
    /// when it can't be stat'd. Drives the lazy [`Package::description`]
    /// query (and the `version` / `collation` derivations on top of it), the
    /// same way `namespace_revision` drives [`Package::namespace`]. We stat
    /// `DESCRIPTION` at scan time but parse it only on demand.
    ///
    /// Write through `oak_scan`'s observation writer to preserve the
    /// install-fact invariant on [`Package`].
    #[returns(copy)]
    pub description_revision: FileRevision,
    /// See [Package::description_revision].
    #[returns(copy)]
    pub namespace_revision: FileRevision,
    /// Whether the library scan found any `exportPattern()` entries. Lets the
    /// sidecar select packages without evaluating [`Self::namespace()`].
    #[default]
    #[returns(copy)]
    pub scanned_has_export_patterns: bool,
    /// An installed lazy-data index needs a successful sidecar read before
    /// an attached package's object names can be considered complete.
    /// Write through `oak_scan`'s observation writer to preserve the
    /// install-fact invariant on [`Package`].
    #[default]
    #[returns(copy)]
    pub has_lazy_data_index: bool,
    /// See [Package::description_revision]. [None] for workspace packages, which never
    /// have an `INDEX`.
    ///
    /// Write through `oak_scan`'s observation writer to preserve the
    /// install-fact invariant on [`Package`].
    #[returns(copy)]
    pub index_revision: Option<FileRevision>,
    /// In-memory `NAMESPACE`, checked by [`Package::namespace`] before it
    /// touches disk. Mirrors [`File::source_text_override`]: `None` means
    /// "read from disk". The scanners always leave it `None`. It's the
    /// injection point unit tests use to supply a namespace for a synthetic
    /// path with no file behind it, and the natural hook for an editor
    /// editing a package's `NAMESPACE` live.
    #[returns(ref)]
    pub namespace_override: Option<Namespace>,
    /// Private so Salsa's generated setter cannot bypass the operations that
    /// preserve source and generated files in [`Package::files()`]. Salsa's
    /// generated getter and setter inherit the field's visibility.
    ///
    /// Per-package granularity: adding or removing a file in one
    /// package doesn't invalidate tracked queries reading another
    /// package's files.
    ///
    /// The generated portion follows the install-fact invariant on [`Package`].
    #[returns(ref)]
    membership: PackageFiles,
    /// Other R files inside the package directory that aren't part of the
    /// loadable namespace: `tests/`, `inst/`, `data-raw/`, etc. These get LSP
    /// analysis (parse, semantic index) but aren't loaded with the package, so
    /// name resolution treats them as standalone scripts that just happen to
    /// live next to the package's code.
    ///
    /// **Placement invariant.** Same as [`Self::files`]: backpointer
    /// stays `Some(self)`, file lives in one of the two containers.
    #[returns(ref)]
    pub scripts: Vec<File>,
    /// Private so writes go through [`Package::set_lazy_data()`], which skips
    /// unchanged values. See [`Package::lazy_data()`].
    ///
    /// Follows the install-fact invariant on [`Package`]. `None` means no
    /// successful read since the scanner last cleared the names.
    #[default]
    #[returns(ref)]
    lazy_data_names: Option<Vec<String>>,
    /// Private so writes go through [`Package::set_export_names()`], which
    /// normalizes and skips unchanged values. See [`Package::export_names()`].
    #[default]
    #[returns(ref)]
    export_name_facts: Option<Vec<String>>,
    /// Crate-private so writes go through [`Package::set_rd_files()`], which
    /// keeps the order of [`Package::rd_topics()`] and assigns observations.
    #[default]
    #[returns(ref)]
    pub(crate) rd_topic_files: Vec<IndexedRdFile>,
    /// Crate-private so writes go through [`Package::set_rd_files()`], which
    /// keeps the order of [`Package::rd_macros()`] and assigns observations.
    #[default]
    #[returns(ref)]
    pub(crate) rd_macro_files: Vec<IndexedRdFile>,
    /// The [`Self::description_revision`] that the source files in
    /// [`Self::files`] and [`Self::scripts`] were fetched for, or [None] when
    /// they don't hold fetched sources: workspace packages, and library
    /// packages whose fetch hasn't landed or whose sources were cleared. The
    /// LSP source scheduler fetches whenever this differs from the current
    /// `description_revision`. Generated files don't count: they come from a
    /// separate job.
    ///
    /// The db holds this rather than the scheduler because
    /// [`IdentityMap`](crate::IdentityMap) hands back the same `Package` when
    /// a removed package is reinstalled or a library root is re-added. The
    /// helper that empties the package's lists resets this field, so the
    /// revived package is fetched again without the scheduler being told.
    ///
    /// Written only by `oak_scan`: set by `set_package_sources()`, reset by
    /// every other writer of the source files and `scripts`.
    #[default]
    #[returns(copy)]
    pub sources_revision: Option<FileRevision>,
    /// The [`Self::description_revision()`] for which host-supplied facts were
    /// ingested, or `None` if no ingestion has been recorded. Facts comprise
    /// generated files in [`Self::files()`], names in [`Self::lazy_data()`] and
    /// names in [`Self::export_names()`]. Coverage can be recorded even when
    /// all are empty or unknown.
    ///
    /// Fact invalidation resets this to `None`, including on upgrade. The LSP
    /// sidecar scheduler uses a mismatch with
    /// [`Self::description_revision()`] to identify packages needing facts,
    /// except those with a pending or failed request at that revision.
    ///
    /// Keeping coverage in the database lets removal and eviction reset it
    /// when they clear the facts. If [`IdentityMap`](crate::IdentityMap)
    /// revives the same [`Package`], the scheduler can request facts again
    /// without a removal notification.
    ///
    /// This records ingestion, not the validity of each fact. Generated files
    /// and lazy names remain usable while it is `None`, under the install-fact
    /// invariant on [`Package`].
    ///
    /// Normally written by `oak_scan`, through `merge_package_facts()` on
    /// ingestion and by fact invalidation for each [`FactChange`]. For direct
    /// writes, see [`Package`].
    #[default]
    #[returns(copy)]
    pub facts_revision: Option<FileRevision>,
    /// Advances whenever the scanner applies a [`FactChange`], even if the
    /// `DESCRIPTION` revision is unchanged. The sidecar checks this generation
    /// before applying either facts or failure, because [`Package`] identity
    /// survives a reinstall with the same mtime.
    #[default]
    #[returns(copy)]
    pub facts_generation: u64,
    /// The [`Self::description_revision()`] at which the host's source fetch
    /// failed, or `None` if none failed. A failure at the current revision
    /// prevents retries. Missing sources at that revision do not keep the
    /// package unsettled, but outstanding facts can ([`Self::is_pending()`]).
    ///
    /// Written only by `oak_scan`, through `DbScan::record_package_fetch_failure()`.
    /// `oak_scan` also clears it when the home environment's R build changes,
    /// so the new build can retry.
    #[default]
    #[returns(copy)]
    pub sources_failed_revision: Option<FileRevision>,
    /// The `DESCRIPTION` revision of a fetch queued or running when
    /// [`crate::PackageJobs::sources_may_be_fetched()`] turns `false`, or `None`.
    /// A matching completion clears it. While it matches the package's current
    /// revision, the fetch keeps the package unsettled even without demand
    /// ([`Self::is_pending()`]).
    ///
    /// Only the transition to disabled fetching sets this marker. While
    /// fetching is enabled, demand keeps packages without sources unsettled.
    /// Queueing a fetch writes no input, because a write would advance the
    /// Salsa revision and cancel diagnostics dispatched just before scheduling.
    ///
    /// Written only by `oak_scan`, through
    /// `DbScan::set_package_fetch_running_after_disable()`.
    #[default]
    #[returns(copy)]
    pub fetch_running_after_disable: Option<FileRevision>,
    /// The [`Self::description_revision()`] at which the host failed to
    /// compute the facts recorded by [`Self::facts_revision()`], or `None`.
    /// A failure at the current revision prevents retries. Missing facts at
    /// that revision do not keep the package unsettled, but outstanding sources
    /// can ([`Self::is_pending()`]).
    ///
    /// Written only by `oak_scan`: set by `DbScan::record_package_facts_failure()`
    /// and reset by fact invalidation for each [`FactChange`].
    #[default]
    #[returns(copy)]
    pub facts_failed_revision: Option<FileRevision>,
}

impl Package {
    /// Lazy data object names available through `pkg::name`, sorted and
    /// without duplicates. Names default to empty until the host reads the
    /// installed package's `data/Rdata.rds` with R and supplies them through
    /// `oak_scan`'s `merge_package_facts()`, which also records
    /// [`Package::facts_revision`]. Hosts do not currently supply names for
    /// workspace packages.
    pub fn lazy_data<Db: ?Sized + salsa::Database>(self, db: &Db) -> &[String] {
        self.lazy_data_names(db).as_deref().unwrap_or_default()
    }

    /// Lazy data names for an absence check. When the library scan found a
    /// lazy-data index, returns `None` until a read succeeds after the scanner
    /// last cleared the names. `Some([])` is a successful empty read. Without
    /// an index, the best-effort names from [`Self::lazy_data()`] are complete.
    ///
    /// The install-fact invariant on [`Package`] lets this trust stored names
    /// without checking [`Self::facts_revision()`]. Export refreshes and
    /// failures do not change whether lazy names are known.
    pub(crate) fn complete_lazy_data(self, db: &dyn SourceDb) -> Option<&[String]> {
        if !self.has_lazy_data_index(db) {
            return Some(self.lazy_data(db));
        }
        self.stored_lazy_data(db)
    }

    /// Lazy data object names read directly from the stored input. Unlike
    /// [`Self::lazy_data()`], returns `None` when names were never read or were
    /// cleared, and `Some([])` after a successful read of an empty index.
    pub fn stored_lazy_data<Db: ?Sized + salsa::Database>(self, db: &Db) -> Option<&[String]> {
        self.lazy_data_names(db).as_deref()
    }

    /// Replaces the lazy data object names, sorting and deduplicating the
    /// input. Skips the write when the normalized names are unchanged,
    /// because even an equal input write advances Salsa's revision.
    ///
    /// Direct writes must preserve the install-fact invariant on [`Package`].
    pub fn set_lazy_data<Db: ?Sized + salsa::Database>(
        self,
        db: &mut Db,
        names: impl Into<Option<Vec<String>>>,
    ) {
        let mut names = names.into();
        if let Some(names) = &mut names {
            names.sort();
            names.dedup();
        }
        if self.lazy_data_names(db) != &names {
            self.set_lazy_data_names(db).to(names);
        }
    }

    /// Whether an installed package has export patterns, without reading disk
    /// or parsing its `NAMESPACE`. In-memory metadata takes precedence over
    /// the scan result, as it does in [`Self::namespace()`].
    pub fn has_installed_export_patterns(self, db: &dyn SourceDb) -> bool {
        match self.namespace_override(db) {
            Some(namespace) => namespace.has_export_patterns(),
            None => self.scanned_has_export_patterns(db),
        }
    }

    /// The complete list of names the installed package exports, sorted and
    /// without duplicates, as host-supplied facts report them. The host
    /// computes them with R for `base`, which has no `NAMESPACE` export list,
    /// and for packages whose `NAMESPACE` has `exportPattern()`, and supplies
    /// them through `oak_scan`'s `merge_package_facts()`.
    ///
    /// - `Some(names)`: the names are known, and `names` is the whole list,
    ///   possibly empty.
    /// - `None`: the names are unknown. This is the default, and covers
    ///   packages that need no export names, failed reads, hosts without a
    ///   sidecar, and packages whose facts haven't arrived yet. An empty list
    ///   would claim the package exports nothing, so it can't stand for
    ///   unknown.
    ///
    /// Whether names can still arrive is not encoded here: read
    /// [`Self::is_pending()`] for that.
    pub fn export_names<Db: ?Sized + salsa::Database>(self, db: &Db) -> Option<&[String]> {
        self.export_name_facts(db).as_deref()
    }

    /// Replaces the export names, sorting and deduplicating known names.
    /// Skips the write when the normalized value is unchanged, because even
    /// an equal input write advances Salsa's revision.
    ///
    /// Prefer `oak_scan`'s `DbScan` writers, which pair export names with
    /// coverage and invalidation. For direct writes, see [`Package`].
    pub fn set_export_names<Db: ?Sized + salsa::Database>(
        self,
        db: &mut Db,
        mut names: Option<Vec<String>>,
    ) {
        if let Some(names) = &mut names {
            names.sort();
            names.dedup();
        }
        if self.export_name_facts(db) != &names {
            self.set_export_name_facts(db).to(names);
        }
    }

    /// Whether the package's exports are known without falling back on
    /// `exportPattern()` matching or on `base`'s missing export list: either
    /// its sources are fetched ([`Self::source_files()`]), so every binding a
    /// pattern can match is indexed, or its export names are known
    /// ([`Self::export_names()`]).
    ///
    /// Pattern blockers and the `base` fallback apply only while this is
    /// false. It reads inputs only, so any query can call it.
    pub fn exports_known<Db: ?Sized + salsa::Database>(self, db: &Db) -> bool {
        !self.source_files(db).is_empty() || self.export_names(db).is_some()
    }

    /// Whether the package belongs to a library root. Only library packages
    /// can have pending fetched sources or host-supplied lazy data that make
    /// an answer incomplete ([`Self::is_pending()`]).
    ///
    /// A workspace package's files come from scans, and edits invalidate
    /// answers directly. It also shadows an installed package of the same
    /// name ([`crate::Environment::package_by_name()`]), so lookup doesn't
    /// read that copy.
    pub fn is_installed(self, db: &dyn SourceDb) -> bool {
        db.root_by_package(self)
            .is_some_and(|root| root.kind(db) == RootKind::Library)
    }

    /// Whether the scanner last observed this package as installed, that is
    /// [`Self::index_revision()`] is `Some`. An installed package without an
    /// `INDEX` file has `Some(FileRevision::zero())`, so this is not a
    /// file-existence check.
    ///
    /// This differs from [`Self::is_installed()`], which follows root
    /// ownership, while a workspace has adopted a package that a nested
    /// library still lists until its next rescan. It reads inputs only, so
    /// any query can call it.
    pub fn is_observed_install<Db: ?Sized + salsa::Database>(self, db: &Db) -> bool {
        self.index_revision(db).is_some()
    }

    /// Whether outstanding source or fact work makes answers that read this
    /// library package incomplete. A settled package can lack sources or facts
    /// after failed requests. Packages outside library roots are always settled.
    ///
    /// A library package is unsettled if any of these conditions holds.
    ///
    /// - [`crate::PackageJobs::sources_may_be_fetched()`] is `true`, the package
    ///   is in [`package_fetch_demand()`], and neither [`Self::sources_revision()`]
    ///   nor [`Self::sources_failed_revision()`] matches its `DESCRIPTION`
    ///   revision. Readers need not wait for the host to queue the fetch.
    ///   [`Self::can_request_sources()`] must also hold, because the host
    ///   requests sources only for packages that pass it.
    /// - [`Self::fetch_running_after_disable()`] matches its `DESCRIPTION`
    ///   revision, so a fetch can deliver sources even with fetching disabled.
    /// - [`crate::PackageJobs::facts_may_be_computed()`] is `true`, and neither
    ///   [`Self::facts_revision()`] nor [`Self::facts_failed_revision()`] matches
    ///   its `DESCRIPTION` revision.
    ///
    /// Checking source demand reads [`package_fetch_demand()`], which reads
    /// every workspace file's semantic index. Do not call this method from
    /// [`File::semantic_index()`] or another query reached by
    /// [`package_fetch_demand()`], because that would form a Salsa cycle.
    pub fn is_pending(self, db: &dyn Db) -> bool {
        if !self.is_installed(db) {
            return false;
        }

        let revision = Some(self.description_revision(db));
        let jobs = db.package_jobs();

        if self.fetch_running_after_disable(db) == revision {
            return true;
        }

        if jobs.facts_may_be_computed(db) &&
            self.facts_revision(db) != revision &&
            self.facts_failed_revision(db) != revision
        {
            return true;
        }

        jobs.sources_may_be_fetched(db) &&
            self.can_request_sources(db) &&
            self.sources_revision(db) != revision &&
            self.sources_failed_revision(db) != revision &&
            package_fetch_demand(db).contains(&self)
    }
}

/// Fields a host needs to request a library package's sources.
impl Package {
    /// Whether a host can build a source request for this package: its
    /// `DESCRIPTION` has `Version:` and `Built:` fields, and
    /// [`Self::library_path()`] is known. Installed packages normally have all
    /// three, so a package failing this has a malformed or hand-made
    /// `DESCRIPTION`.
    ///
    /// A package failing this is never fetched and does not wait for
    /// sources ([`Self::is_pending()`]).
    pub fn can_request_sources(self, db: &dyn SourceDb) -> bool {
        self.version(db).is_some() && self.built(db).is_some() && self.library_path(db).is_some()
    }

    /// The library directory holding the package, the grandparent of its
    /// `DESCRIPTION` file. `None` for a virtual `DESCRIPTION` or one without
    /// a grandparent directory.
    pub fn library_path(self, db: &dyn SourceDb) -> Option<&Utf8Path> {
        self.description_path(db).as_path()?.parent()?.parent()
    }
}

/// File membership operations skip unchanged values because Salsa advances
/// the revision on every input write, even when the value is equal.
///
/// **Placement invariant.** A file in [`Package::files()`] must point back to
/// this package through `File::package()`. Every file with that backpointer
/// must be in this list or [`Package::scripts`]. Call these operations only through
/// `oak_scan`'s helpers, which keep the back-pointer and the container in
/// sync.
impl Package {
    /// Files used to analyze the package's namespace. Source files follow R's
    /// load order, and generated files come after all source files.
    ///
    /// The source files are the package's `R/*.R` files. When `DESCRIPTION`'s
    /// `Collate:` directive is present, they are exactly the files it lists, in
    /// that order. Files in `R/` not listed are excluded, matching R's loader
    /// (Writing R Extensions, section 1.1.1). When `Collate:` is absent, they
    /// are in raw basename byte order, matching R's `LC_COLLATE=C` installation collation.
    /// TODO(diagnostics): Lint files missing from collation.
    ///
    /// Generated files, such as `base`'s primitive stubs, supply bindings with
    /// no package source definition and are not subject to `Collate:`.
    pub fn files<Db: ?Sized + salsa::Database>(self, db: &Db) -> &[File] {
        self.membership(db).files()
    }

    /// The source files in [`Self::files()`], excluding generated files.
    /// For a library package, this is empty until its sources are fetched,
    /// even if generated files such as `base`'s primitive stubs are present.
    pub fn source_files<Db: ?Sized + salsa::Database>(self, db: &Db) -> &[File] {
        self.membership(db).sources()
    }

    /// Generated files, such as `base`'s primitive stubs, read directly from
    /// the membership input. Excludes the source files in [`Self::files()`].
    pub fn generated_files<Db: ?Sized + salsa::Database>(self, db: &Db) -> &[File] {
        self.membership(db).generated()
    }

    /// Replace the source files, keeping the generated files after them.
    pub fn set_source_files<Db: ?Sized + salsa::Database>(self, db: &mut Db, sources: Vec<File>) {
        if let Some(membership) = self.membership(db).with_sources(sources) {
            self.set_membership(db).to(membership);
        }
    }

    /// Replace the generated files, keeping the source files before them.
    ///
    /// Direct writes must preserve the install-fact invariant on [`Package`].
    pub fn set_generated_files<Db: ?Sized + salsa::Database>(
        self,
        db: &mut Db,
        generated: Vec<File>,
    ) {
        if let Some(membership) = self.membership(db).with_generated(generated) {
            self.set_membership(db).to(membership);
        }
    }

    /// Append `file` to the source files, unless the package already lists it.
    pub fn add_source_file<Db: ?Sized + salsa::Database>(self, db: &mut Db, file: File) {
        if let Some(membership) = self.membership(db).with_source_added(file) {
            self.set_membership(db).to(membership);
        }
    }

    /// Remove `file` from the source or generated files. Returns whether the
    /// package listed it.
    pub fn remove_file<Db: ?Sized + salsa::Database>(self, db: &mut Db, file: File) -> bool {
        let Some(membership) = self.membership(db).without(file) else {
            return false;
        };
        self.set_membership(db).to(membership);
        true
    }

    /// Remove every source and generated file.
    pub fn clear_files<Db: ?Sized + salsa::Database>(self, db: &mut Db) {
        if !self.membership(db).files().is_empty() {
            self.set_membership(db).to(PackageFiles::default());
        }
    }
}

#[salsa::tracked]
impl Package {
    pub fn namespace_path(self, db: &dyn SourceDb) -> Option<Utf8PathBuf> {
        Some(
            self.description_path(db)
                .as_path()?
                .parent()?
                .join("NAMESPACE"),
        )
    }

    /// The package's parsed `NAMESPACE`.
    ///
    /// Returns the in-memory override if one is set
    /// (`namespace_override`), otherwise reads `NAMESPACE` from disk and
    /// parses it. Lazy and tracked so we only pay the read and the R-parse
    /// for packages whose imports actually get resolved. Parsing every
    /// installed package's `NAMESPACE` eagerly would dominate the cost of
    /// scanning a library with hundreds of packages, so we defer it (#1265).
    ///
    /// `base` normally has no `NAMESPACE`. A source checkout can omit it
    /// too: installation would supply a default. Return `Ok(None)` there,
    /// not a read failure or a known empty namespace.
    #[salsa::tracked(returns(ref))]
    pub fn read_namespace(self, db: &dyn SourceDb) -> Result<Option<Namespace>, String> {
        if let Some(namespace) = self.namespace_override(db) {
            return Ok(Some(namespace.clone()));
        }

        // Depend on `namespace_revision()` so a bump forces a re-read
        report_untracked_if_zero(db, self.namespace_revision(db));

        let Some(namespace_path) = self.namespace_path(db) else {
            return Err(format!("No NAMESPACE path for {}", self.name(db)));
        };

        match db.read_to_string(&namespace_path) {
            Ok(text) => Namespace::parse(&text)
                .map(Some)
                .map_err(|err| format!("Failed to parse `{namespace_path}`: {err}")),
            Err(err) if err.kind() == io::ErrorKind::NotFound && self.name(db) == "base" => {
                Ok(Some(Namespace::default()))
            },
            Err(err)
                if err.kind() == io::ErrorKind::NotFound && self.index_revision(db).is_none() =>
            {
                Ok(None)
            },
            Err(err) => Err(format!("Failed to read `{namespace_path}`: {err}")),
        }
        .inspect_err(|message| log::error!("{message}"))
    }

    /// Best-effort metadata for queries that can still use partial answers.
    pub fn namespace(self, db: &dyn SourceDb) -> &Namespace {
        static EMPTY: LazyLock<Namespace> = LazyLock::new(Namespace::default);
        self.read_namespace(db)
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .unwrap_or(&EMPTY)
    }

    /// NAMESPACE `importFrom` entries keyed by imported name, each mapping to
    /// its source package name. Lets the resolution paths look up a name
    /// directly instead of scanning [`Namespace::imports`].
    ///
    /// The value is the source package's name, not a resolved `Package`:
    /// storing a resolved package would make this `NAMESPACE` index depend
    /// on the importer's environment and its library name indexes. Callers
    /// can use [`Package::import_source()`] to look up the source package
    /// directly when they do not need the unresolved package name.
    #[salsa::tracked(returns(ref))]
    pub fn imported_from(self, db: &dyn SourceDb) -> FxHashMap<String, String> {
        self.namespace(db)
            .imports
            .iter()
            .map(|import| (import.name.clone(), import.package.clone()))
            .collect()
    }

    /// Cache compiled `exportPattern()` regexes until `NAMESPACE` changes.
    /// Log and skip patterns unsupported by Rust's `regex` crate, including
    /// back-references accepted by R.
    #[salsa::tracked(returns(ref))]
    pub fn export_patterns(self, db: &dyn SourceDb) -> ExportPatterns {
        ExportPatterns::new(&self.namespace(db).export_patterns)
    }

    /// The package's `Version:`, parsed lazily from `DESCRIPTION`. `None`
    /// when the file is missing or has no version.
    ///
    /// A narrow query over [`Package::description`]: editing `DESCRIPTION`
    /// without changing `Version:` backdates here, so downstream isn't
    /// disturbed.
    #[salsa::tracked(returns(ref))]
    pub fn version(self, db: &dyn SourceDb) -> Option<String> {
        self.description(db)
            .as_ref()
            .map(|description| description.version.clone())
    }

    /// The package's `Built:`, parsed lazily from `DESCRIPTION`. `None` when
    /// the file is missing or has no `Built:` field (only installed packages have one).
    ///
    /// Build timestamps change on every install, so backdating probably isn't that
    /// important here, so we don't track this method.
    pub fn built(self, db: &dyn SourceDb) -> Option<String> {
        self.description(db)
            .as_ref()
            .and_then(|description| description.built.clone())
    }

    /// The package's `Priority:`, parsed lazily from `DESCRIPTION`. `None` when the file
    /// is missing or has no `Priority:` field (only base and recommended packages have
    /// one)
    #[salsa::tracked(returns(ref))]
    pub fn priority(self, db: &dyn SourceDb) -> Option<Priority> {
        self.description(db)
            .as_ref()
            .and_then(|description| description.priority.clone())
    }

    /// The package's `Depends:`, parsed lazily from `DESCRIPTION`. `None` when the file
    /// is missing. Narrow query over [`Package::description`], same backdating story as
    /// [`Package::version`].
    #[salsa::tracked(returns(ref))]
    pub fn depends(self, db: &dyn SourceDb) -> Option<Vec<String>> {
        self.description(db)
            .as_ref()
            .map(|description| description.depends.clone())
    }

    /// The basename order from `DESCRIPTION`'s `Collate:` field, parsed
    /// lazily. `None` when the field (or the file) is absent. Narrow query
    /// over [`Package::description`], same backdating story as
    /// [`Package::version`].
    #[salsa::tracked(returns(ref))]
    pub fn collation(self, db: &dyn SourceDb) -> Option<Vec<String>> {
        self.description(db)
            .as_ref()
            .and_then(|description| description.collate())
    }

    /// The `Version:`, `Built:` and `RdMacros:` fields of an installed
    /// package, read from the raw bytes of `DESCRIPTION` at
    /// [`Self::description_revision()`]. Help for a package that names this
    /// one in `RdMacros:` depends on these fields.
    ///
    /// Unlike [`Self::description()`], this reads `DESCRIPTION` files whose
    /// other fields aren't UTF-8. See [`MacroDependencyFields::parse()`].
    ///
    /// `None` when the metadata is unavailable: the file is missing or
    /// unreadable, lacks `Package:` or `Version:`, or has a non-ASCII value in
    /// one of these fields. An absent `Built:` or `RdMacros:` field doesn't
    /// make the metadata unavailable.
    #[salsa::tracked(returns(ref))]
    pub fn macro_dependency_metadata(self, db: &dyn SourceDb) -> Option<MacroDependencyFields> {
        report_untracked_if_zero(db, self.description_revision(db));

        let path = self.description_path(db).as_path()?;
        let bytes = match db.read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
            Err(err) => {
                log::error!("Failed to read `{path}`: {err:?}");
                return None;
            },
        };
        match MacroDependencyFields::parse(&bytes) {
            Ok(fields) => Some(fields),
            Err(err) => {
                log::error!("Failed to parse `{path}`: {err:?}");
                None
            },
        }
    }

    /// The text of `DESCRIPTION` read at [`Self::description_revision()`],
    /// with the metadata parsed from that same text. `None` when the file is
    /// missing, unreadable as UTF-8, or unparseable.
    ///
    /// Callers that need both the metadata and the bytes behind it, such as a
    /// cache key and a staged copy of the file, use this snapshot rather than
    /// [`Self::description()`]. Both queries read the file separately, so they
    /// can disagree after an edit that preserves the file's mtime.
    #[salsa::tracked(returns(ref))]
    pub fn description_snapshot(self, db: &dyn SourceDb) -> Option<DescriptionSnapshot> {
        report_untracked_if_zero(db, self.description_revision(db));

        let (text, description) = read_description(db, self.description_path(db).as_path()?)?;
        Some(DescriptionSnapshot {
            text: Arc::from(text),
            description,
        })
    }

    /// The package's parsed `DESCRIPTION`, or `None` when it's missing or
    /// unparseable.
    ///
    /// Lazy and tracked, keyed on `description_revision`. Reading is deferred
    /// so the library scanner can register an installed package without
    /// touching `DESCRIPTION` at all (it takes the name from the directory).
    ///
    /// `Description` is `PartialEq`, so salsa backdates this query when a
    /// `description_revision` bump turns out to leave the parsed content
    /// unchanged. The narrow `version` / `collation` queries on top firewall
    /// the other direction: a real `DESCRIPTION` edit that doesn't touch
    /// `Version:` / `Collate:` re-runs this query but backdates there.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn description(self, db: &dyn SourceDb) -> Option<Description> {
        // Depend on `description_revision()` so a bump forces a re-read
        report_untracked_if_zero(db, self.description_revision(db));

        let (_, description) = read_description(db, self.description_path(db).as_path()?)?;
        Some(description)
    }

    /// The package's parsed `INDEX`
    ///
    /// Returns `None` for workspace packages, which never have an `INDEX`.
    ///
    /// Returns an empty `Index` for installed packages with missing or unreadable
    /// indexes.
    #[salsa::tracked(returns(ref))]
    pub fn index(self, db: &dyn SourceDb) -> Option<Index> {
        // Depend on `index_revision()` so a bump forces a re-read.
        // Workspace packages don't have an `INDEX`.
        let revision = self.index_revision(db)?;
        report_untracked_if_zero(db, revision);

        let Some(parent) = self
            .description_path(db)
            .as_path()
            .and_then(|path| path.parent())
        else {
            log::error!("Failed to find `DESCRIPTION` parent for installed package.");
            return Some(Index::default());
        };

        let path = parent.join("INDEX");

        // The `index_revision()` early exit handled workspace packages, so we only handle
        // installed packages here. If an `INDEX` is missing, we silently return an empty
        // one ({translations} is an example). Otherwise, failure to parse logs an error.
        match db.read_to_string(&path) {
            Ok(text) => Some(Index::parse(&text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Some(Index::default()),
            Err(err) => {
                log::error!("Failed to read `{path}`: {err:?}");
                Some(Index::default())
            },
        }
    }
}

/// A kind of fact the host's sidecar supplies for an installed package.
/// Values stay in separate [`Package`] fields because their types differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SidecarFact {
    /// `base`'s primitive stubs, the generated files in [`Package::files()`].
    PrimitiveStubs,
    /// Names read from the installed lazy-data index ([`Package::lazy_data()`]).
    LazyData,
    /// Names exported by the installed package ([`Package::export_names()`]).
    ExportNames,
}

/// How long a stored [`SidecarFact`] stays valid: until the install changes,
/// or also until the library context the package is resolved in changes.
/// Selection applies it through [`SidecarFact::needs_request()`], and
/// `oak_scan`'s merge writer follows it field by field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Validity {
    /// Depends only on the install. The scanner clears it when it observes an
    /// install change. A stored value stays valid across context changes, so
    /// it is requested only when absent, and a merge that doesn't supply it
    /// keeps it.
    Install,
    /// Also depends on the home environment's ordered library paths and R
    /// build. Context invalidation clears it, it is requested whenever it is
    /// eligible, and a merge that doesn't supply it makes it unknown.
    Context,
}

/// A change the scanner observes that invalidates some sidecar facts. See
/// [`SidecarFact::cleared_by()`].
///
/// Variants are listed from strongest to weakest. Each clears every fact
/// cleared by the variants that follow. When several metadata changes apply
/// to one package, the scanner applies only the strongest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FactChange {
    /// An installed `DESCRIPTION` revision changed in either direction, the
    /// package became installed or became a workspace package, or the package
    /// was removed. Install transitions change [`Package::index_revision()`]
    /// presence.
    Install,
    /// At a fixed installed `DESCRIPTION` revision, the installed `INDEX`
    /// revision changed or the installed lazy-data index appeared or
    /// disappeared, as when a reinstall keeps the `DESCRIPTION` mtime. Stubs
    /// are kept: their cache key comes from `DESCRIPTION`, so the observation
    /// shows no different build key and a new request would use the same
    /// one. An installed package without an `INDEX` file has
    /// `Some(FileRevision::zero())`, which stays stable.
    InstallContents,
    /// A different installed `NAMESPACE` revision, or a change in the scanned
    /// `exportPattern()` flag, which can happen at an equal `NAMESPACE` mtime.
    ExportMetadata,
    /// The package's home environment, its ordered libraries or its R build
    /// changed, or a package was installed, upgraded or removed in one of
    /// those libraries.
    LibraryContext,
}

impl SidecarFact {
    pub const ALL: [SidecarFact; 3] = [
        SidecarFact::PrimitiveStubs,
        SidecarFact::LazyData,
        SidecarFact::ExportNames,
    ];

    pub(crate) fn validity(self) -> Validity {
        match self {
            SidecarFact::PrimitiveStubs | SidecarFact::LazyData => Validity::Install,
            SidecarFact::ExportNames => Validity::Context,
        }
    }

    /// Whether selection should request this fact for `package`, if eligible.
    /// An install fact is requested only when not stored. A context fact is
    /// requested whenever eligible, because a stored value may describe an
    /// older library context.
    pub fn needs_request<Db: ?Sized + salsa::Database>(self, db: &Db, package: Package) -> bool {
        match self.validity() {
            Validity::Install => !self.is_stored(db, package),
            Validity::Context => true,
        }
    }

    /// Whether `change` makes a stored value of this fact obsolete.
    pub fn cleared_by(self, change: FactChange) -> bool {
        match self {
            // A context fact. Every `FactChange` clears at least what
            // `LibraryContext` clears.
            SidecarFact::ExportNames => true,
            SidecarFact::LazyData => match change {
                FactChange::Install | FactChange::InstallContents => true,
                FactChange::ExportMetadata | FactChange::LibraryContext => false,
            },
            SidecarFact::PrimitiveStubs => match change {
                FactChange::Install => true,
                FactChange::InstallContents |
                FactChange::ExportMetadata |
                FactChange::LibraryContext => false,
            },
        }
    }

    /// Whether `package` stores a value for this fact. Stored install facts
    /// are reusable because the scanner clears them on observed install changes.
    /// Fetched sources do not count as stubs, and `Some([])` counts as stored
    /// lazy data. A stored context fact does not suppress requests.
    pub fn is_stored<Db: ?Sized + salsa::Database>(self, db: &Db, package: Package) -> bool {
        match self {
            SidecarFact::PrimitiveStubs => !package.generated_files(db).is_empty(),
            SidecarFact::LazyData => package.stored_lazy_data(db).is_some(),
            SidecarFact::ExportNames => package.export_names(db).is_some(),
        }
    }
}

/// See [`Package::description_snapshot()`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DescriptionSnapshot {
    pub text: Arc<str>,
    pub description: Description,
}

/// Read and parse `DESCRIPTION`. The caller depends on the package's
/// `description_revision()` before calling.
fn read_description(db: &dyn SourceDb, path: &Utf8Path) -> Option<(String, Description)> {
    match db.read_to_string(path) {
        Ok(text) => {
            let description = Description::parse(&text).log_err()?;
            Some((text, description))
        },
        // A missing `DESCRIPTION` is the normal "gone after a rescan" case
        // and stays quiet. A file that exists but can't be read is logged
        // rather than silently treated as absent.
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            log::error!("Failed to read `{path}`: {err:?}");
            None
        },
    }
}

/// Source files followed by generated files, with a private boundary between
/// them. Public construction accepts only source files, so callers cannot
/// supply an invalid boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageFiles {
    files: Vec<File>,

    /// `files[..sources_len]` are the source files, the rest generated.
    sources_len: usize,
}

impl PackageFiles {
    pub fn new(sources: Vec<File>) -> Self {
        Self {
            sources_len: sources.len(),
            files: sources,
        }
    }

    fn files(&self) -> &[File] {
        &self.files
    }

    fn sources(&self) -> &[File] {
        &self.files[..self.sources_len]
    }

    fn generated(&self) -> &[File] {
        &self.files[self.sources_len..]
    }

    /// Returns `None` for an unchanged source list, avoiding a Salsa input write.
    fn with_sources(&self, sources: Vec<File>) -> Option<Self> {
        if self.sources() == sources.as_slice() {
            return None;
        }
        let mut updated = Self::new(sources);
        updated.files.extend_from_slice(self.generated());
        Some(updated)
    }

    fn with_generated(&self, generated: Vec<File>) -> Option<Self> {
        if self.generated() == generated.as_slice() {
            return None;
        }
        let mut updated = Self::new(self.sources().to_vec());
        updated.files.extend(generated);
        Some(updated)
    }

    fn with_source_added(&self, file: File) -> Option<Self> {
        if self.files.contains(&file) {
            return None;
        }
        let mut updated = self.clone();
        updated.files.insert(self.sources_len, file);
        updated.sources_len += 1;
        Some(updated)
    }

    fn without(&self, file: File) -> Option<Self> {
        let index = self.files.iter().position(|candidate| *candidate == file)?;
        let mut updated = self.clone();
        updated.files.remove(index);
        if index < self.sources_len {
            updated.sources_len -= 1;
        }
        Some(updated)
    }
}

/// Compiled `exportPattern()` regexes of a package. See
/// [`Package::export_patterns()`].
#[derive(Debug, Clone)]
pub struct ExportPatterns {
    set: RegexSet,
}

impl ExportPatterns {
    fn new(patterns: &[String]) -> Self {
        let valid = patterns.iter().filter(|pattern| match Regex::new(pattern) {
            Ok(_) => true,
            Err(err) => {
                log::warn!("Skipping `exportPattern(\"{pattern}\")`: {err}");
                false
            },
        });
        let set = match RegexSet::new(valid) {
            Ok(set) => set,
            Err(err) => {
                log::error!("Failed to compile `exportPattern()` regexes: {err:?}");
                RegexSet::empty()
            },
        };
        Self { set }
    }

    /// Whether any pattern matches `name`. Like R, a pattern matches anywhere
    /// in the name unless it is anchored.
    pub fn is_match(&self, name: &str) -> bool {
        self.set.is_match(name)
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }
}

// Compare pattern text because it determines the compiled set.
impl PartialEq for ExportPatterns {
    fn eq(&self, other: &Self) -> bool {
        self.set.patterns() == other.set.patterns()
    }
}

impl Eq for ExportPatterns {}
