//! Request-time lookup. The cursor and matching occurrences share a walk,
//! but each occurrence keeps its own range and replacement link.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::CalleeStep;
use oak_db::CursorLookup;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Identifier;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::OccurrenceLookups;
use oak_db::Package;
use oak_db::PackageResolution;
use oak_db::Resolution;
use oak_db::Scope;
use oak_db::SupplierOutcome;
use oak_db::TypedSupplierReport;
use oak_db::UseLookup;
use oak_semantic::semantic_index::ArgumentLookup;
use oak_semantic::semantic_index::OccurrenceUses;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::ScopeId;
use oak_semantic::ScopedUseId;
use oak_semantic::UseId;

use crate::place_load::classify_supplier;
use crate::place_load::classify_writes;
#[cfg(feature = "testing")]
use crate::place_load::fold_lookup;
use crate::place_load::load_lookup;
use crate::place_load::load_supplier;
use crate::place_load::lookup_value;
use crate::place_load::place_load;
use crate::place_load::qualified_value;
use crate::union::UnionBuilder;
use crate::AtomicKind;
use crate::Length;
use crate::Type;

pub struct ResolvedVariable<'db> {
    pub name: Name<'db>,
    pub range: TextRange,
    pub cursor: ResolvedCursor<'db>,
}

/// The answer at the cursor. Only the lookups of an occurrence can share
/// their answers with other occurrences in [`Resolver::resolve_uses_of`],
/// never the decision about which of them apply.
pub struct ResolvedCursor<'db> {
    file: Option<File>,
    lookups: Vec<(ScopedUseId, Resolution<'db>)>,
    resolution: Resolution<'db>,
    linked: Resolution<'db>,
}

impl<'db> ResolvedCursor<'db> {
    /// The bindings to navigate to.
    pub fn resolution(&self) -> &Resolution<'db> {
        &self.resolution
    }

    /// The bindings every applicable lookup reaches, for references and
    /// rename. In `t <- 5; lapply(xs, t)` the argument navigates to base
    /// `t()` but also reads the local `t`.
    pub fn linked(&self) -> &Resolution<'db> {
        &self.linked
    }

    pub fn into_definitions(self) -> Vec<Definition<'db>> {
        self.resolution.definitions
    }
}

/// One occurrence of a name, with the bindings every applicable lookup at
/// it reaches, as [`ResolvedCursor::linked()`] gives them.
pub struct ResolvedUse<'db> {
    pub range: TextRange,
    pub resolution: Resolution<'db>,
    pub replacement: Option<Definition<'db>>,
}

