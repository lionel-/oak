//! Materializes a scenario database and executes its queries and edits.

use std::hash::Hash;
use std::hash::Hasher;
use std::path::Path;

use biome_rowan::TextSize;
use camino::Utf8PathBuf;
use oak_package_metadata::namespace::Namespace;
use rustc_hash::FxHashMap;
use rustc_hash::FxHasher;
use salsa::Setter;

use super::Answer;
use super::EventCallback;
use super::Observe;
use super::Observed;
use crate::classify_in_package;
use crate::file_reader::MapFileReader;
use crate::fuzz::scenario::Op;
use crate::fuzz::scenario::Query;
use crate::fuzz::scenario::Site;
use crate::fuzz::spec::FileId;
use crate::fuzz::spec::Owner;
use crate::fuzz::spec::PackageFacts;
use crate::fuzz::spec::PackageId;
use crate::fuzz::spec::PackageKind;
use crate::fuzz::spec::PackageSpec;
use crate::fuzz::spec::WorkspaceSpec;
use crate::fuzz::spec::LIBRARY_ROOT;
use crate::fuzz::spec::SCRIPT_ROOT;
use crate::test_path::file_path;
#[cfg(test)]
use crate::test_path::path_name;
#[cfg(test)]
use crate::AnalysisLimitFinding;
use crate::DbInputs;
#[cfg(test)]
use crate::DiagnosticFinding;
use crate::EnvironmentStatus;
use crate::File;
use crate::FileRevision;
use crate::Name;
#[cfg(test)]
use crate::NamespaceVisibility;
use crate::OakDatabase;
use crate::Package;
use crate::PackageFiles;
use crate::PackagePlacement;
use crate::Root;
use crate::RootKind;
use crate::SourceDb;

pub(crate) struct World {
    db: OakDatabase,
    /// Shares the database's reader, so [`Op::Depends`] can rewrite a
    /// `DESCRIPTION` before bumping its revision.
    descriptions: MapFileReader,
    /// Matches the database source text so offsets use post-edit text.
    spec: WorkspaceSpec,
    /// Indexed by [`FileId`] to match [`WorkspaceSpec::files`].
    files: Vec<File>,
    /// Indexed by [`PackageId`] to match [`WorkspaceSpec::packages`].
    packages: Vec<Package>,
    /// Indexed to match [`WorkspaceSpec::installed`].
    installed: Vec<Package>,
}

impl World {
    /// Do not evaluate semantic queries here. `cold_entry` must be Salsa's first query.
    pub(crate) fn materialize(spec: &WorkspaceSpec) -> Self {
        Self::materialize_into(spec, OakDatabase::with_file_reader)
    }

    /// Like [`World::materialize()`], passing every Salsa event of the
    /// database to `callback`.
    pub(crate) fn materialize_with_events(spec: &WorkspaceSpec, callback: EventCallback) -> Self {
        Self::materialize_into(spec, |reader| {
            OakDatabase::with_file_reader_and_event_callback(reader, callback)
        })
    }

