#[cfg(feature = "testing")]
use oak_db::count_lookup_work;
use oak_db::Coverage;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
#[cfg(feature = "testing")]
use oak_db::LookupWork;
use oak_db::Name;
use oak_db::PackageSource;
use oak_db::Scope;
use oak_db::Segment;
use oak_db::SourceCallView;
use oak_db::StepSource;
use oak_db::ValueStep;
use oak_db::ValueVisit;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::semantic_index::UseId;
use oak_semantic::use_def_map::Bindings;

use crate::infer::cycle_normalized_type;
use crate::infer::infer_definition_types;
use crate::place::Definedness;
use crate::place::Place;
use crate::union::UnionBuilder;
#[cfg(feature = "testing")]
use crate::value_trace;
use crate::Type;

/// Share one walk across assignments whose heads read the same snapshot.
/// A loop-carried binding can lead from this head through a definition
/// back to the same head, just as for a file or sourcing-call place.
#[salsa::tracked(
    returns(copy),
    cycle_initial = callee_cycle_initial,
    cycle_fn = callee_cycle_recover
)]
pub(crate) fn callee_type<'db>(db: &'db dyn Db, scope: Scope<'db>, head: UseId) -> Type<'db> {
    place_load(db, scope, head)
}

fn callee_cycle_initial<'db>(
    _db: &'db dyn Db,
    id: salsa::Id,
    _scope: Scope<'db>,
    _head: UseId,
) -> Type<'db> {
    Type::divergent(id)
}

fn callee_cycle_recover<'db>(
    db: &'db dyn Db,
    cycle: &salsa::Cycle,
    previous: &Type<'db>,
    ty: Type<'db>,
    _scope: Scope<'db>,
    _head: UseId,
) -> Type<'db> {
    cycle_normalized_type(db, *previous, ty, cycle)
}

/// The walk visits only reaching writes. Join their types across all
/// paths. Unbound paths contribute nothing; if no path supplies a value,
/// the name is unresolved, not an expression that never returns.
pub(crate) fn place_load<'db>(db: &'db dyn Db, scope: Scope<'db>, use_id: UseId) -> Type<'db> {
    #[cfg(feature = "testing")]
    let _lookup = value_trace::Lookup::enter();

    let file = scope.file(db);
    let lookup = file.use_lookup(db, scope.scope_id(db), use_id);
    let mut fold = PathFold {
        db,
        name: lookup.name(),
        top_level: None,
        types: UnionBuilder::new(db),
    };
    lookup.walk_values(&mut fold);
    match fold.types.build() {
        Type::Never => Type::Unknown,
        ty => ty,
    }
}

/// The flat union relies on `ValueStep::coverage` matching the walk's
/// stopping rule. After a definite write the walk sends no earlier write
/// in that frame. Only a callee with a non-function member can continue
/// to the next frame. An undefined path adds no type to the union.
struct PathFold<'db> {
    db: &'db dyn Db,
    name: Name<'db>,
    /// Every sourcing path that reaches this file's top level reads the
    /// same bindings. Infer them once, even on a caller-first path.
    top_level: Option<Place<'db>>,
    types: UnionBuilder<'db>,
}

impl<'db> ValueVisit<'db> for PathFold<'db> {
    fn step(&mut self, step: ValueStep<'db>) {
        if let Some(ty) = self.read(step) {
            self.types.add_in_place(ty);
        }
    }

    fn callee_step(&mut self, step: ValueStep<'db>) -> bool {
        let Some(ty) = self.read(step) else {
            return false;
        };
        self.add_callee(ty)
    }

    #[cfg_attr(not(feature = "testing"), allow(unused_variables))]
    fn path(&mut self, sourcing_file: Option<File>) {
        #[cfg(feature = "testing")]
        value_trace::record_path(self.db, sourcing_file);
    }

    #[cfg_attr(not(feature = "testing"), allow(unused_variables))]
    fn gap(&mut self, segment: Segment) {
        self.types.add_in_place(Type::Unknown);
        #[cfg(feature = "testing")]
        value_trace::record_step(
            || String::from(segment.gap_label()),
            &Place::defined(Type::Unknown, Definedness::PossiblyUndefined),
        );
    }
}