/// Whether the function lookup at a bare argument applies, decided from the
/// type of the argument's ordinary read before any function walk, and
/// whether a required lookup can find a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fallback {
    /// Every value is a function or a scalar string: only the read applies.
    None,
    /// Every returning value requires the function lookup, every candidate
    /// callee declares it, and some supplier may bind the name, possibly
    /// without a site. Navigate to the function, but link both.
    Prefer,
    /// As [`Fallback::Prefer`], but no supplier on the modeled paths may
    /// bind the name. This is not proof that no function exists: an attach
    /// Oak can't name adds no path, for example. Diagnostics can't treat it
    /// as proof. Navigate to the read, but link both.
    Missed,
    /// Either can apply: navigate to and link both.
    Join,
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
            Some(CursorLookup::Occurrence(lookups)) => {
                let mut answers = CursorAnswers {
                    resolver: self,
                    lookups: &lookups,
                    resolved: Vec::new(),
                };
                let (resolution, linked) =
                    self.occurrence_answer(lookups.occurrence.uses(), &mut answers);
                ResolvedCursor {
                    file: Some(file),
                    lookups: answers.resolved,
                    resolution,
                    linked,
                }
            },
            Some(CursorLookup::DefinitionSite(definition)) => {
                let resolution = Resolution {
                    definitions: definition.into_iter().collect(),
                    ..Resolution::default()
                };
                ResolvedCursor {
                    file: None,
                    lookups: Vec::new(),
                    linked: resolution.clone(),
                    resolution,
                }
            },
            None => ResolvedCursor {
                file: None,
                lookups: Vec::new(),
                resolution: Resolution::default(),
                linked: Resolution::default(),
            },
        }
    }

    /// The navigation and linked answers at an occurrence, from the answers
    /// of the lookups that apply. Only a bare argument has a choice: its
    /// ordinary read decides whether the callee's function lookup applies.
    /// `resolve` answers one lookup of the occurrence and is called at most
    /// once per lookup. The decision about which lookups apply is made here,
    /// for each occurrence, and never shared: only answers are.
    fn occurrence_answer(
        &self,
        uses: OccurrenceUses,
        answers: &mut impl LookupAnswers<'db>,
    ) -> (Resolution<'db>, Resolution<'db>) {
        let (read, lookup) = match uses {
            OccurrenceUses::Expression { id, kind } => {
                let answer = answers.resolution(id, kind);
                return (answer.clone(), answer);
            },
            OccurrenceUses::Lookup(lookup) => {
                let answer = answers.resolution(lookup.id(), UseKind::Function);
                return (answer.clone(), answer);
            },
            OccurrenceUses::Fallback { read, lookup } => (read, lookup),
        };
        let value = answers.resolution(read, UseKind::Value);
        let read_type = answers.read_type(read);
        let mut function = None;
        let fallback = self.fallback(read_type, lookup, || {
            let answer = answers.resolution(lookup.id(), UseKind::Function);
            // A definition site is a supplier, so only a lookup without one
            // needs the report.
            let supplied = !answer.definitions.is_empty() || answers.supplies_function(lookup.id());
            function = Some(answer);
            supplied
        });
        if fallback == Fallback::None {
            return (value.clone(), value);
        }
        let function =
            function.unwrap_or_else(|| answers.resolution(lookup.id(), UseKind::Function));
        let mut linked = join(&value, &function);
        // A new name could make a lookup without a site select another
        // function, whether it misses or reaches a supplier without one.
        linked.function_without_site = function.definitions.is_empty();
        // The rename closure edits every binding the read reaches. A skipped
        // write outside them is left behind and can hide a renamed function.
        // A value read skips none.
        if function.masking_write.is_some() {
            linked.masking_write = answers.uncovered_skip(lookup.id(), &value.definitions);
        }
        let navigation = match fallback {
            Fallback::Prefer => function,
            Fallback::Missed => value,
            Fallback::None | Fallback::Join => linked.clone(),
        };
        (navigation, linked)
    }

    /// Classify the type of the ordinary read, before any function walk. A
    /// scalar string names the function itself, so no other lookup applies.
    /// A value that may be a function, including `Unknown`, can't rule the
    /// fallback out. The function walk then stops at the same binding,
    /// because `Members::classify()` treats `Unknown` as callable.
    ///
    /// When only the function lookup applies, `supplied` tells whether it may
    /// find a function ([`may_supply_name()`]). It is called only then.
    fn fallback(
        &self,
        read: Type<'db>,
        lookup: ArgumentLookup,
        supplied: impl FnOnce() -> bool,
    ) -> Fallback {
        let db = self.db;
        let members = match read {
            Type::Union(union) => union.elements(db),
            _ => std::slice::from_ref(&read),
        };
        let needs: Vec<_> = members
            .iter()
            .filter_map(|&member| fallback_need(db, member))
            .collect();
        if needs.iter().all(|need| *need == Need::Supplies) {
            Fallback::None
        } else if needs.iter().all(|need| *need == Need::Requires) && !lookup.is_possible() {
            if supplied() {
                Fallback::Prefer
            } else {
                Fallback::Missed
            }
        } else {
            Fallback::Join
        }
    }

    /// Compare each lookup with the last answer of the same kind and the
    /// cursor's lookups. The index lists uses in scope order, so those
    /// comparisons suffice even for a generated scope with thousands of
    /// rebindings. Lookups share answers; the decision about which of an
    /// occurrence's lookups apply is made for each occurrence, because two
    /// sites can share a value lookup but not the callee's convention.
    pub fn resolve_uses_of(
        &self,
        file: File,
        name: Name<'db>,
        cursor: Option<&ResolvedCursor<'db>>,
    ) -> Vec<ResolvedUse<'db>> {
        let db = self.db;
        let seeds: &[(ScopedUseId, Resolution<'db>)] = match cursor {
            Some(cursor) if cursor.file == Some(file) => &cursor.lookups,
            _ => &[],
        };
        let mut current: Option<ScopeLookupCache<'_, 'db>> = None;
        let mut uses = Vec::new();
        for (occurrence, replacement) in file.occurrences_with_replacements(db, name) {
            let scope_id = occurrence.scope();
            // Answers are shared within a scope only, so a new scope starts
            // with no entries.
            let answers = match &mut current {
                Some(answers) if answers.scope_id == scope_id => answers,
                _ => {
                    let Some(scope) = file.scope(db, scope_id) else {
                        panic!("Use has no scope")
                    };
                    current.insert(ScopeLookupCache {
                        resolver: self,
                        file,
                        scope_id,
                        scope,
                        seeds,
                        value: None,
                        function: None,
                    })
                },
            };
            let (_, linked) = self.occurrence_answer(occurrence.uses(), answers);
            uses.push(ResolvedUse {
                range: occurrence.range(),
                resolution: linked,
                replacement,
            });
        }
        uses
    }

    fn resolve(&self, lookup: &UseLookup<'db>) -> Resolution<'db> {
        lookup.resolve_with(classify_writes(self.db))
    }

    fn suppliers(&self, lookup: &UseLookup<'db>) -> TypedSupplierReport<'db, Type<'db>> {
        let db = self.db;
        lookup.suppliers_with(classify_supplier(db), load_supplier(db))
    }

    /// Every write the function walk of `lookup` skips as a non-function, in
    /// any frame, in walk order.
    fn skipped_writes(&self, lookup: &UseLookup<'db>) -> Vec<Definition<'db>> {
        let mut classify = classify_writes(self.db);
        let mut skipped = Vec::new();
        lookup.resolve_with(|step| {
            let CalleeStep {
                name,
                source,
                definitions,
            } = step;
            let reaching = definitions.clone();
            let writes = classify(CalleeStep {
                name,
                source,
                definitions: &mut *definitions,
            });
            skipped.extend(
                reaching
                    .into_iter()
                    .filter(|write| !definitions.contains(write)),
            );
            writes
        });
        skipped
    }

    /// Whether some supplier may bind the name `lookup` looks up.
    fn supplies(&self, lookup: &UseLookup<'db>) -> bool {
        may_supply_name(&self.suppliers(lookup))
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

    /// The suppliers of the lookups navigation follows, so help agrees with
    /// go-to-definition.
    pub fn suppliers_at(
        &self,
        file: File,
        offset: TextSize,
    ) -> Option<TypedSupplierReport<'db, Type<'db>>> {
        let db = self.db;
        let lookups = match file.cursor_lookup(db, offset)? {
            CursorLookup::Occurrence(lookups) => lookups,
            cursor @ CursorLookup::DefinitionSite(_) => {
                return Some(cursor.suppliers_with(classify_supplier(db), load_supplier(db)));
            },
        };
        let report = |id: UseId| self.suppliers(carried(&lookups, id));
        Some(match lookups.occurrence.uses() {
            OccurrenceUses::Expression { id, .. } => report(id),
            OccurrenceUses::Lookup(lookup) => report(lookup.id()),
            OccurrenceUses::Fallback { read, lookup } => {
                let mut function = None;
                let read_type = load_lookup(db, carried(&lookups, read));
                let fallback = self.fallback(read_type, lookup, || {
                    let suppliers = report(lookup.id());
                    let supplied = may_supply_name(&suppliers);
                    function = Some(suppliers);
                    supplied
                });
                match fallback {
                    Fallback::None | Fallback::Missed => report(read),
                    Fallback::Prefer => function.unwrap_or_else(|| report(lookup.id())),
                    Fallback::Join => join_reports(report(read), report(lookup.id())),
                }
            },
        })
    }
}

/// The answers to the lookups of one occurrence, asked for by use. The
/// cursor answers from the lookups it carries. The bulk route shares
/// answers between consecutive uses of a scope whose lookups are the same.
trait LookupAnswers<'db> {
    /// The resolution of the use `id`, a lookup of `kind`.
    fn resolution(&mut self, id: UseId, kind: UseKind) -> Resolution<'db>;

    /// The type of the value read `id`, after its resolution.
    fn read_type(&mut self, id: UseId) -> Type<'db>;

    /// Whether some supplier may bind the name the function lookup `id`
    /// looks up ([`may_supply_name()`]).
    fn supplies_function(&mut self, id: UseId) -> bool;

    /// The first write the function lookup `id` skips as a non-function, in
    /// any frame, that `covered` doesn't contain ([`first_uncovered()`]).
    fn uncovered_skip(&mut self, id: UseId, covered: &[Definition<'db>])
        -> Option<Definition<'db>>;
}

/// The first of `skipped` that `covered` doesn't contain. Each occurrence
/// checks its own read.
fn first_uncovered<'db>(
    skipped: &[Definition<'db>],
    covered: &[Definition<'db>],
) -> Option<Definition<'db>> {
    skipped
        .iter()
        .find(|write| !covered.contains(write))
        .copied()
}

/// The cursor's occurrence, with the lookups `File::cursor_lookup()`
/// prepared for it. Each resolution is recorded to seed the bulk route.
struct CursorAnswers<'a, 'db> {
    resolver: &'a Resolver<'db>,
    lookups: &'a OccurrenceLookups<'db>,
    resolved: Vec<(ScopedUseId, Resolution<'db>)>,
}

impl<'db> LookupAnswers<'db> for CursorAnswers<'_, 'db> {
    fn resolution(&mut self, id: UseId, _kind: UseKind) -> Resolution<'db> {
        let lookup = carried(self.lookups, id);
        let answer = self.resolver.resolve(lookup);
        self.resolved.push((lookup.id(), answer.clone()));
        answer
    }

    fn read_type(&mut self, id: UseId) -> Type<'db> {
        load_lookup(self.resolver.db, carried(self.lookups, id))
    }

    fn supplies_function(&mut self, id: UseId) -> bool {
        self.resolver.supplies(carried(self.lookups, id))
    }

    fn uncovered_skip(
        &mut self,
        id: UseId,
        covered: &[Definition<'db>],
    ) -> Option<Definition<'db>> {
        first_uncovered(
            &self.resolver.skipped_writes(carried(self.lookups, id)),
            covered,
        )
    }
}

/// The lookup of the use `id` that `lookups` carries.
fn carried<'a, 'db>(lookups: &'a OccurrenceLookups<'db>, id: UseId) -> &'a UseLookup<'db> {
    match lookups.lookup(id) {
        Some(lookup) => lookup,
        None => panic!("{id:?} is not a use of the occurrence"),
    }
}

/// Answers for the occurrences of a name in one scope, in scope order.
/// Consecutive uses of a kind share the last entry while
/// `Scope::same_lookup()` holds in that scope.
struct ScopeLookupCache<'a, 'db> {
    resolver: &'a Resolver<'db>,
    file: File,
    scope_id: ScopeId,
    scope: Scope<'db>,
    seeds: &'a [(ScopedUseId, Resolution<'db>)],
    value: Option<Entry<'db>>,
    function: Option<Entry<'db>>,
}

