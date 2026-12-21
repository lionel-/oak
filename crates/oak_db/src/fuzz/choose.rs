//! Random choices shared by the seed generator and the mutators.

use std::collections::BTreeMap;

use oak_semantic::effects::fuzz::EffectRecipe;
use oak_semantic::fuzz::Expr;
use oak_semantic::fuzz::LoopForm;
use oak_semantic::fuzz::Program;
use oak_semantic::fuzz::Replacement;
use oak_semantic::fuzz::Stmt;
use rand::rngs::StdRng;
use rand::RngExt;
use regex::RegexSet;

use crate::file_imports::CollationView;
use crate::fuzz::budgets::MAX_DEPENDS;
use crate::fuzz::budgets::MAX_FILES;
use crate::fuzz::generate::UNINSTALLED;
use crate::fuzz::scenario::Query;
use crate::fuzz::scenario::Site;
use crate::fuzz::spec::depends_owners;
use crate::fuzz::spec::DependsEdit;
use crate::fuzz::spec::FactsEdit;
use crate::fuzz::spec::FileId;
use crate::fuzz::spec::PackageId;
use crate::fuzz::spec::PackageKind;
use crate::fuzz::spec::PackageSpec;
use crate::fuzz::spec::WorkspaceSpec;
use crate::NamespaceVisibility;

/// Unifies [`StdRng`] and [`mutatis::Rng`] for shared query generation.
pub(super) trait Choose {
    /// `len` must be positive.
    fn index(&mut self, len: usize) -> usize;

    fn odds(&mut self, percent: u32) -> bool;
}

impl Choose for StdRng {
    fn index(&mut self, len: usize) -> usize {
        self.random_range(0..len)
    }

    fn odds(&mut self, percent: u32) -> bool {
        self.random_range(0..100u32) < percent
    }
}

impl Choose for mutatis::Rng {
    fn index(&mut self, len: usize) -> usize {
        self.gen_index(len).unwrap_or(0)
    }

    fn odds(&mut self, percent: u32) -> bool {
        self.index(100) < percent as usize
    }
}

pub(super) fn binding_name(index: usize) -> String {
    format!("val_{index}")
}

// == Value palette ==

const NUMBERS: [i32; 3] = [0, 1, 2];

/// Includes the empty string and both characters the renderer escapes.
const STRINGS: [&str; 4] = ["a", "b", "", "say \"hi\" \\ bye"];

const LOGICALS: [Option<bool>; 3] = [Some(true), Some(false), None];

/// The value scan folds `c()` and no other call, so it is the palette's only
/// callee.
const FOLD: &str = "c";

/// Qualifies some folds as `base::c()`. A bare `c()` resolves through the
/// file's imports, so `File::export_values()` drops its value, while the
/// qualified call needs no lookup and keeps it.
const FOLD_PACKAGE: &str = "base";

const QUALIFIED_FOLD_PERCENT: u32 = 40;

/// Percent of [`random_value()`]s that call a function whose declaration
/// looks an argument up by name, so the argument is one written name with
/// a lookup beside its ordinary read, or a string with only the lookup.
const ARGUMENT_LOOKUP_PERCENT: u32 = 10;

/// A constant or a `c()` fold of constants. Never reads a binding, so
/// swapping one for another changes values without changing names.
pub(super) fn random_constant(rng: &mut impl Choose) -> Expr {
    if !rng.odds(30) {
        return random_scalar(rng);
    }
    let args = (0..rng.index(4)).map(|_| random_scalar(rng)).collect();
    random_fold(rng, args)
}

/// Like [`random_constant()`], but can also read a generated binding,
/// directly or as a `c()` argument, so a value can flow from another file's
/// exports.
pub(super) fn random_value(rng: &mut impl Choose) -> Expr {
    if rng.odds(ARGUMENT_LOOKUP_PERCENT) {
        return random_argument_lookup(rng);
    }
    if rng.odds(15) {
        return random_read(rng);
    }
    if !rng.odds(20) {
        return random_constant(rng);
    }
    let args = (0..1 + rng.index(3))
        .map(|_| {
            if rng.odds(50) {
                random_read(rng)
            } else {
                random_scalar(rng)
            }
        })
        .collect();
    random_fold(rng, args)
}