impl<'db> PathFold<'db> {
    fn read(&mut self, step: ValueStep<'db>) -> Option<Type<'db>> {
        let place = match step.source {
            StepSource::Bindings { scope, .. } if scope == ScopeId::from(0) => *self
                .top_level
                .get_or_insert_with(|| step_place(self.db, self.name, &step)),
            _ => step_place(self.db, self.name, &step),
        };
        #[cfg(feature = "testing")]
        value_trace::record_step(|| step.label(self.db), &place);
        place.chain_type()
    }

    /// Keep candidates and return whether any member skips the frame.
    /// A cycle placeholder is not evidence of a non-function. Keep it even
    /// when it is the only member, so cycle recovery can remove it.
    fn add_callee(&mut self, ty: Type<'db>) -> bool {
        match ty {
            Type::Function(_) | Type::Unknown | Type::Divergent(_) => {
                self.types.add_in_place(ty);
                false
            },
            Type::Union(union) => {
                let mut falls_through = false;
                for &member in union.elements(self.db) {
                    falls_through |= self.add_callee(member);
                }
                falls_through
            },
            Type::Literal(_) | Type::Atomic(_) | Type::Null | Type::Environment => true,
            Type::Never => false,
        }
    }
}

/// What `step` contributes to its path. Its definedness is the step's
/// ([`ValueStep::coverage`]), and its source says how its writes are typed. A
/// sourcing file is typed from its writes at its `source()` calls
/// ([`source_call_place()`]). An eager file read's end-of-file writes can
/// postdate the use, so it contributes `Unknown` when it binds the name.
fn step_place<'db>(db: &'db dyn Db, name: Name<'db>, step: &ValueStep<'db>) -> Place<'db> {
    let Some(coverage) = step.coverage else {
        return Place::Undefined;
    };
    let ty = match &step.source {
        StepSource::Bindings {
            file,
            scope,
            bindings,
        } => bindings_type(db, *file, *scope, bindings),
        StepSource::EndOfFile(layer_file) => match read_end_of_file_place(db, *layer_file, name) {
            Place::Defined { ty, .. } => ty,
            Place::Undefined => return Place::Undefined,
        },
        StepSource::SourceCall(view) => match source_call_view_type(db, view, name) {
            Some(ty) => ty,
            None => return Place::Undefined,
        },
        StepSource::EagerFile(_) => Type::Unknown,
        StepSource::Package(package) => package_value_type(db, package),
    };
    Place::defined(
        ty,
        Definedness::from_definite(coverage == Coverage::Definite),
    )
}

/// Only a literal identifies a package function. Do not infer the package's
/// scopes to follow aliases or evaluate other definitions.
pub(crate) fn package_value_type<'db>(db: &'db dyn Db, source: &PackageSource<'db>) -> Type<'db> {
    let mut builder = UnionBuilder::new(db);
    for definition in source.definitions() {
        builder.add_in_place(
            definition
                .function(db)
                .map_or(Type::Unknown, Type::Function),
        );
    }
    if source.has_unknown() {
        builder.add_in_place(Type::Unknown);
    }
    builder.build()
}

/// Read [`end_of_file_place()`], counting the read as `end_of_file_reads`
/// whether or not Salsa answers from memo.
fn read_end_of_file_place<'db>(db: &'db dyn Db, file: File, name: Name<'db>) -> Place<'db> {
    #[cfg(feature = "testing")]
    count_lookup_work(LookupWork::EndOfFileRead);
    end_of_file_place(db, file, name)
}

/// The type and definedness of `file`'s binding of `name` after its top level
/// has fully run, for a loader environment sibling or a file layer read at
/// its end. `source()` imports are chased to the sourced files' definitions.
///
/// Keyed by `file` and `name` rather than the reading use, so all readers of
/// the same end-of-file binding share a query result.
#[salsa::tracked(
    returns(copy),
    cycle_initial = end_of_file_place_cycle_initial,
    cycle_fn = end_of_file_place_cycle_recover
)]
pub(crate) fn end_of_file_place<'db>(db: &'db dyn Db, file: File, name: Name<'db>) -> Place<'db> {
    let definitions = file.resolve_export(db, name);
    if definitions.is_empty() {
        return Place::Undefined;
    }
    let mut builder = UnionBuilder::new(db);
    for definition in definitions {
        builder.add_in_place(binding_type(db, definition));
    }
    let definedness = Definedness::from_definite(file.export_is_bound(db, name));
    Place::defined(builder.build(), definedness)
}

fn end_of_file_place_cycle_initial<'db>(
    _db: &'db dyn Db,
    id: salsa::Id,
    _file: File,
    _name: Name<'db>,
) -> Place<'db> {
    Place::defined(Type::divergent(id), Definedness::AlwaysDefined)
}

fn end_of_file_place_cycle_recover<'db>(
    db: &'db dyn Db,
    cycle: &salsa::Cycle,
    previous: &Place<'db>,
    place: Place<'db>,
    _file: File,
    _name: Name<'db>,
) -> Place<'db> {
    place.cycle_normalized(db, *previous, cycle)
}

/// The union of the types of `name` at each call of `view`
/// ([`source_call_place()`]), or `None` when it reaches none of them.
///
/// The walk's coverage of the step gives its definedness. Each call's place
/// is definite exactly when the name is bound on every path to that call,
/// which is the fact the walk joins across the calls
/// (`SourceCallView::binds()`), so the two agree.
fn source_call_view_type<'db>(
    db: &'db dyn Db,
    view: &SourceCallView,
    name: Name<'db>,
) -> Option<Type<'db>> {
    let mut builder = UnionBuilder::new(db);
    let mut reached = false;
    for &rank in view.ranks() {
        if let Place::Defined { ty, .. } = source_call_place(db, view.file(), rank, name) {
            reached = true;
            builder.add_in_place(ty);
        }
    }
    reached.then(|| builder.build())
}