/// The answer for the last lookup of a kind, with evidence from its walk.
/// Each piece of evidence is computed when an occurrence first asks for it
/// and lives as long as the answer: a walk with the same lookup gives the
/// same evidence. Decisions are not evidence: each occurrence makes its own.
struct Entry<'db> {
    use_id: UseId,
    resolution: Resolution<'db>,
    /// A value read's type.
    read_type: Option<Type<'db>>,
    /// Whether some supplier may bind a function lookup's name.
    supplied: Option<bool>,
    /// The writes a function lookup skips, in walk order.
    skipped: Option<Vec<Definition<'db>>>,
}

impl<'db> LookupAnswers<'db> for ScopeLookupCache<'_, 'db> {
    fn resolution(&mut self, id: UseId, kind: UseKind) -> Resolution<'db> {
        let (db, scope, scope_id) = (self.resolver.db, self.scope, self.scope_id);
        if let Some(entry) = self.entry(kind) {
            if scope.same_lookup(db, entry.use_id, id) {
                entry.use_id = id;
                return entry.resolution.clone();
            }
        }
        let seeded = self
            .seeds
            .iter()
            .find(|(site, _)| site.scope == scope_id && scope.same_lookup(db, site.use_id, id));
        let resolution = match seeded {
            Some((_, answer)) => answer.clone(),
            None => self.resolver.resolve(&self.lookup(id)),
        };
        *self.entry(kind) = Some(Entry {
            use_id: id,
            resolution: resolution.clone(),
            read_type: None,
            supplied: None,
            skipped: None,
        });
        resolution
    }

    fn read_type(&mut self, id: UseId) -> Type<'db> {
        let (db, scope) = (self.resolver.db, self.scope);
        match &mut self.value {
            Some(entry) if entry.use_id == id => *entry
                .read_type
                .get_or_insert_with(|| place_load(db, scope, id)),
            _ => place_load(db, scope, id),
        }
    }

    fn supplies_function(&mut self, id: UseId) -> bool {
        match &self.function {
            Some(Entry {
                use_id,
                supplied: Some(supplied),
                ..
            }) if *use_id == id => *supplied,
            _ => {
                let supplied = self.resolver.supplies(&self.lookup(id));
                if let Some(entry) = self.function.as_mut().filter(|entry| entry.use_id == id) {
                    entry.supplied = Some(supplied);
                }
                supplied
            },
        }
    }

    fn uncovered_skip(
        &mut self,
        id: UseId,
        covered: &[Definition<'db>],
    ) -> Option<Definition<'db>> {
        let missing = self
            .function
            .as_ref()
            .is_some_and(|entry| entry.use_id == id && entry.skipped.is_none());
        if missing {
            let skipped = self.resolver.skipped_writes(&self.lookup(id));
            if let Some(entry) = self.function.as_mut() {
                entry.skipped = Some(skipped);
            }
        }
        match &self.function {
            Some(Entry {
                use_id,
                skipped: Some(skipped),
                ..
            }) if *use_id == id => first_uncovered(skipped, covered),
            _ => first_uncovered(&self.resolver.skipped_writes(&self.lookup(id)), covered),
        }
    }
}