/// `lapply(1, x)`, whose `FUN` reads `x` and looks up a function `x` when
/// the value is not one, or `do.call("x", list())`, which looks up `x`.
fn random_argument_lookup(rng: &mut impl Choose) -> Expr {
    let name = binding_name(rng.index(MAX_FILES));
    if rng.odds(50) {
        Expr::Apply {
            package: None,
            name: "lapply".to_string(),
            args: vec![random_scalar(rng), Expr::Ident(name)],
        }
    } else {
        Expr::Apply {
            package: None,
            name: "do.call".to_string(),
            args: vec![Expr::Str(name), Expr::Apply {
                package: None,
                name: "list".to_string(),
                args: Vec::new(),
            }],
        }
    }
}

fn random_fold(rng: &mut impl Choose, args: Vec<Expr>) -> Expr {
    Expr::Apply {
        package: rng
            .odds(QUALIFIED_FOLD_PERCENT)
            .then(|| FOLD_PACKAGE.to_string()),
        name: FOLD.to_string(),
        args,
    }
}

fn random_scalar(rng: &mut impl Choose) -> Expr {
    match rng.index(4) {
        0 => Expr::Num(NUMBERS[rng.index(NUMBERS.len())]),
        1 => Expr::Str(STRINGS[rng.index(STRINGS.len())].to_string()),
        2 => Expr::Logical(LOGICALS[rng.index(LOGICALS.len())]),
        _ => Expr::Null,
    }
}

fn random_read(rng: &mut impl Choose) -> Expr {
    Expr::Ident(binding_name(rng.index(MAX_FILES)))
}

/// A statement that gives `name` a value: a binding, a replacement write, or,
/// when `room` allows the extra level, an `if` binding it in both branches or
/// a loop rebinding it. Branches bind constants, so both often agree and the
/// join keeps a value. A loop folds `name`'s previous value into the new one,
/// so the definition reads itself and its type is a fixpoint.
pub(super) fn value_statement(rng: &mut impl Choose, name: &str, room: usize) -> Stmt {
    match rng.index(5) {
        0 => Stmt::Replace {
            target: name.to_string(),
            form: if rng.odds(50) {
                Replacement::Index
            } else {
                Replacement::Names
            },
            value: random_constant(rng),
        },
        1 if room >= 2 => Stmt::If {
            condition: random_condition(rng),
            then: vec![Stmt::bind(name, random_constant(rng))],
            otherwise: vec![Stmt::bind(name, random_constant(rng))],
        },
        2 if room >= 2 => {
            let form = if rng.odds(50) {
                LoopForm::For
            } else {
                LoopForm::While {
                    condition: random_condition(rng),
                }
            };
            let args = vec![Expr::Ident(name.to_string()), random_scalar(rng)];
            Stmt::Loop {
                form,
                body: vec![Stmt::bind(name, random_fold(rng, args))],
            }
        },
        _ => Stmt::bind(name, random_value(rng)),
    }
}

pub(super) fn random_condition(rng: &mut impl Choose) -> Expr {
    if rng.odds(50) {
        Expr::Logical(LOGICALS[rng.index(LOGICALS.len())])
    } else {
        random_read(rng)
    }
}

/// Replaces one constant of `stmt`, see [`constants_mut()`], with a different
/// one. Returns `false` when `stmt` holds none.
pub(super) fn change_value(rng: &mut impl Choose, stmt: &mut Stmt) -> bool {
    let mut constants = constants_mut(stmt);
    if constants.is_empty() {
        return false;
    }
    let constant = constants.swap_remove(rng.index(constants.len()));
    let mut replacement = random_constant(rng);
    if render_expr(&replacement) == render_expr(constant) {
        // Wrapping renders longer than the original, so it always differs.
        replacement = Expr::Apply {
            package: None,
            name: FOLD.to_string(),
            args: vec![replacement, Expr::Num(1)],
        };
    }
    *constant = replacement;
    true
}