    fn materialize_into(
        spec: &WorkspaceSpec,
        database: impl FnOnce(MapFileReader) -> OakDatabase,
    ) -> Self {
        // `DESCRIPTION` lacks NAMESPACE's override path, so serve it through
        // the reader to run `Package` metadata queries through the production parser.
        let description_texts: FxHashMap<Utf8PathBuf, String> = spec
            .installed
            .iter()
            .map(String::as_str)
            .chain(
                spec.packages
                    .iter()
                    .map(|package_spec| package_spec.name.as_str()),
            )
            .filter_map(|name| {
                let text = spec.description_text(name)?;
                let path = file_path(&spec.description_path(name));
                Some((path.as_path()?.to_path_buf(), text))
            })
            .collect();
        let descriptions = MapFileReader::new(description_texts);
        let mut db = database(descriptions.clone());

        let installed: Vec<Package> = spec
            .installed
            .iter()
            .map(|name| {
                Package::new(
                    &db,
                    file_path(&spec.description_path(name)),
                    name.clone(),
                    description_revision(spec.description_text(name).as_deref()),
                    FileRevision::zero(),
                    None,
                    None,
                    PackageFiles::default(),
                    Vec::new(),
                )
            })
            .collect();

        let packages: Vec<Package> = spec
            .packages
            .iter()
            .map(|package_spec| {
                Package::new(
                    &db,
                    file_path(&spec.description_path(&package_spec.name)),
                    package_spec.name.clone(),
                    description_revision(spec.description_text(&package_spec.name).as_deref()),
                    FileRevision::zero(),
                    None,
                    Some(parse_namespace(package_spec)),
                    PackageFiles::default(),
                    Vec::new(),
                )
            })
            .collect();

        let mut library_packages = installed.clone();
        library_packages.extend(
            spec.packages
                .iter()
                .zip(&packages)
                .filter(|(package_spec, _)| package_spec.kind == PackageKind::Library)
                .map(|(_, &package)| package),
        );
        let library = Root::new(
            &db,
            file_path(LIBRARY_ROOT),
            RootKind::Library,
            vec![],
            library_packages,
            vec![],
        );
        db.library_roots().set_roots(&mut db).to(vec![library]);
        // Keep `LibraryRoots` the union of the live environments' libraries,
        // as `oak_scan`'s environment writers would leave it.
        db.default_environment()
            .set_status(&mut db)
            .to(EnvironmentStatus::Resolved(vec![library]));

        let files: Vec<File> = spec
            .ids()
            .map(|id| {
                let owner = match spec.file(id).owner {
                    Owner::Script => None,
                    Owner::Package(package_id) => Some(packages[package_id.0]),
                };
                File::new(
                    &db,
                    file_path(&spec.absolute_path(id)),
                    FileRevision::zero(),
                    Some(spec.file(id).program.render().text),
                    owner,
                )
            })
            .collect();

        let mut roots = Vec::new();
        let scripts: Vec<File> = spec
            .ids()
            .filter(|&id| spec.file(id).owner == Owner::Script)
            .map(|id| files[id.0])
            .collect();
        if !scripts.is_empty() {
            roots.push(Root::new(
                &db,
                file_path(SCRIPT_ROOT),
                RootKind::Workspace,
                scripts,
                vec![],
                vec![],
            ));
        }

        for (index, package_spec) in spec.packages.iter().enumerate() {
            if package_spec.kind != PackageKind::Workspace {
                continue;
            }
            let package = packages[index];
            let owned = spec.ids().filter(
                |&id| matches!(spec.file(id).owner, Owner::Package(owner) if owner.0 == index),
            );

            // Match scanner placement: direct `R/` children are package files,
            // and other package files are standalone scripts.
            let mut candidates: Vec<File> = Vec::new();
            let mut scripts: Vec<File> = Vec::new();
            for id in owned {
                let absolute = spec.absolute_path(id);
                match classify_in_package(
                    Path::new(&package_spec.directory()),
                    Path::new(&absolute),
                ) {
                    PackagePlacement::File => candidates.push(files[id.0]),
                    PackagePlacement::Script => scripts.push(files[id.0]),
                    // `validate()` rejects nested `R/` files before materialization.
                    PackagePlacement::Skip => {
                        panic!("harness bug: {absolute} is nested below `R/` and cannot be loaded")
                    },
                }
            }
            // Partition direct `R/` children through `package.collation()` so
            // `DESCRIPTION` parsing, not a second copy of `PackageSpec::collate`,
            // determines which omitted files become scripts.
            let (collation, leftover) = split_by_collate(&db, candidates, package);
            scripts.extend(leftover);
            package.set_source_files(&mut db, collation);
            package.set_scripts(&mut db).to(scripts);
            roots.push(Root::new(
                &db,
                file_path(&package_spec.directory()),
                RootKind::Workspace,
                vec![],
                vec![package],
                vec![],
            ));
        }
        db.workspace_roots().set_roots(&mut db).to(roots);

        let mut world = Self {
            db,
            descriptions,
            spec: spec.clone(),
            files,
            packages,
            installed,
        };
        world.write_facts_jobs();
        for name in spec.facts.packages.keys() {
            world.write_package_facts(name);
        }
        world
    }

