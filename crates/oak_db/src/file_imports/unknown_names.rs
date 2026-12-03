//! Check the resolver's inputs before using lookup misses to warn about unknown names.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::AttachRegion;
use oak_semantic::semantic_index::SemanticDiagnostic;
use rustc_hash::FxHashSet;

use super::attach_calls;
use super::AttachBand;
use super::AttachView;
use super::CollationView;
use super::CrossFileLayers;
use super::FileLoadLayers;
use super::ImportLayer;
use crate::imports::attach_may_bind;
use crate::load_context::load_context;
use crate::load_context::search_path_kind;
use crate::load_context::LoadKind;
use crate::load_context::SearchPathTail;
use crate::search::attach_closure;
use crate::search::DEFAULT_SEARCH_PATH_PACKAGES;
use crate::Db;
use crate::File;
use crate::Package;

impl File {
    /// Whether a binding is possible for the unknown-name diagnostic. A missing report
    /// is uncheckable, not a lookup miss.
    pub fn name_may_be_in_scope(self, db: &dyn Db, offset: TextSize, name: &str) -> bool {
        self.suppliers_at(db, offset)
            .is_none_or(|report| report.has_evidence()) ||
            self.unconfirmed_attach_may_bind(db, offset, name)
    }

    /// A supplier miss is not evidence of absence if an unconfirmed source
    /// could have attached a supplier. Do not put that package on the ordinary
    /// lookup path: neither navigation nor an exact result follows from this.
    fn unconfirmed_attach_may_bind(self, db: &dyn Db, offset: TextSize, name: &str) -> bool {
        let index = self.semantic_index(db);
        let (scope, _) = index.scope_at(offset);
        let view = if index.scope_is_eager(scope) {
            AttachView::Eager(std::slice::from_ref(&offset))
        } else {
            AttachView::Lazy {
                offset,
                scope_id: scope,
            }
        };
        attach_calls(index).any(|(call, package, region)| {
            matches!(region, AttachRegion::Unknown) &&
                // Check the timing and scope if this attach did execute.
                view.sees(index, call, &AttachRegion::Unconditional) &&
                attach_may_bind(db, self, search_path_kind(db, self).attached_names(), package, name)
        })
    }

    /// Whether to enable resolver-based unknown-name warnings for this file.
    /// [`File::suppliers_at()`] determines visibility at each use.
    ///
    /// An incomplete input can suppress warnings throughout the file, even
    /// if it affects only one context. The check covers both collation views,
    /// the loader fallback, and inherited `source()` contexts. It checks the
    /// file's conditional attaches and those in function bodies even when a
    /// particular use cannot see them.
    ///
    /// Calls `report` once for each package with a `NAMESPACE` read or parse
    /// error, even if another input is already incomplete. The range is the
    /// earliest attach site in this file that reaches the package, if any.
    pub fn unknown_names_complete(
        self,
        db: &dyn Db,
        mut report: impl FnMut(Option<TextRange>, Package, &str),
    ) -> bool {
        let mut gate = Gate {
            db,
            file: self,
            complete: true,
            checked_packages: FxHashSet::default(),
            checked_files: FxHashSet::default(),
            checked_tails: Vec::new(),
            reported: FxHashSet::default(),
            report: &mut report,
        };

        let own = self.own_attaches(db, AttachView::Anywhere);
        gate.attach_band(own.band_after_tail(db));

        for view in [CollationView::Eager, CollationView::Deferred] {
            gate.load_layers(self.cross_file_layers(db, view));
            for site in self.inherited_layers(db, view) {
                // Each call alternative walks a subset of the merged walk's
                // names with the same seed and environment, so this band's
                // packages cover the calls' attaches. Its completeness
                // includes each call's walk (see `build_inherited_layers()`).
                gate.layers(&site.layers);
                for &tail in &site.outer_tails {
                    gate.tail(tail);
                }
            }
            gate.contexts(view);
        }
        gate.complete
    }
}

struct Gate<'db, 'a> {
    db: &'db dyn Db,
    file: File,
    complete: bool,
    /// An import check cannot stand in for an attach check. Only the latter
    /// needs complete lazy data.
    checked_packages: FxHashSet<(Package, bool)>,
    checked_files: FxHashSet<File>,
    checked_tails: Vec<SearchPathTail>,
    reported: FxHashSet<Package>,
    report: &'a mut dyn FnMut(Option<TextRange>, Package, &str),
}

