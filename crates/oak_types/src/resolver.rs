//! Request-time lookup. The cursor and matching occurrences share a walk,
//! but each occurrence keeps its own range and replacement link.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::CursorLookup;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Identifier;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::Package;
use oak_db::PackageResolution;
use oak_db::Resolution;
#[cfg(feature = "testing")]
use oak_db::Scope;
use oak_db::SupplierOutcome;
use oak_db::TypedSupplierReport;
use oak_db::UseLookup;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::ScopedUseId;
#[cfg(feature = "testing")]
use oak_semantic::UseId;

use crate::place_load::classify_supplier;
use crate::place_load::classify_writes;
#[cfg(feature = "testing")]
use crate::place_load::fold_lookup;
use crate::place_load::load_supplier;
use crate::place_load::lookup_value;
use crate::place_load::qualified_value;
use crate::union::UnionBuilder;
use crate::Type;

pub struct ResolvedVariable<'db> {
    pub name: Name<'db>,
    pub range: TextRange,
    pub cursor: ResolvedCursor<'db>,
}

/// The answer at the cursor. Only a use can share its answer with other
/// occurrences in [`Resolver::resolve_uses_of`].
pub struct ResolvedCursor<'db> {
    site: Option<(File, ScopedUseId)>,
    resolution: Resolution<'db>,
}

impl<'db> ResolvedCursor<'db> {
    pub fn resolution(&self) -> &Resolution<'db> {
        &self.resolution
    }

    pub fn into_definitions(self) -> Vec<Definition<'db>> {
        self.resolution.definitions
    }
}

pub struct ResolvedUse<'db> {
    pub range: TextRange,
    pub resolution: Resolution<'db>,
    pub replacement: Option<Definition<'db>>,
}

/// A bare name has a path per sourcing context. A qualified name has one
/// package decision, even when only a declaration supplies its value.
pub enum ResolvedName<'db> {
    Bare {
        report: TypedSupplierReport<'db, Type<'db>>,
        value: Type<'db>,
    },
    Qualified {
        package: Option<Package>,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        resolution: PackageResolution<'db>,
        value: Type<'db>,
    },
}

pub struct Resolver<'db> {
    db: &'db dyn Db,
}

impl<'db> Resolver<'db> {
    pub fn new(db: &'db dyn Db) -> Self {
        Self { db }
    }