    pub(crate) fn apply(&mut self, op: &Op, observer: &mut dyn Observe) -> Observed {
        match op {
            Op::Query(query) => return self.query(query, observer),
            Op::Edit(edit) => {
                self.spec.file_mut(edit.file).program = edit.program.clone();
                let text = edit.program.render().text;
                // Match `oak_scan::inputs::upsert_editor()` so a `didChange` leaves the
                // file revision unchanged.
                self.files[edit.file.0]
                    .set_source_text_override(&mut self.db)
                    .to(Some(text));
            },
            Op::Facts(edit) => {
                self.spec.facts.apply(edit);
                match edit.package() {
                    Some(name) => self.write_package_facts(name),
                    None => self.write_facts_jobs(),
                }
            },
            Op::Depends(edit) => {
                edit.apply(&mut self.spec.depends);
                self.write_description(&edit.package);
            },
            Op::RemoveReexport(removal) => {
                removal.apply(&mut self.spec.packages);
                let id = removal.package;
                let namespace = parse_namespace(&self.spec.packages[id.0]);
                self.packages[id.0]
                    .set_namespace_override(&mut self.db)
                    .to(Some(namespace));
            },
        }
        Observed::proceed(None)
    }

    /// Calls `observer` only after the resolution query returns so it cannot warm the database first. [`Observed::reference`] identifies recovery firings from the observer's reference execution. See [`Observe`].
    pub(crate) fn query(&self, query: &Query, observer: &mut dyn Observe) -> Observed {
        let db = &self.db;
        match query {
            Query::Diagnostics(id) => {
                let _ = self.file(*id).diagnostics(db);
            },
            Query::Imports(id) => {
                let _ = self.file(*id).imports(db);
            },
            Query::ImportsAt(id, site) => {
                let _ = self.file(*id).imports_at(db, self.offset(*id, *site));
            },
            Query::ResolveAt(id, site) => {
                let definitions = self.file(*id).resolve_at(db, self.offset(*id, *site));
                let answer = Answer::Definitions(&definitions);
                return observer.answered(db, &self.spec, query, answer);
            },
            Query::LazyLookup(id, name) => {
                // The use comes from the spec's text, which the fresh reference
                // shares, so the reference finds the same use or skips too.
                let Some(offset) = self.lazy_use(*id, name) else {
                    return Observed::proceed(None);
                };
                let definitions = self.file(*id).resolve_at(db, offset);
                let answer = Answer::Definitions(&definitions);
                return observer.answered(db, &self.spec, query, answer);
            },
            Query::SuppliersAt(id, site) => {
                let report = self.file(*id).suppliers_at(db, self.offset(*id, *site));
                let answer = Answer::Suppliers(report.as_ref());
                return observer.answered(db, &self.spec, query, answer);
            },
            Query::LazySuppliers(id, name) => {
                // Skips exactly when `Query::LazyLookup` would, for the same reason.
                let Some(offset) = self.lazy_use(*id, name) else {
                    return Observed::proceed(None);
                };
                let report = self.file(*id).suppliers_at(db, offset);
                let answer = Answer::Suppliers(report.as_ref());
                return observer.answered(db, &self.spec, query, answer);
            },
            Query::VariableAt(id, site) => {
                let variable = self
                    .file(*id)
                    .resolve_variable_at(db, self.offset(*id, *site));
                let answer = Answer::Variable(variable.as_ref());
                return observer.answered(db, &self.spec, query, answer);
            },
            Query::ResolvedUsesOf(id, name) => {
                let uses = self
                    .file(*id)
                    .resolve_uses_of(db, Name::new(db, name.as_str()));
                let answer = Answer::ResolvedUses(&uses);
                return observer.answered(db, &self.spec, query, answer);
            },
            Query::UsedPackages(id) => {
                let _ = self.file(*id).used_packages(db);
            },
            Query::SourcedBy(id) => {
                let _ = self.file(*id).sourced_by(db);
            },
            Query::VisibleNamesAt(id, site) => {
                let names = self.file(*id).visible_names_at(db, self.offset(*id, *site));
                let answer = Answer::VisibleNames(&names);
                return observer.answered(db, &self.spec, query, answer);
            },
            Query::PackageNames(id, visibility) => {
                let _ = self.package(*id).names(db, *visibility);
            },
            Query::AllPackageDependencies => {
                let _ = crate::workspace::all_package_dependencies(db);
            },
            Query::PackageFetchDemand => {
                let _ = crate::workspace::package_fetch_demand(db);
            },
            Query::AllWorkspaceFileDependencies => {
                let _ = crate::workspace::all_workspace_file_dependencies(db);
            },
            Query::AllWorkspaceLoaderDependencies => {
                let _ = crate::workspace::all_workspace_loader_dependencies(db);
            },
            Query::AllWorkspacePackageDependencies => {
                let _ = crate::workspace::all_workspace_package_dependencies(db);
            },
            Query::DefaultSearchPathPackages => {
                let _ = crate::workspace::default_search_path_packages(db);
            },
            Query::WorkspaceAnalysisLimit => {
                let _ = crate::workspace_analysis_limit(db);
            },
            Query::DeferredReloadGroups => {
                let _ = crate::analysis_limit::deferred_reload_groups(db);
            },
            Query::PrivateCallersByTarget => {
                let _ = crate::file_source_site::private_callers_by_target(db);
            },
            Query::SemanticIndex(id) => {
                let _ = self.file(*id).semantic_index(db);
            },
            Query::Exports(id) => {
                let _ = self.file(*id).exports(db);
            },
            Query::ExportWrites(id) => {
                let _ = self.file(*id).export_writes(db);
            },
            Query::ExportValues(id) => {
                let values = self.file(*id).export_values(db);
                let answer = Answer::Values(values);
                return observer.answered(db, &self.spec, query, answer);
            },
            Query::AttachedPackages(id) => {
                let _ = self.file(*id).attached_packages(db);
            },
            Query::AttachedPackagesAnywhere(id) => {
                let _ = self.file(*id).attached_packages_anywhere(db);
            },
            Query::InheritedLayers(id, view) => {
                let _ = self.file(*id).inherited_layers(db, *view);
            },
            Query::SourcingEdges(id) => {
                let _ = self.file(*id).sourcing_edges(db);
            },
            Query::CrossFileLayers(id, view) => {
                let _ = self.file(*id).cross_file_layers(db, *view);
            },
            Query::PackageResolve(id, name, visibility) => {
                let package = self.package(*id);
                let name = Name::new(db, name.as_str());
                let definitions = package.resolve(db, name, *visibility);
                let _ = package.namespace_binding(db, name, *visibility).value(db);
                let answer = Answer::Definitions(&definitions);
                return observer.answered(db, &self.spec, query, answer);
            },
        }
        Observed::proceed(None)
    }