impl Gate<'_, '_> {
    fn load_layers(&mut self, context: &FileLoadLayers) {
        self.complete &= !context.recovered_source_cycle();
        self.layer_list(context.enclosing());
        // The own context's rewalk of the later files' names attaches a
        // subset of this band's packages and meets a subset of its gaps.
        self.attach_band(&context.attaches());
        self.tail(context.tail());
    }

    fn layers(&mut self, layers: &CrossFileLayers) {
        self.layer_list(&layers.enclosing);
        self.attach_band(&layers.attaches);
        self.tail(layers.tail);
    }

    fn attach_band(&mut self, band: &AttachBand) {
        self.complete &= band.is_complete();
        self.layer_list(band.layers());
    }

    fn layer_list(&mut self, layers: &[ImportLayer]) {
        for layer in layers {
            self.layer(layer);
        }
    }

    fn layer(&mut self, layer: &ImportLayer) {
        let db = self.db;
        match layer {
            ImportLayer::File(_) | ImportLayer::SourcingFile { .. } => {},
            ImportLayer::Import(package) => self.package(*package, false),
            ImportLayer::Package(package) => self.package(*package, true),
            ImportLayer::From(importer) => {
                for source in importer.imported_from(db).values() {
                    match importer.dependency(db, source) {
                        Some(package) => self.package(package, false),
                        None => self.complete = false,
                    }
                }
            },
        }
    }

    /// Check namespace metadata and effects the resolver could not follow,
    /// which the lowered layers cannot account for on their own. As in
    /// [`File::inherited_layers()`], a fixed load order ends inheritance
    /// from files that source the current file.
    fn contexts(&mut self, view: CollationView) {
        let db = self.db;
        let mut pending = vec![self.file];
        let mut visited = FxHashSet::default();
        while let Some(target) = pending.pop() {
            if !visited.insert(target) {
                continue;
            }
            let context = load_context(db, target, view);
            if let LoadKind::Namespace(package) = context.kind {
                self.namespace(package);
            }
            // Recovery drops predecessor attaches from this context's layers.
            self.complete &= !target.cross_file_layers(db, view).recovered_source_cycle();
            self.unfollowed_effects(target);
            for member in context.environments.lookup_files() {
                self.unfollowed_effects(member);
            }
            if !context.kind.fixes_load_order() {
                pending.extend(target.sourced_by(db));
            }
        }
    }

    fn namespace(&mut self, package: Package) {
        let db = self.db;
        let namespace = match package.read_namespace(db) {
            Ok(Some(namespace)) => namespace,
            Ok(None) => {
                self.complete = false;
                return;
            },
            Err(message) => {
                self.report_failure(package, message);
                self.complete = false;
                return;
            },
        };
        // Lowering omits conditional imports and unresolved `import()`
        // packages. Unresolved `importFrom()` packages still have a layer
        // for `Gate::layer()` to check.
        self.complete &= !namespace.has_conditional_imports &&
            namespace
                .package_imports
                .iter()
                .all(|name| package.dependency(db, name).is_some()) &&
            !workspace_data(db, package, true);
    }

    /// Effects the resolver records nothing for, in `file` and the files it
    /// sources, transitively:
    ///
    /// - A dynamic attach. Source effects forward static attach names into
    ///   the caller's index, but have no name to forward for it.
    /// - A dynamic `source()`, or a literal one whose path resolves to no
    ///   workspace file (outside the workspace, or in a notebook cell, which
    ///   has no anchor). The unread file's definitions and attaches are
    ///   missing from lookup.
    /// - Source-cycle recovery, which rebuilds the index without attaches and
    ///   source sites.
    /// - A sourced file with dynamic exports, such as one running
    ///   `assign(nm, f)`. Sourcing it may bind names its exports don't list.
    ///   The file being linted is exempt from this check, even when reached
    ///   again through a sourcing context. Its own dynamic exports do not
    ///   suppress its unknown-name lints in standalone analysis either.
    ///
    /// Check each file at most once across both collation views, including
    /// cycles.
    fn unfollowed_effects(&mut self, file: File) {
        let db = self.db;
        let mut pending = vec![file];
        while let Some(file) = pending.pop() {
            if !self.checked_files.insert(file) {
                continue;
            }
            let index = file.semantic_index(db);
            let targets = file.source_targets(db);
            self.complete &= !index.has_dynamic_attach() &&
                !index.has_dynamic_source() &&
                !index
                    .diagnostics()
                    .contains(&SemanticDiagnostic::SourceCycle) &&
                file.source_sites(db)
                    .iter()
                    .all(|site| site.target().is_some()) &&
                targets.iter().all(|&target| {
                    target == self.file || !target.export_writes(db).has_dynamic_exports()
                });
            pending.extend(targets);
        }
    }

