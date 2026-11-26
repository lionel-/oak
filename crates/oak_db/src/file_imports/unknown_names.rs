//! Package-name membership for the standalone unknown-name check. It needs
//! neither binding kinds nor definitions, so it doesn't follow re-exports.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::AttachRegion;
use oak_semantic::semantic_index::SemanticCall;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::attach_calls;
use super::sourcing_attach_view;
use super::sourcing_offsets;
use super::CollationView;
use super::ImportView;
use crate::implied_attach_names;
use crate::load_context::contrib::testthat::is_testthat_file;
use crate::load_context::load_context;
use crate::load_context::LoadContext;
use crate::load_context::LoadKind;
use crate::load_context::SearchPathTail;
use crate::search::DEFAULT_SEARCH_PATH_PACKAGES;
use crate::Db;
use crate::Environment;
use crate::File;
use crate::Package;

pub struct FilePackageScope<'db> {
    db: &'db dyn Db,
    file: File,
    eager: Vec<Names<'db>>,
    deferred: Vec<Names<'db>>,
    attaches: Vec<(&'db SemanticCall, &'db AttachRegion, Names<'db>)>,
}

impl FilePackageScope<'_> {
    pub fn contains_at(&self, name: &str, offset: TextSize) -> bool {
        let view = ImportView::at(self.db, self.file, &offset);
        let enclosing = match view.collation {
            CollationView::Eager => &self.eager,
            CollationView::Deferred => &self.deferred,
        };
        enclosing.iter().any(|layer| layer.contains(name)) ||
            self.attaches.iter().any(|(call, region, names)| {
                names.contains(name) &&
                    view.attaches
                        .sees(self.file.semantic_index(self.db), call, region)
            })
    }
}

enum Names<'db> {
    From(&'db FxHashMap<String, String>),
    Exports {
        namespace: Option<&'db Namespace>,
        runtime: &'db [String],
        data: &'db [String],
    },
}

impl Names<'_> {
    fn contains(&self, name: &str) -> bool {
        match self {
            Self::From(imports) => imports.contains_key(name),
            Self::Exports {
                namespace,
                runtime,
                data,
            } => {
                let contains =
                    |sorted: &[String]| sorted.binary_search_by(|s| s.as_str().cmp(name)).is_ok();
                namespace.is_some_and(|ns| {
                    ns.exports.contains_str(name) || ns.possible_exports.contains_str(name)
                }) || contains(runtime) ||
                    contains(data)
            },
        }
    }
}

impl File {
    /// Prepare both collation views and every attach, including conditional
    /// and lazy attaches. Never expose a partially checked scope. Keep reading
    /// after a blocker so an independent metadata failure still gets reported.
    pub fn complete_package_scope(
        self,
        db: &dyn Db,
        mut report: impl FnMut(Option<TextRange>, Package, &str),
    ) -> Option<FilePackageScope<'_>> {
        let index = self.semantic_index(db);
        let mut scope = ScopeBuilder {
            db,
            complete: true,
            report: &mut report,
            checked_files: FxHashSet::default(),
        };
        let eager = scope.enclosing(self, CollationView::Eager);
        let deferred = scope.enclosing(self, CollationView::Deferred);
        let mut attaches = Vec::new();
        for (call, name, region) in attach_calls(index) {
            scope.attach(
                self.environment(db),
                vec![name.as_str()],
                Some(call.range()),
                |names| {
                    attaches.push((call, region, names));
                },
            );
        }
        scope.complete.then_some(FilePackageScope {
            db,
            file: self,
            eager,
            deferred,
            attaches,
        })
    }
}

struct ScopeBuilder<'db, 'a> {
    db: &'db dyn Db,
    complete: bool,
    checked_files: FxHashSet<File>,
    report: &'a mut dyn FnMut(Option<TextRange>, Package, &str),
}