    /// Writes the job capability as `oak_scan`'s `set_facts_may_be_computed()`
    /// does, skipping an unchanged value.
    fn write_facts_jobs(&mut self) {
        let value = self.spec.facts.may_be_computed;
        let jobs = self.db.package_jobs();
        if jobs.facts_may_be_computed(&self.db) != value {
            jobs.set_facts_may_be_computed(&mut self.db).to(value);
        }
    }

    /// Writes `name`'s recorded [`PackageFacts`] to its `Package` inputs.
    /// Materialization and [`Op::Facts`] share this writer, so the fresh and
    /// incremental databases hold the same inputs. Revision setters skip
    /// unchanged values, as `oak_scan`'s do.
    fn write_package_facts(&mut self, name: &str) {
        let facts = self
            .spec
            .facts
            .packages
            .get(name)
            .cloned()
            .unwrap_or_default();
        let package = self.package_named(name);
        let current = Some(package.description_revision(&self.db));
        let PackageFacts {
            export_names,
            ingested,
            failed,
        } = facts;

        package.set_export_names(&mut self.db, export_names);
        let facts_revision = if ingested { current } else { None };
        if package.facts_revision(&self.db) != facts_revision {
            package.set_facts_revision(&mut self.db).to(facts_revision);
        }
        let failed_revision = if failed { current } else { None };
        if package.facts_failed_revision(&self.db) != failed_revision {
            package
                .set_facts_failed_revision(&mut self.db)
                .to(failed_revision);
        }
    }

    /// Updates `name`'s served `DESCRIPTION` and its revision.
    ///
    /// Recorded facts are written at the current revision, as if the host
    /// recomputed them with the same result. A fresh database built from the
    /// same spec also records facts there. Leaving them at the previous revision
    /// could make only the incremental database pending.
    ///
    /// Bypassing `oak_scan`'s observation writer preserves [`Package`]'s
    /// install-fact invariant only while the harness models no generated files
    /// or lazy names. If it adds either, revision changes here must clear them.
    fn write_description(&mut self, name: &str) {
        let text = self.spec.description_text(name);
        let revision = description_revision(text.as_deref());
        let package = self.package_named(name);
        let Some(path) = package.description_path(&self.db).as_path() else {
            panic!("harness bug: {name:?} has a virtual `DESCRIPTION` path");
        };
        self.descriptions.set(path.to_path_buf(), text);
        if package.description_revision(&self.db) != revision {
            package.set_description_revision(&mut self.db).to(revision);
        }
        if self.spec.is_facts_target(name) {
            self.write_package_facts(name);
        }
    }