impl<'db> ScopeLookupCache<'_, 'db> {
    fn entry(&mut self, kind: UseKind) -> &mut Option<Entry<'db>> {
        match kind {
            UseKind::Value => &mut self.value,
            UseKind::Function => &mut self.function,
        }
    }

    /// The bulk route carries no lookups: it prepares one only when no
    /// entry or seed answers the use.
    fn lookup(&self, id: UseId) -> UseLookup<'db> {
        self.file.use_lookup(self.resolver.db, self.scope_id, id)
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
    fold_lookup(db, &values);
    let mut sites = lookup();
    let site_trace = sites.trace();
    Resolver::new(db).resolve(&sites);
    assert_eq!(site_trace, value_trace);
    let mut suppliers = lookup();
    let supplier_trace = suppliers.trace();
    suppliers.suppliers_with(classify_supplier(db), load_supplier(db));
    assert_eq!(supplier_trace, value_trace);
}

/// What one returning alternative of an argument's ordinary read needs from
/// `match.fun()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Need {
    /// A function, or a string of length one that names the function.
    Supplies,
    /// A value that names no function: the function lookup applies.
    Requires,
    /// A value that may be either, such as `Unknown` or a character
    /// vector of unknown length.
    Maybe,
}

/// `None` for `Never`, which returns no value.
fn fallback_need<'db>(db: &'db dyn Db, member: Type<'db>) -> Option<Need> {
    let character_need = |len: Length| match len.equals(Length::known(1)) {
        Some(true) => Need::Supplies,
        Some(false) => Need::Requires,
        None => Need::Maybe,
    };
    Some(match member {
        Type::Never => return None,
        Type::Function(_) => Need::Supplies,
        Type::Unknown | Type::Divergent(_) => Need::Maybe,
        Type::Null | Type::Environment => Need::Requires,
        Type::Literal(literal) if literal.storage(db) == AtomicKind::Character => {
            character_need(literal.len(db))
        },
        Type::Atomic(atomic) if atomic.storage(db) == AtomicKind::Character => {
            character_need(atomic.len(db))
        },
        Type::Literal(_) | Type::Atomic(_) => Need::Requires,
        Type::Union(_) => unreachable!("unions are flat"),
    })
}