pub(super) fn has_constant(stmt: &Stmt) -> bool {
    !constants_mut(&mut stmt.clone()).is_empty()
}

/// The value expressions of `stmt` that [`is_constant()`], excluding nested
/// blocks, which slots address separately. An `if` contributes its condition
/// and its branches' values, a loop its condition and its body's values.
fn constants_mut(stmt: &mut Stmt) -> Vec<&mut Expr> {
    let values: Vec<&mut Expr> = match stmt {
        Stmt::Bind { value, .. } | Stmt::Expr(value) | Stmt::Replace { value, .. } => vec![value],
        Stmt::Effect { recipe, .. } => match recipe {
            EffectRecipe::Assign { value, .. } | EffectRecipe::Rebind { value, .. } => {
                vec![value]
            },
            EffectRecipe::Source { .. } |
            EffectRecipe::Attach { .. } |
            EffectRecipe::Eval { .. } |
            EffectRecipe::Quote { .. } |
            EffectRecipe::QuoteHoles { .. } |
            EffectRecipe::Substitute { .. } => vec![],
        },
        Stmt::If {
            condition,
            then,
            otherwise,
        } => {
            let mut values = vec![condition];
            for branch in then.iter_mut().chain(otherwise.iter_mut()) {
                values.extend(constants_mut(branch));
            }
            values
        },
        Stmt::Loop { form, body } => {
            let mut values = match form {
                LoopForm::For => Vec::new(),
                LoopForm::While { condition } => vec![condition],
            };
            for stmt in body {
                values.extend(constants_mut(stmt));
            }
            values
        },
    };
    values
        .into_iter()
        .filter(|value| is_constant(value))
        .collect()
}

/// A literal or a `c()` fold of constants, reading no binding.
fn is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Num(_) | Expr::Null | Expr::Str(_) | Expr::Logical(_) => true,
        Expr::Apply {
            package,
            name,
            args,
        } => {
            name == FOLD &&
                package
                    .as_ref()
                    .is_none_or(|package| package == FOLD_PACKAGE) &&
                args.iter().all(is_constant)
        },
        Expr::Ident(_) | Expr::Function { .. } | Expr::Call { .. } | Expr::Hole(_) => false,
    }
}

fn render_expr(expr: &Expr) -> String {
    Program {
        statements: vec![Stmt::Expr(expr.clone())],
    }
    .render()
    .text
}

pub(super) const EXPORT_NAMES: usize = 3;

pub(super) fn export_name(index: usize) -> String {
    format!("exp_{index}")
}

/// Names that can create or break the link between a file binding and a declared export.
pub(super) fn name_vocabulary() -> Vec<String> {
    (0..EXPORT_NAMES)
        .map(export_name)
        .chain((0..MAX_FILES).map(binding_name))
        .collect()
}

/// A broad blocker plus narrower patterns that overlap the generated names.
pub(super) const EXPORT_PATTERNS: &[&str] = &["^[[:alpha:]]", "^exp_", "^val_"];

pub(super) fn random_facts_edit(rng: &mut impl Choose, spec: &WorkspaceSpec) -> FactsEdit {
    let targets: Vec<_> = spec.facts_targets().collect();
    if targets.is_empty() || rng.odds(20) {
        return FactsEdit::Jobs(rng.odds(50));
    }
    let target = targets[rng.index(targets.len())];
    facts_outcome(rng, spec, target)
}

/// Packages without a names request still receive coverage or a batch failure.
pub(super) fn facts_outcome(rng: &mut impl Choose, spec: &WorkspaceSpec, name: &str) -> FactsEdit {
    let package = name.to_string();
    if rng.odds(25) {
        return FactsEdit::Fail { package };
    }
    let patterns = spec
        .packages
        .iter()
        .find(|candidate| candidate.name == name && !candidate.export_patterns.is_empty());
    let export_names = if (name == "base" || patterns.is_some()) && rng.odds(75) {
        let mut names = patterns.map_or_else(Vec::new, |candidate| candidate.exports.clone());
        if rng.odds(75) {
            // Allow duplicate, unsorted results so the production setter
            // exercises its normalization path.
            let mut vocabulary = name_vocabulary();
            if let Some(candidate) = patterns {
                if let Ok(set) = RegexSet::new(&candidate.export_patterns) {
                    vocabulary.retain(|name| set.is_match(name));
                }
            }
            for _ in 0..if vocabulary.is_empty() {
                0
            } else {
                1 + rng.index(3)
            } {
                names.push(vocabulary[rng.index(vocabulary.len())].clone());
            }
        }
        Some(names)
    } else {
        None
    };
    FactsEdit::Ingest {
        package,
        export_names,
    }
}

