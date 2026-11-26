//! Package-name membership for the standalone unknown-name check. It needs
//! neither binding kinds nor definitions, so it doesn't follow re-exports.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::AttachRegion;
use oak_semantic::semantic_index::SemanticCall;
use rustc_hash::FxHashMap;

use super::attach_calls;
use super::CollationView;
use super::ImportLayer;
use super::ImportView;
use super::OwnAttaches;
use crate::load_context::load_context;
use crate::load_context::LoadKind;
use crate::Db;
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
        let mut complete = true;
        // A broken importer has no import layers to visit below.
        for view in [CollationView::Eager, CollationView::Deferred] {
            if let LoadKind::Namespace(pkg) = load_context(db, self, view).kind {
                if let Err(message) = pkg.read_namespace(db) {
                    report(None, pkg, message);
                    complete = false;
                }
            }
        }
        let mut exports = |pkg: Package, attached, site: Option<TextRange>| {
            let ns = pkg.read_namespace(db);
            if let Err(message) = ns {
                report(site, pkg, message);
            }
            let runtime = pkg.export_names(db);
            let needs_runtime = pkg.name(db) == "base" ||
                pkg.has_installed_export_patterns(db) ||
                ns.as_ref().map_or(true, |ns| ns.has_export_patterns());
            let data = if attached {
                pkg.complete_lazy_data(db)
            } else {
                Some([].as_slice())
            };
            let known =
                !pkg.is_pending(db) && (!needs_runtime || runtime.is_some()) && data.is_some();
            (known, Names::Exports {
                namespace: ns.as_ref().ok(),
                runtime: runtime.unwrap_or_default(),
                data: data.unwrap_or_default(),
            })
        };

        let mut enclosing = |view| {
            let mut layers = Vec::new();
            // The file's own attaches are checked separately below, with
            // every attach view.
            let own = OwnAttaches::new(self, Vec::new(), Vec::new());
            let context = self.cross_file_layers(db, view);
            let sites = self.inherited_layers(db, view);
            let lookup_order = match sites.is_empty() {
                true => context.lookup_order(db, &own),
                false => context.flattened_lookup_order(db, sites, &own),
            };
            for layer in lookup_order {
                match layer {
                    ImportLayer::Package(pkg) | ImportLayer::Import(pkg) => {
                        let (known, names) =
                            exports(pkg, matches!(layer, ImportLayer::Package(_)), None);
                        complete &= known;
                        layers.push(names);
                    },
                    ImportLayer::From(pkg) => {
                        let imports = pkg.imported_from(db);
                        for source in imports.values() {
                            complete &= pkg
                                .dependency(db, source)
                                .is_some_and(|source| exports(source, false, None).0);
                        }
                        layers.push(Names::From(imports));
                    },
                    ImportLayer::File(_) | ImportLayer::SourcingFile { .. } => {},
                }
            }
            layers
        };
        let eager = enclosing(CollationView::Eager);
        let deferred = enclosing(CollationView::Deferred);
        let mut attaches = Vec::new();
        for (call, name, region) in attach_calls(self.semantic_index(db)) {
            if let Some(pkg) = self.package_by_name(db, name) {
                let (known, names) = exports(pkg, true, Some(call.range()));
                complete &= known;
                attaches.push((call, region, names));
            }
        }
        complete.then_some(FilePackageScope {
            db,
            file: self,
            eager,
            deferred,
            attaches,
        })
    }
}