/// The sites of an occurrence's value read and function lookup together.
/// The rename guards, `masking_write` and `function_without_site`, are set
/// by `Resolver::occurrence_answer()` alone.
fn join<'db>(left: &Resolution<'db>, right: &Resolution<'db>) -> Resolution<'db> {
    let mut definitions = left.definitions.clone();
    for &definition in &right.definitions {
        if !definitions.contains(&definition) {
            definitions.push(definition);
        }
    }
    Resolution {
        definitions,
        without_site: left.without_site.or(right.without_site),
        ..Resolution::default()
    }
}

/// Both reports, for an occurrence where either lookup can apply. A path
/// both walks take, as when the function walk stops at the same unknown
/// binding as the read, is listed once.
fn join_reports<'db, T: Clone + PartialEq>(
    mut left: TypedSupplierReport<'db, T>,
    right: TypedSupplierReport<'db, T>,
) -> TypedSupplierReport<'db, T> {
    for path in right.paths {
        if !left.paths.contains(&path) {
            left.paths.push(path);
        }
    }
    left.uncertain_attach |= right.uncertain_attach;
    for package in right.packages {
        if !left.packages.contains(&package) {
            left.packages.push(package);
        }
    }
    left
}

/// Whether some path of `report` has a supplier that may bind the name,
/// with or without a site. Unlike [`SupplierEvidence::binds_name()`], an
/// unidentified environment, a pattern or conditional export and an
/// unindexed base count.
fn may_supply_name<T>(report: &TypedSupplierReport<'_, T>) -> bool {
    report
        .paths
        .iter()
        .flat_map(|path| &path.suppliers)
        .any(|supplier| supplier.outcome != SupplierOutcome::NonBinding)
}