/// Favors edits to attached and workspace packages so dependency changes are
/// more likely to affect visible names. Modeled packages are favored as
/// dependencies because they declare exports. Other eligible packages and
/// [`UNINSTALLED`] allow dependency chains, cycles, and unresolved names.
///
/// Returns `None` if [`depends_owners()`] yields no packages.
pub(super) fn random_depends_edit(
    rng: &mut impl Choose,
    installed: &[String],
    packages: &[PackageSpec],
    depends: &BTreeMap<String, Vec<String>>,
    attached: &[String],
) -> Option<DependsEdit> {
    let owners: Vec<&str> = depends_owners(installed, packages).collect();
    if owners.is_empty() {
        return None;
    }
    let is_workspace = |name: &str| {
        packages
            .iter()
            .any(|package| package.name == name && package.kind == PackageKind::Workspace)
    };
    let observed: Vec<&str> = owners
        .iter()
        .copied()
        .filter(|owner| attached.iter().any(|name| name == owner) || is_workspace(owner))
        .collect();
    let package = if !observed.is_empty() && rng.odds(60) {
        observed[rng.index(observed.len())]
    } else {
        owners[rng.index(owners.len())]
    };
    let current = depends.get(package);
    let edit = |names| DependsEdit {
        package: package.to_string(),
        depends: names,
    };

    // Workspace packages always have a `DESCRIPTION`, so absent and empty
    // entries both omit `Depends:`. Toggle the field's presence instead so
    // the rendered file changes.
    if rng.odds(20) {
        let workspace = is_workspace(package);
        let names = match current {
            Some(names) if !(workspace && names.is_empty()) => None,
            _ if workspace => Some(vec![UNINSTALLED.to_string()]),
            _ => Some(Vec::new()),
        };
        return Some(edit(names));
    }

    let modeled: Vec<&str> = packages
        .iter()
        .map(|candidate| candidate.name.as_str())
        .filter(|name| *name != package)
        .collect();
    let candidates: Vec<&str> = owners
        .iter()
        .copied()
        .filter(|name| *name != package)
        .chain([UNINSTALLED])
        .collect();
    let name = if !modeled.is_empty() && rng.odds(50) {
        modeled[rng.index(modeled.len())]
    } else {
        candidates[rng.index(candidates.len())]
    };
    let mut names = current.cloned().unwrap_or_default();
    match names.iter().position(|existing| existing == name) {
        Some(position) => {
            names.remove(position);
        },
        None if names.len() >= MAX_DEPENDS => {
            let slot = rng.index(names.len());
            names[slot] = name.to_string();
        },
        None => names.push(name.to_string()),
    }
    Some(edit(Some(names)))
}

/// Includes declared export names so queries can pass the export gate and
/// follow re-export chains.
pub(super) struct Shape {
    pub(super) files: usize,
    pub(super) packages: usize,
    exports: Vec<String>,
}

impl Shape {
    pub(super) fn of(spec: &WorkspaceSpec) -> Shape {
        let mut exports: Vec<String> = spec
            .packages
            .iter()
            .flat_map(|package| &package.exports)
            .chain(
                spec.facts
                    .packages
                    .values()
                    .filter_map(|facts| facts.export_names.as_ref())
                    .flatten(),
            )
            .cloned()
            .collect();
        exports.sort();
        exports.dedup();

        Shape {
            files: spec.files.len(),
            packages: spec.packages.len(),
            exports,
        }
    }