    /// [`SearchPathTail::layers()`] skips packages missing from the index.
    /// A missing index entry does not establish that the package is absent.
    fn tail(&mut self, tail: SearchPathTail) {
        if self.checked_tails.contains(&tail) {
            return;
        }
        self.checked_tails.push(tail);
        let db = self.db;
        let environment = tail.environment();
        self.complete &= environment.library_readiness(db).libraries.is_some();
        let names: &[&str] = match tail {
            SearchPathTail::Base(_) => &["base"],
            SearchPathTail::Default(_) => &DEFAULT_SEARCH_PATH_PACKAGES,
        };
        for &name in names {
            if let Some(package) = environment.package_by_name(db, name) {
                self.package(package, true);
                continue;
            }
            // `base` is required. For other defaults, disable warnings if
            // an installation exists or the disk check fails.
            self.complete &= name != "base" &&
                !environment.status(db).library_roots().iter().any(|root| {
                    root.path(db).as_path().is_some_and(|path| {
                        path.join(name)
                            .join("Meta/package.rds")
                            .try_exists()
                            .unwrap_or(true)
                    })
                });
        }
    }

    /// If `NAMESPACE` cannot enumerate exports, require an export list.
    /// Package sources alone can miss bindings created at load time.
    fn package(&mut self, package: Package, attached: bool) {
        if !self.checked_packages.insert((package, attached)) {
            return;
        }
        let db = self.db;
        let namespace = match package.read_namespace(db) {
            Ok(namespace) => namespace.as_ref(),
            Err(message) => {
                self.report_failure(package, message);
                None
            },
        };
        let needs_export_names = package.name(db) == "base" ||
            package.has_installed_export_patterns(db) ||
            namespace.is_none_or(Namespace::has_export_patterns);
        if attached {
            self.complete &=
                !workspace_data(db, package, false) && package.complete_lazy_data(db).is_some();
        }
        self.complete &=
            !package.is_pending(db) && (!needs_export_names || package.export_names(db).is_some());
    }

    fn report_failure(&mut self, package: Package, message: &str) {
        if self.reported.insert(package) {
            let site = self.attach_site(package);
            (self.report)(site, package, message);
        }
    }

    /// The earliest attach site that reaches `package`, even if the call
    /// names another package that attaches it indirectly.
    ///
    /// Each call is walked after the file's own tail only, not with the own
    /// context's seed, which skips a repeat of an earlier attach. The user's
    /// `library(p)` line is a more useful anchor for a broken `NAMESPACE`
    /// than the installed file, even when the call is a no-op. The verdict
    /// doesn't depend on the site: the band that attached the package first
    /// still checks it.
    fn attach_site(&self, package: Package) -> Option<TextRange> {
        let db = self.db;
        let environment = self.file.environment(db);
        let attached = search_path_kind(db, self.file).attached_names();
        let calls: Vec<_> = attach_calls(self.file.semantic_index(db)).collect();
        calls
            .into_iter()
            .rev()
            .find(|(_, name, _)| {
                attach_closure(db, environment, attached, [name.as_str()])
                    .packages
                    .contains(&package)
            })
            .map(|(call, _, _)| call.range())
    }
}

/// The sidecar enumerates installed data only. A source checkout with a
/// data directory might supply attached names, and internal package code
/// can also see objects from R/sysdata.rda. Bulk imports see neither.
///
/// Skip the check only for a package that is installed and that the scanner
/// last observed as installed (`is_observed_install()`). After a workspace
/// adopts a package, a nested library can hold it until its next rescan, so
/// `is_installed()` still follows the library. The observation has already
/// cleared `has_lazy_data_index()`, so `complete_lazy_data()` would vouch for
/// an empty installed index while `data/` is a source directory.
fn workspace_data(db: &dyn Db, package: Package, internal: bool) -> bool {
    if package.is_installed(db) && package.is_observed_install(db) {
        return false;
    }
    package
        .description_path(db)
        .as_path()
        .and_then(|path| path.parent())
        .is_some_and(|dir| {
            dir.join("data").try_exists().unwrap_or(true) ||
                (internal && dir.join("R/sysdata.rda").try_exists().unwrap_or(true))
        })
}