    /// Scenario validation rejects dependency edits and facts for packages
    /// absent from the spec, so a missing package here is a harness bug.
    fn package_named(&self, name: &str) -> Package {
        if let Some(index) = self
            .spec
            .installed
            .iter()
            .position(|installed| installed == name)
        {
            return self.installed[index];
        }
        match self
            .spec
            .packages
            .iter()
            .position(|package| package.name == name)
        {
            Some(index) => self.packages[index],
            None => panic!("harness bug: no package named {name:?}"),
        }
    }

    pub(crate) fn db(&self) -> &OakDatabase {
        &self.db
    }

    /// The workspace the database holds, including every edit applied so far.
    pub(crate) fn spec(&self) -> &WorkspaceSpec {
        &self.spec
    }

    pub(crate) fn file(&self, id: FileId) -> File {
        self.files[id.0]
    }

    fn package(&self, id: PackageId) -> Package {
        self.packages[id.0]
    }

    pub(crate) fn offset(&self, id: FileId, site: Site) -> TextSize {
        let rendered = self.spec.file(id).program.render();
        let position = match site {
            Site::FirstCall => rendered.first_call.unwrap_or(0),
            Site::LastIdentifier => rendered.last_identifier.unwrap_or(0),
            Site::Eof => rendered.text.len(),
        };
        TextSize::from(position as u32)
    }

    /// Offset of the first [`LazyUse`] of `name` in the file's current text.
    ///
    /// [`LazyUse`]: oak_semantic::fuzz::LazyUse
    fn lazy_use(&self, id: FileId, name: &str) -> Option<TextSize> {
        let offset = self.spec.file(id).program.render().lazy_use(name)?;
        Some(TextSize::from(offset as u32))
    }

    /// Render import layers in lookup order, highest priority first. The
    /// layers reveal the file's load context even when source-cycle recovery
    /// leaves resolution incomplete.
    #[cfg(test)]
    pub(crate) fn import_layers(&self, id: FileId) -> Vec<String> {
        use crate::ImportLayer;

        self.file(id)
            .imports(&self.db)
            .iter()
            .map(|layer| match layer {
                ImportLayer::From(package) => format!("From({})", package.name(&self.db)),
                ImportLayer::Import(package) => format!("Import({})", package.name(&self.db)),
                ImportLayer::Package(package) => format!("Package({})", package.name(&self.db)),
                ImportLayer::File(file) => format!("File({})", path_name(file.path(&self.db))),
                ImportLayer::SourcingFile(view) => {
                    format!("File({})", path_name(view.file().path(&self.db)))
                },
            })
            .collect()
    }

    /// Returns the load-context loader for `id`, or `None` for standalone files.
    /// Unlike [`Self::import_layers()`], this excludes random `library()` attaches
    /// and `source()` edges.
    #[cfg(test)]
    pub(crate) fn loader(&self, id: FileId) -> Option<crate::Loader> {
        crate::load_context::loader(&self.db, self.file(id))
    }