    /// Usually selects a declared export. Fixed-vocabulary draws also exercise
    /// rejection at the export gate.
    fn export(&self, rng: &mut impl Choose) -> String {
        if self.exports.is_empty() || rng.odds(20) {
            return export_name(rng.index(EXPORT_NAMES));
        }
        self.exports[rng.index(self.exports.len())].clone()
    }
}

/// Give every entry query a fresh database because Salsa's repeated key depends
/// on entry order.
pub(super) fn cold_entries(rng: &mut impl Choose, shape: &Shape, observed: FileId) -> Vec<Query> {
    vec![
        cycle_entry(rng, shape),
        aggregate_entry(rng),
        observing_query(rng, shape, observed),
        random_query(rng, shape),
    ]
}

/// Returns the file for queries known to demand that file's semantic index
/// directly. `None` does not mean the query cannot analyze it indirectly.
/// For example, `sourced_by()` reports importers, while load-context queries can
/// name a file without reading its program.
///
/// `programs` holds each file's program where the query runs, indexed by
/// [`FileId`]. A [`Query::LazyLookup`] or [`Query::LazySuppliers`] observes
/// its file only when that program has a lazy use of the name, since without
/// one it runs nothing.
pub(super) fn observed_file(query: &Query, programs: &[&Program]) -> Option<FileId> {
    match query {
        Query::LazyLookup(file, name) | Query::LazySuppliers(file, name) => {
            let program = programs.get(file.0)?;
            program.render().lazy_use(name).map(|_| *file)
        },
        Query::Diagnostics(file) |
        Query::Imports(file) |
        Query::ImportsAt(file, _) |
        Query::ResolveAt(file, _) |
        Query::SuppliersAt(file, _) |
        Query::VariableAt(file, _) |
        Query::ResolvedUsesOf(file, _) |
        Query::UsedPackages(file) |
        Query::VisibleNamesAt(file, _) |
        Query::SemanticIndex(file) |
        Query::Exports(file) |
        Query::ExportWrites(file) |
        Query::ExportValues(file) |
        Query::AttachedPackages(file) |
        Query::AttachedPackagesAnywhere(file) => Some(*file),
        Query::SourcedBy(_) |
        Query::InheritedLayers(..) |
        Query::SourcingEdges(_) |
        Query::CrossFileLayers(..) |
        Query::AllPackageDependencies |
        Query::PackageFetchDemand |
        Query::AllWorkspaceFileDependencies |
        Query::AllWorkspaceLoaderDependencies |
        Query::AllWorkspacePackageDependencies |
        Query::DefaultSearchPathPackages |
        Query::WorkspaceAnalysisLimit |
        Query::DeferredReloadGroups |
        Query::PrivateCallersByTarget |
        Query::PackageNames(..) |
        Query::PackageResolve(..) => None,
    }
}

/// Selects a direct observer of `file`, as recognized by [`observed_file()`]
/// once `Scenario::supply_lazy_uses()` gives a [`Query::LazyLookup`] or
/// [`Query::LazySuppliers`] its use.
pub(super) fn observing_query(rng: &mut impl Choose, shape: &Shape, file: FileId) -> Query {
    match rng.index(14) {
        0 => Query::Diagnostics(file),
        1 => Query::Imports(file),
        2 => Query::ImportsAt(file, random_site(rng)),
        3 => Query::ResolveAt(file, random_site(rng)),
        4 => Query::LazyLookup(file, random_name(rng, shape)),
        5 => Query::UsedPackages(file),
        6 => Query::SemanticIndex(file),
        7 => Query::VisibleNamesAt(file, random_site(rng)),
        8 => Query::SuppliersAt(file, random_site(rng)),
        9 => Query::LazySuppliers(file, random_name(rng, shape)),
        10 => Query::VariableAt(file, random_site(rng)),
        11 => Query::ResolvedUsesOf(file, random_name(rng, shape)),
        12 => Query::ExportValues(file),
        _ => Query::Exports(file),
    }
}

pub(super) fn random_query(rng: &mut impl Choose, shape: &Shape) -> Query {
    match rng.index(3) {
        0 => production_entry(rng, shape),
        1 => aggregate_entry(rng),
        _ => cycle_entry(rng, shape),
    }
}