impl<'db> ScopeBuilder<'db, '_> {
    fn enclosing(&mut self, file: File, view: CollationView) -> Vec<Names<'db>> {
        let db = self.db;
        let mut names = Vec::new();
        // A helper can run under multiple sourcing files (and environments).
        // Union their names, but resolve each attach before merging contexts.
        let mut pending = vec![file];
        let mut visited = FxHashSet::default();
        while let Some(target) = pending.pop() {
            if !visited.insert(target) {
                continue;
            }
            let context = load_context(db, target, view);
            self.loader(target, &context, &mut names);
            if context.kind.fixes_load_order() {
                continue;
            }
            for &parent in target.sourced_by(db) {
                let (offsets, lazy) = sourcing_offsets(db, target, parent, view);
                let positions = (!lazy && !offsets.is_empty()).then_some(offsets.as_slice());
                let attaches = sourcing_attach_view(view, positions);
                let index = parent.semantic_index(db);
                let packages = attach_calls(index)
                    .filter(|(call, _, region)| attaches.sees(index, call, region))
                    .map(|(_, name, _)| name.as_str())
                    .collect();
                self.attach(parent.environment(db), packages, None, |layer| {
                    names.push(layer)
                });
                pending.push(parent);
            }
        }
        names
    }

    /// Inspect the loader's named inputs before best-effort resolver lowering
    /// drops the unresolved ones. Predecessor attaches run in the loader's
    /// environment, while imports resolve in the owning package's environment.
    fn loader(&mut self, file: File, context: &LoadContext, names: &mut Vec<Names<'db>>) {
        let db = self.db;
        let env = context.kind.environment(db, file);
        let mut packages = context.implicit_attaches.clone();
        let mut tail = context.search_path.tail(env);
        if let LoadKind::Namespace(pkg) = context.kind {
            self.imports(pkg, names);
            self.complete &= !workspace_data(db, pkg, true);
            if let Some(depends) = pkg.depends(db) {
                packages.extend(depends.iter().map(String::as_str));
            } else {
                self.complete = false;
            }
            if is_testthat_file(file, pkg, db) {
                tail = SearchPathTail::Default(env);
            }
        }
        self.check_dynamic_attaches(file);
        for other in context
            .environments
            .lookup_files()
            .filter(|&other| other != file)
        {
            self.check_dynamic_attaches(other);
            for name in other.attached_packages(db) {
                packages.push(name.text(db));
            }
        }
        self.tail(tail, &mut packages);
        self.attach(env, packages, None, |layer| names.push(layer));
    }

    /// Source effects forward static attach names into the caller's index,
    /// but cannot forward a name for a dynamic attach. Check each source
    /// file at most once across both collation views, including cycles.
    fn check_dynamic_attaches(&mut self, file: File) {
        let db = self.db;
        let mut pending = vec![file];
        while let Some(file) = pending.pop() {
            if self.checked_files.insert(file) {
                self.complete &= !file.semantic_index(db).has_dynamic_attach();
                pending.extend(file.source_targets(db));
            }
        }
    }

    fn imports(&mut self, pkg: Package, names: &mut Vec<Names<'db>>) {
        let db = self.db;
        let ns = match pkg.read_namespace(db) {
            Ok(Some(ns)) => ns,
            other => {
                if let Err(message) = other {
                    (self.report)(None, pkg, message);
                }
                self.complete = false;
                return;
            },
        };
        self.complete &= !ns.has_conditional_imports;
        for name in &ns.package_imports {
            if let Some(source) = pkg.dependency(db, name) {
                names.push(self.exports(source, false, None));
            } else {
                self.complete = false;
            }
        }
        let imports = pkg.imported_from(db);
        for name in imports.values() {
            if let Some(source) = pkg.dependency(db, name) {
                self.exports(source, false, None);
            } else {
                self.complete = false;
            }
        }
        names.push(Names::From(imports));
    }

    fn tail(&mut self, tail: SearchPathTail, attached: &mut Vec<&str>) {
        let db = self.db;
        let env = tail.environment();
        self.complete &= env.library_readiness(db).libraries.is_some();
        let packages: &[&str] = match tail {
            SearchPathTail::Base(_) => &["base"],
            SearchPathTail::Default(_) => &DEFAULT_SEARCH_PATH_PACKAGES,
        };
        for &name in packages {
            if env.package_by_name(db, name).is_some() {
                attached.push(name);
            } else {
                // R always has base. Other default packages need not be
                // installed. Do not mistake an unindexed installation in
                // this environment for an absent optional default.
                self.complete &= name != "base" &&
                    !env.status(db).library_roots().iter().any(|root| {
                        root.path(db).as_path().is_some_and(|path| {
                            path.join(name)
                                .join("Meta/package.rds")
                                .try_exists()
                                .unwrap_or(true)
                        })
                    });
            }
        }
    }

    fn attach(
        &mut self,
        env: Environment,
        mut pending: Vec<&'db str>,
        site: Option<TextRange>,
        mut add: impl FnMut(Names<'db>),
    ) {
        let db = self.db;
        let mut visited = FxHashSet::default();
        while let Some(name) = pending.pop() {
            if !visited.insert(name) {
                continue;
            }
            let Some(pkg) = env.package_by_name(db, name) else {
                self.complete = false;
                continue;
            };
            add(self.exports(pkg, true, site));
            let depends = pkg.depends(db).as_deref();
            self.complete &= depends.is_some();
            pending.extend(implied_attach_names(name, depends.unwrap_or_default()));
        }
    }

    fn exports(&mut self, pkg: Package, attached: bool, site: Option<TextRange>) -> Names<'db> {
        let db = self.db;
        let namespace = match pkg.read_namespace(db) {
            Ok(namespace) => namespace.as_ref(),
            Err(message) => {
                (self.report)(site, pkg, message);
                None
            },
        };
        let runtime = pkg.export_names(db);
        let needs_runtime = pkg.name(db) == "base" ||
            pkg.has_installed_export_patterns(db) ||
            namespace.is_none_or(Namespace::has_export_patterns);
        let data = if attached {
            self.complete &= !workspace_data(db, pkg, false);
            pkg.complete_lazy_data(db)
        } else {
            Some([].as_slice())
        };
        self.complete &=
            !pkg.is_pending(db) && (!needs_runtime || runtime.is_some()) && data.is_some();
        Names::Exports {
            namespace,
            runtime: runtime.unwrap_or_default(),
            data: data.unwrap_or_default(),
        }
    }
}

/// The sidecar enumerates installed data only. A source checkout with a
/// data directory might supply attached names, and internal package code
/// can also see objects from R/sysdata.rda. Bulk imports see neither.
fn workspace_data(db: &dyn Db, package: Package, internal: bool) -> bool {
    if package.is_installed(db) {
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