    /// Root-relative `source()` targets. An empty result means no edge was recognized.
    #[cfg(test)]
    pub(crate) fn source_targets(&self, id: FileId) -> Vec<String> {
        self.file(id)
            .source_targets(&self.db)
            .iter()
            .map(|target| path_name(target.path(&self.db)))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn attached_packages(&self, id: FileId) -> Vec<String> {
        self.file(id)
            .attached_packages(&self.db)
            .iter()
            .map(|name| name.text(&self.db).to_string())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn attached_packages_anywhere(&self, id: FileId) -> Vec<String> {
        self.file(id)
            .attached_packages_anywhere(&self.db)
            .iter()
            .map(|name| name.text(&self.db).to_string())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn any_source_cycle(&self) -> bool {
        self.spec.ids().any(|id| self.source_cycle_reported(id))
    }

    /// A cycle can appear in the file's findings as a layer recovery or
    /// an index rebuild, even if the host withholds the report.
    #[cfg(test)]
    pub(crate) fn source_cycle_reported(&self, id: FileId) -> bool {
        self.file(id).diagnostics(&self.db).iter().any(|finding| {
            matches!(
                finding,
                DiagnosticFinding::SourceCycle { .. } |
                    DiagnosticFinding::AnalysisLimit(
                        AnalysisLimitFinding::RebuiltWithoutImports { .. }
                    )
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn package_description_path(&self, id: PackageId) -> String {
        path_name(self.package(id).description_path(&self.db))
    }

    #[cfg(test)]
    pub(crate) fn package_exports(&self, id: PackageId) -> Vec<String> {
        self.package(id).namespace(&self.db).exports.to_vec()
    }

    /// Preserves the distinction between an absent `Collate:` field and an
    /// explicitly empty one.
    #[cfg(test)]
    pub(crate) fn package_collation(&self, id: PackageId) -> Option<Vec<String>> {
        self.package(id).collation(&self.db).clone()
    }

    #[cfg(test)]
    pub(crate) fn package_imported_from(&self, id: PackageId) -> Vec<(String, String)> {
        let mut entries: Vec<(String, String)> = self
            .package(id)
            .imported_from(&self.db)
            .iter()
            .map(|(name, source)| (name.clone(), source.clone()))
            .collect();
        entries.sort();
        entries
    }

    #[cfg(test)]
    pub(crate) fn package_resolve(
        &self,
        id: PackageId,
        name: &str,
        visibility: NamespaceVisibility,
    ) -> Vec<String> {
        self.package(id)
            .resolve(&self.db, Name::new(&self.db, name), visibility)
            .iter()
            .map(|definition| path_name(definition.file(&self.db).path(&self.db)))
            .collect()
    }

    /// Paths of the definitions [`Query::LazyLookup`] finds. Panics when the
    /// file has no lazy use of `name`, since the scenario must supply one.
    #[cfg(test)]
    pub(crate) fn lazy_lookup(&self, id: FileId, name: &str) -> Vec<String> {
        let Some(offset) = self.lazy_use(id, name) else {
            panic!("file {} has no lazy use of {name:?}", id.0);
        };
        self.file(id)
            .resolve_at(&self.db, offset)
            .iter()
            .map(|definition| path_name(definition.file(&self.db).path(&self.db)))
            .collect()
    }
}

/// Parses the modeled directives with the production parser, for the
/// `NAMESPACE` override that keeps the database off disk at synthetic paths.
/// Validation has already checked this text, and removing a re-export leaves
/// a subset of the checked directives, so a parse failure here is a harness
/// error.
fn parse_namespace(package_spec: &PackageSpec) -> Namespace {
    match Namespace::parse(&package_spec.namespace_text()) {
        Ok(namespace) => namespace,
        Err(err) => panic!(
            "harness bug: generated NAMESPACE for {:?} failed to parse: {err:?}",
            package_spec.name
        ),
    }
}

/// Uses a content hash instead of a `DESCRIPTION` mtime so fresh and
/// incremental databases assign the same revision to the same text. Missing
/// files use [`FileRevision::zero()`], matching `oak_scan`'s stat-failure
/// sentinel.
fn description_revision(text: Option<&str>) -> FileRevision {
    let Some(text) = text else {
        return FileRevision::zero();
    };
    let mut hasher = FxHasher::default();
    text.hash(&mut hasher);
    // Keep a present file off the zero sentinel.
    FileRevision::from(u128::from(hasher.finish()) | 1)
}

/// Orders direct `R/` children by parsed `Collate:` entries and returns
/// omitted files as standalone scripts. An absent `Collate:` keeps every
/// candidate loadable in draw order.
///
/// Read `package.collation()` to exercise `DESCRIPTION` parsing through
/// `MapFileReader`, rather than duplicating `PackageSpec::collate`.
/// `leftover` preserves input order so identical seeds materialize identically.
fn split_by_collate(
    db: &dyn SourceDb,
    candidates: Vec<File>,
    package: Package,
) -> (Vec<File>, Vec<File>) {
    let Some(order) = package.collation(db).clone() else {
        return (candidates, Vec::new());
    };

    let basename = |file: File| file.path(db).file_name().map(|name| name.to_string());

    let loadable = order
        .iter()
        .filter_map(|name| {
            candidates
                .iter()
                .copied()
                .find(|file| basename(*file).as_deref() == Some(name.as_str()))
        })
        .collect();
    let leftover = candidates
        .into_iter()
        .filter(|file| {
            !order
                .iter()
                .any(|name| basename(*file).as_deref() == Some(name.as_str()))
        })
        .collect();

    (loadable, leftover)
}