/// Enter each file-keyed `cycle_result` query directly, plus
/// `File::sourcing_edges()`, which `inherited_layers()` reads below its
/// handler, and a direct `Package::resolve()` entry when the workspace models
/// any package.
fn cycle_entry(rng: &mut impl Choose, shape: &Shape) -> Query {
    let file = random_file(rng, shape.files);
    let view = random_view(rng);
    let options = if shape.packages > 0 { 10 } else { 9 };
    match rng.index(options) {
        0 => Query::SemanticIndex(file),
        1 => Query::Exports(file),
        2 => Query::AttachedPackages(file),
        3 => Query::AttachedPackagesAnywhere(file),
        4 => Query::InheritedLayers(file, view),
        5 => Query::CrossFileLayers(file, view),
        6 => Query::ExportWrites(file),
        7 => Query::ExportValues(file),
        8 => Query::SourcingEdges(file),
        _ => random_package_resolve(rng, shape),
    }
}

fn random_package_resolve(rng: &mut impl Choose, shape: &Shape) -> Query {
    let id = PackageId(rng.index(shape.packages));
    let name = shape.export(rng);
    Query::PackageResolve(id, name, random_visibility(rng))
}

fn random_visibility(rng: &mut impl Choose) -> NamespaceVisibility {
    if rng.odds(50) {
        NamespaceVisibility::Exported
    } else {
        NamespaceVisibility::Internal
    }
}

/// Run aggregates first to exercise their cold-entry cycle behavior.
fn aggregate_entry(rng: &mut impl Choose) -> Query {
    match rng.index(9) {
        0 => Query::AllPackageDependencies,
        1 => Query::AllWorkspaceFileDependencies,
        2 => Query::AllWorkspaceLoaderDependencies,
        3 => Query::AllWorkspacePackageDependencies,
        4 => Query::PackageFetchDemand,
        5 => Query::WorkspaceAnalysisLimit,
        6 => Query::DeferredReloadGroups,
        7 => Query::PrivateCallersByTarget,
        _ => Query::DefaultSearchPathPackages,
    }
}

fn production_entry(rng: &mut impl Choose, shape: &Shape) -> Query {
    let file = random_file(rng, shape.files);
    let options = if shape.packages > 0 { 13 } else { 12 };
    match rng.index(options) {
        0 => Query::Diagnostics(file),
        1 => Query::Imports(file),
        2 => Query::ImportsAt(file, random_site(rng)),
        3 => Query::ResolveAt(file, random_site(rng)),
        4 => Query::LazyLookup(file, random_name(rng, shape)),
        5 => Query::UsedPackages(file),
        6 => Query::SourcedBy(file),
        7 => Query::VisibleNamesAt(file, random_site(rng)),
        8 => Query::SuppliersAt(file, random_site(rng)),
        9 => Query::LazySuppliers(file, random_name(rng, shape)),
        10 => Query::VariableAt(file, random_site(rng)),
        11 => Query::ResolvedUsesOf(file, random_name(rng, shape)),
        _ => Query::PackageNames(PackageId(rng.index(shape.packages)), random_visibility(rng)),
    }
}

fn random_file(rng: &mut impl Choose, files: usize) -> FileId {
    FileId(rng.index(files))
}

fn random_site(rng: &mut impl Choose) -> Site {
    match rng.index(3) {
        0 => Site::FirstCall,
        1 => Site::LastIdentifier,
        _ => Site::Eof,
    }
}

fn random_view(rng: &mut impl Choose) -> CollationView {
    if rng.odds(50) {
        CollationView::Eager
    } else {
        CollationView::Deferred
    }
}

/// Include `source` to query the shadowed-call case, and an export name so a
/// file that attaches a modeled package can resolve through its re-exports.
fn random_name(rng: &mut impl Choose, shape: &Shape) -> String {
    if rng.odds(20) {
        return "source".to_string();
    }
    if rng.odds(30) {
        return shape.export(rng);
    }
    binding_name(rng.index(shape.files))
}