    /// Resolve a variable after snapping the cursor to its name token.
    pub fn resolve_variable_at(
        &self,
        file: File,
        offset: TextSize,
    ) -> Option<ResolvedVariable<'db>> {
        let Identifier::Variable { name, range } = Identifier::classify(self.db, file, offset)?
        else {
            return None;
        };
        Some(ResolvedVariable {
            name,
            range,
            cursor: self.resolve_at(file, range.start()),
        })
    }

    /// Resolve an exact position, without snapping to a nearby token. A
    /// definition selects itself, even if a call would skip it.
    pub fn resolve_at(&self, file: File, offset: TextSize) -> ResolvedCursor<'db> {
        match file.cursor_lookup(self.db, offset) {
            Some(CursorLookup::Use(lookup)) => ResolvedCursor {
                site: Some((file, lookup.id())),
                resolution: self.resolve(lookup),
            },
            Some(CursorLookup::DefinitionSite(definition)) => ResolvedCursor {
                site: None,
                resolution: Resolution {
                    definitions: definition.into_iter().collect(),
                    ..Resolution::default()
                },
            },
            None => ResolvedCursor {
                site: None,
                resolution: Resolution::default(),
            },
        }
    }

    /// Compare with the last answer of the same kind and the cursor.
    /// The index lists uses in scope order, so those two comparisons
    /// suffice even for a generated scope with thousands of rebindings.
    pub fn resolve_uses_of(
        &self,
        file: File,
        name: Name<'db>,
        cursor: Option<&ResolvedCursor<'db>>,
    ) -> Vec<ResolvedUse<'db>> {
        let db = self.db;
        let seed = cursor.and_then(|cursor| {
            let (origin, site) = cursor.site?;
            (origin == file).then_some((site, cursor.resolution()))
        });
        let mut current = None;
        let mut value: Option<(_, Resolution)> = None;
        let mut callee = None;
        let mut uses = Vec::new();
        for (id, kind, range, replacement) in file.uses_with_replacements(db, name) {
            let scope = match current {
                Some((previous, scope)) if previous == id.scope => scope,
                _ => {
                    let Some(scope) = file.scope(db, id.scope) else {
                        panic!("Use has no scope")
                    };
                    current = Some((id.scope, scope));
                    value = None;
                    callee = None;
                    scope
                },
            };
            let last = match kind {
                UseKind::Value => &mut value,
                UseKind::Callee => &mut callee,
            };
            let resolution = match last {
                Some((other, answer)) if scope.same_lookup(db, *other, id.use_id) => answer.clone(),
                _ => {
                    let answer = match seed {
                        Some((site, answer))
                            if site.scope == id.scope &&
                                scope.same_lookup(db, site.use_id, id.use_id) =>
                        {
                            answer.clone()
                        },
                        _ => self.resolve(file.use_lookup(db, id.scope, id.use_id)),
                    };
                    *last = Some((id.use_id, answer.clone()));
                    answer
                },
            };
            uses.push(ResolvedUse {
                range,
                resolution,
                replacement,
            });
        }
        uses
    }

    fn resolve(&self, lookup: UseLookup<'db>) -> Resolution<'db> {
        lookup.resolve_with(classify_writes(self.db))
    }

    /// Resolve exactly the name spanning `expression`. Reject members and
    /// larger expressions that happen to end in a name, such as `-pkg::f`.
    pub fn resolve_name(&self, file: File, expression: TextRange) -> Option<ResolvedName<'db>> {
        let db = self.db;
        match Identifier::classify(db, file, expression.end())? {
            Identifier::Variable { range, .. } if range == expression => {
                let report = self.suppliers_at(file, range.start())?;
                let mut types = UnionBuilder::new(db);
                for supplier in report.paths.iter().flat_map(|path| &path.suppliers) {
                    if supplier.outcome != SupplierOutcome::NonBinding {
                        types.add_in_place(supplier.value);
                    }
                }
                Some(ResolvedName::Bare {
                    report,
                    value: lookup_value(types),
                })
            },
            Identifier::NamespaceAccess {
                package,
                name,
                visibility,
                range,
            } if range == expression => {
                let (package, resolution, value) =
                    qualified_value(db, file, package, name, visibility);
                Some(ResolvedName::Qualified {
                    package,
                    name,
                    visibility,
                    resolution,
                    value,
                })
            },
            _ => None,
        }
    }

    pub fn suppliers_at(
        &self,
        file: File,
        offset: TextSize,
    ) -> Option<TypedSupplierReport<'db, Type<'db>>> {
        let cursor = file.cursor_lookup(self.db, offset)?;
        Some(cursor.suppliers_with(classify_supplier(self.db), load_supplier(self.db)))
    }
}

/// Compare the real typed walks before rendering or merging paths. Coverage
/// includes misses; sources distinguish call ranks and read times. The last
/// step must agree on frame exit even when there is no further layer.
#[cfg(feature = "testing")]
pub fn assert_lookup_paths<'db>(db: &'db dyn Db, scope: Scope<'db>, id: UseId) {
    let lookup = || scope.file(db).use_lookup(db, scope.scope_id(db), id);
    let mut values = lookup();
    let value_trace = values.trace();
    fold_lookup(db, values);
    let mut sites = lookup();
    let site_trace = sites.trace();
    Resolver::new(db).resolve(sites);
    assert_eq!(site_trace, value_trace);
    let mut suppliers = lookup();
    let supplier_trace = suppliers.trace();
    CursorLookup::Use(suppliers).suppliers_with(classify_supplier(db), load_supplier(db));
    assert_eq!(supplier_trace, value_trace);
}