/// The type and definedness of `name` at load-time `source()` call `rank` of
/// `file`: the union of the types of the definitions that reach the call,
/// definite when the name is bound on every path to the call. `Undefined`
/// when no write reaches the call.
///
/// Keyed by the call rather than the reading use, so every read in the
/// sourced file, and every file the call view reaches, shares one result.
/// Reads [`File::binding_at_source_call()`], so it depends on the definitions
/// at the call, not on the sourcing file's semantic index.
///
/// Needs the same cycle recovery as [`end_of_file_place()`]: a definition
/// at the call can read the sourced file, whose read goes back through this
/// call, as in `main.R` `source("a.R"); x <- y; source("a.R")` with `a.R`
/// `y <- x`. The inference of `x <- y` reads `y` at the first call's view,
/// and the read of `x` in `a.R` reaches this query for the second call,
/// whose definition of `x` is that same `x <- y`.
#[salsa::tracked(
    returns(copy),
    cycle_initial = source_call_place_cycle_initial,
    cycle_fn = source_call_place_cycle_recover
)]
pub(crate) fn source_call_place<'db>(
    db: &'db dyn Db,
    file: File,
    rank: SourceRank,
    name: Name<'db>,
) -> Place<'db> {
    let Some(at_call) = file.binding_at_source_call(db, rank, name) else {
        return Place::Undefined;
    };
    let definedness = Definedness::from_definite(at_call.is_definite());
    // `binding_at_source_call()` keeps only the definitions that resolve.
    // When none does, which the resolver doesn't produce today, the empty
    // union would be `Never` and mark the code after the read unreachable.
    // Type it `Unknown`, as `bindings_type()` types bindings without
    // definitions.
    if at_call.definitions().is_empty() {
        return Place::defined(Type::Unknown, definedness);
    }
    let mut builder = UnionBuilder::new(db);
    for definition in at_call.definitions() {
        builder.add_in_place(binding_type(db, *definition));
    }
    Place::defined(builder.build(), definedness)
}

fn source_call_place_cycle_initial<'db>(
    _db: &'db dyn Db,
    id: salsa::Id,
    _file: File,
    _rank: SourceRank,
    _name: Name<'db>,
) -> Place<'db> {
    Place::defined(Type::divergent(id), Definedness::AlwaysDefined)
}

fn source_call_place_cycle_recover<'db>(
    db: &'db dyn Db,
    cycle: &salsa::Cycle,
    previous: &Place<'db>,
    place: Place<'db>,
    _file: File,
    _rank: SourceRank,
    _name: Name<'db>,
) -> Place<'db> {
    place.cycle_normalized(db, *previous, cycle)
}

/// The type of the definitions in `bindings`, with `source()` imports
/// followed into their target files. Bindings with no write reach this only
/// when they bind the name on every path ([`ValueStep::binds`]), and bind it
/// to an unknown value.
fn bindings_type<'db>(
    db: &'db dyn Db,
    file: File,
    scope: ScopeId,
    bindings: &Bindings,
) -> Type<'db> {
    if bindings.definitions().is_empty() {
        return Type::Unknown;
    }
    let mut builder = UnionBuilder::new(db);
    for def_id in bindings.definitions() {
        let definitions = file.resolve_definition(db, scope, *def_id);
        // An unresolved import must not contribute `Never` to the union.
        if definitions.is_empty() {
            builder.add_in_place(Type::Unknown);
        }
        for definition in definitions {
            builder.add_in_place(binding_type(db, definition));
        }
    }
    builder.build()
}

/// A `Never` right-hand side produces no binding. If a handler catches the
/// exit, the name keeps its previous value. Otherwise, a later use is
/// unreachable. Return `Unknown` because the reaching definitions do not
/// distinguish these cases.
fn binding_type<'db>(db: &'db dyn Db, definition: Definition<'db>) -> Type<'db> {
    match infer_definition_types(db, definition).binding() {
        Type::Never => Type::Unknown,
        binding => binding,
    }
}

#[cfg(test)]
mod tests {
    use oak_db::Name;
    use oak_db::OakDatabase;

    use super::PathFold;
    use crate::union::UnionBuilder;
    use crate::Type;

    #[test]
    fn cycle_placeholders_are_kept_without_skipping_the_frame() {
        let db = OakDatabase::new();
        let first = Type::divergent(salsa::Id::from_bits(1));
        let second = Type::divergent(salsa::Id::from_bits(2));
        let both = UnionBuilder::new(&db).add(first).add(second).build();
        for ty in [first, both] {
            let mut fold = PathFold {
                db: &db,
                name: Name::new(&db, "f"),
                top_level: None,
                types: UnionBuilder::new(&db),
            };
            assert!(!fold.add_callee(ty));
            assert_eq!(fold.types.build(), ty);
        }
    }
}
