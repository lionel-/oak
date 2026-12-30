//! The sites an editor asks about at a name: the bindings it goes to, its
//! references and the group a rename edits. [`SemanticModel`] exposes each
//! question as a method.
//!
//! Each question reads the lookups at the cursor differently and has its own
//! result type, so an answer to one can't stand in for another. In
//! `t <- 5; lapply(xs, t)`, the argument goes to base `t()`, but it is a
//! reference to both bindings, and renaming either one must account for the
//! other.
//!
//! These are request-time searches. Inference must not call them: they read
//! navigation sites, which can differ from the declarations that supply types.
//!
//! [`SemanticModel`]: crate::SemanticModel

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;

use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::string::may_spell;
use oak_db::all_used_files;
use oak_db::navigation_targets;
use oak_db::workspace_files;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::FunctionId;
use oak_db::Identifier;
use oak_db::MemberKind;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::NoSite;
use oak_db::Package;
use oak_db::Resolution;
use oak_db::RootKind;
use oak_index::semantic_index::DefinitionKind;
use oak_index::signature::is_uncertain_name;
use oak_index::signature::supplied_name;
use oak_index::ScopeId;

use crate::CallLookup;
use crate::ResolvedCursor;
use crate::ResolvedVariable;
use crate::Resolver;

/// A written name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameSite {
    pub file: File,
    pub range: TextRange,
}

/// The bindings to show for the name at a cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionTargets<'db> {
    /// Each definition appears once, in the order first encountered while
    /// tracing replacement writes back to the bindings they modify.
    pub definitions: Vec<Definition<'db>>,
}

/// The references to the name at a cursor, unsorted and possibly with
/// duplicates. An installed file can hold some of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum References<'db> {
    /// The name is a variable or a qualified name with a definition site.
    Bound {
        /// Bare uses that may read one of `definitions`, including the roots
        /// of replacement writes such as `x` in `x$a <- 1`. Qualified uses
        /// match by name and the package that owns a file-scope definition.
        ///
        /// For a workspace parameter, `uses` also includes argument names in
        /// workspace calls that may select it, directly or through one wrapper
        /// that forwards `...`. For example, `w` in `h(w = 10)` can refer to
        /// the parameter `width`.
        ///
        /// A name counts for each function the call may run. If the match
        /// depends on an unknown `...`, Oak checks only necessary conditions.
        /// It doesn't establish that any expansion produces the match.
        uses: Vec<NameSite>,
        /// The bindings of the name at the cursor. Never a replacement write.
        /// Empty when lookup finds no binding, and then so is `uses`.
        definitions: Vec<Definition<'db>>,
    },
    /// A member matches the same name after the same operator. A qualified
    /// name without a definition site matches both `::` and `:::` with the
    /// same package and name, provided the package resolves to the same copy
    /// or fails to resolve at both sites.
    SameSpelling { sites: Vec<NameSite> },
}

/// A variable whose lookup at the cursor passes the rename checks, including
/// the checks on bindings behind replacement writes. [`RenameCursor::expand()`]
/// can still find a conflict at another use.
pub struct RenameCursor<'db> {
    db: &'db dyn Db,
    file: File,
    variable: ResolvedVariable<'db>,
    origins: Vec<Definition<'db>>,
    replacements: Vec<Definition<'db>>,
}

/// The linked uses and definitions that must be renamed together. For a
/// parameter, the editor also checks its callers for argument names to edit.
/// Only a search that finishes without a [`RenameConflict`] creates a group.
#[derive(Debug)]
pub struct RenameGroup<'db> {
    name: Name<'db>,
    uses: Vec<NameSite>,
    definitions: Vec<Definition<'db>>,
    parameter: Option<Definition<'db>>,
}

/// Why the sites linked to a name can't all be renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenameConflict<'db> {
    pub name: Name<'db>,
    pub reason: ConflictReason<'db>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictReason<'db> {
    /// A linked use may read a supplier without a definition site.
    SupplierWithoutSite(NoSite<'db>),
    /// A linked argument is also looked up as a function, and that lookup
    /// reaches no definition site. A new name could select a different
    /// function.
    FunctionWithoutSite,
    /// The function lookup of a linked use skips this non-function write. A
    /// rename that leaves it behind could change which function is selected.
    SkippedWrite(Definition<'db>),
    /// This linked definition is in an installed package.
    InstalledDefinition(Definition<'db>),
    /// `other` is linked to `parameter` but belongs to another scope.
    ParameterInAnotherScope {
        parameter: Definition<'db>,
        other: Definition<'db>,
    },
    /// The search finds no binding other than replacement writes, or no
    /// site to rename.
    NoBinding,
}

pub(crate) fn definition_targets<'db>(
    db: &'db dyn Db,
    file: File,
    offset: TextSize,
) -> DefinitionTargets<'db> {
    let definitions = match Identifier::classify(db, file, offset) {
        Some(Identifier::Variable { range, .. }) => Resolver::new(db)
            .resolve_at(file, range.start())
            .into_definitions(),
        Some(Identifier::NamespaceAccess {
            package,
            name,
            visibility,
            ..
        }) => file
            .resolve_qualified_name(db, package, name, visibility)
            .1
            .sites(db)
            .definitions()
            .to_vec(),
        Some(Identifier::Member { .. }) | None => Vec::new(),
    };
    DefinitionTargets {
        definitions: navigation_targets(db, definitions).origins,
    }
}

pub(crate) fn references<'db>(
    db: &'db dyn Db,
    file: File,
    offset: TextSize,
) -> Option<References<'db>> {
    Some(match Identifier::classify(db, file, offset)? {
        Identifier::Variable { name, range } => {
            let cursor = Resolver::new(db).resolve_at(file, range.start());
            definition_references(db, file, name, &cursor.linked().definitions, Some(&cursor))
        },
        Identifier::Member { name, kind, .. } => {
            member_references(db, file, name.text(db).as_str(), kind)
        },
        Identifier::NamespaceAccess {
            package,
            name,
            visibility,
            ..
        } => namespace_references(db, file, package, name, visibility),
    })
}

pub(crate) fn rename_cursor<'db>(
    db: &'db dyn Db,
    file: File,
    offset: TextSize,
) -> Result<Option<RenameCursor<'db>>, RenameConflict<'db>> {
    let Some(variable) = Resolver::new(db).resolve_variable_at(file, offset) else {
        return Ok(None);
    };
    let name = variable.name;
    // Every lookup that applies at the cursor takes part, as in the
    // argument of `t <- 5; lapply(xs, t)`, which reads `t <- 5` and looks
    // up base `t()`.
    let resolution = variable.cursor.linked();
    check_use(name, resolution)?;
    let trace = navigation_targets(db, resolution.definitions.iter().copied());
    check_definitions(db, name, &trace.origins)?;
    check_definitions(db, name, &trace.replacements)?;
    Ok(Some(RenameCursor {
        db,
        file,
        variable,
        origins: trace.origins,
        replacements: trace.replacements,
    }))
}

impl<'db> RenameCursor<'db> {
    pub fn name(&self) -> Name<'db> {
        self.variable.name
    }

    /// The range of the name at the cursor.
    pub fn range(&self) -> TextRange {
        self.variable.range
    }

    /// The bindings the cursor may read. Never a replacement write.
    pub fn definitions(&self) -> &[Definition<'db>] {
        &self.origins
    }

    /// Follow the uses linked to the cursor, through the whole workspace if a
    /// file-scope binding is among them. Stops at the first conflict.
    pub fn expand(self) -> Result<RenameGroup<'db>, RenameConflict<'db>> {
        let Self {
            db,
            file,
            variable:
                ResolvedVariable {
                    name,
                    range,
                    cursor,
                },
            origins,
            replacements,
        } = self;
        let no_binding = RenameConflict {
            name,
            reason: ConflictReason::NoBinding,
        };
        let mut targets = replacements;
        targets.extend(origins);
        // A replacement root links its write as well as the definitions it
        // reads. Start with both, even if the root reads no binding.
        if let Some(write) = file.replacement_rooted_at(db, name, range) {
            check_definitions(db, name, &[write])?;
            targets.push(write);
        }
        if targets.is_empty() {
            return Err(no_binding);
        }
        let uses = linked_uses(db, file, name, &mut targets, &cursor)?;
        let parameter = parameter_of(db, name, &targets)?;
        // A replacement may acquire an origin only through a later use.
        if targets.iter().all(|&target| is_replacement(db, target)) {
            return Err(no_binding);
        }
        // A replacement's name is its root, which the uses already list.
        let mut definitions = targets;
        definitions
            .retain(|&target| !is_replacement(db, target) && target.name_range(db).is_some());
        if uses.is_empty() && definitions.is_empty() {
            return Err(no_binding);
        }
        Ok(RenameGroup {
            name,
            uses,
            definitions,
            parameter,
        })
    }
}

impl<'db> RenameGroup<'db> {
    /// The name shared by the linked uses and definitions.
    pub fn name(&self) -> Name<'db> {
        self.name
    }

    /// The linked uses, including the roots of replacement writes. Unsorted
    /// and possibly with duplicates.
    pub fn uses(&self) -> &[NameSite] {
        &self.uses
    }

    /// The linked bindings with a name range, excluding replacement writes.
    /// A binding can have a computed name that can't be edited in place
    /// (see [`Definition::has_computed_name()`]).
    ///
    /// A definition's range can also appear in [`Self::uses()`]. In
    /// `nm <- "nm"; if (flag) assign(nm, 1); nm`, the final read links
    /// both bindings, and the argument of `assign()` reads the first
    /// binding while supplying the name of the second.
    pub fn definitions(&self) -> &[Definition<'db>] {
        &self.definitions
    }

    /// The parameter among the linked definitions, wherever the cursor is.
    /// Its callers can supply it by name.
    pub fn parameter(&self) -> Option<Definition<'db>> {
        self.parameter
    }
}

/// Check only the cursor or a use that has joined the rename group.
fn check_use<'db>(
    name: Name<'db>,
    resolution: &Resolution<'db>,
) -> Result<(), RenameConflict<'db>> {
    let reason = if let Some(reason) = resolution.without_site {
        ConflictReason::SupplierWithoutSite(reason)
    } else if resolution.function_without_site {
        ConflictReason::FunctionWithoutSite
    } else if let Some(write) = resolution.masking_write {
        ConflictReason::SkippedWrite(write)
    } else {
        return Ok(());
    };
    Err(RenameConflict { name, reason })
}

fn check_definitions<'db>(
    db: &'db dyn Db,
    name: Name<'db>,
    definitions: &[Definition<'db>],
) -> Result<(), RenameConflict<'db>> {
    match definitions
        .iter()
        .find(|definition| is_library_file(db, definition.file(db)))
    {
        Some(&definition) => Err(RenameConflict {
            name,
            reason: ConflictReason::InstalledDefinition(definition),
        }),
        None => Ok(()),
    }
}

/// Check all linked definitions together. A use can link two scopes and
/// a different use can link one of those bindings to a parameter. Neither
/// use alone would reveal that the rename crosses the parameter's scope.
///
/// Returns the linked parameter, if there is one.
fn parameter_of<'db>(
    db: &'db dyn Db,
    name: Name<'db>,
    definitions: &[Definition<'db>],
) -> Result<Option<Definition<'db>>, RenameConflict<'db>> {
    let Some(&parameter) = definitions
        .iter()
        .find(|definition| matches!(definition.kind(db), DefinitionKind::Parameter(_)))
    else {
        return Ok(None);
    };
    let owner = (parameter.file(db), parameter.scope(db));
    match definitions
        .iter()
        .find(|definition| (definition.file(db), definition.scope(db)) != owner)
    {
        Some(&other) => Err(RenameConflict {
            name,
            reason: ConflictReason::ParameterInAnotherScope { parameter, other },
        }),
        None => Ok(Some(parameter)),
    }
}

/// Whether `file` belongs to an installed (library) package root.
fn is_library_file(db: &dyn Db, file: File) -> bool {
    file.root(db)
        .is_some_and(|root| root.kind(db) == RootKind::Library)
}

/// Bare references must share a definition with the cursor. Unlike rename,
/// the search doesn't follow other definitions those uses may read.
fn definition_references<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: &[Definition<'db>],
    cursor: Option<&ResolvedCursor<'db>>,
) -> References<'db> {
    let definitions = navigation_targets(db, target_defs.iter().copied()).origins;
    let mut uses = Vec::new();
    if !definitions.is_empty() {
        uses = reaching_uses(db, file, name, &definitions, cursor);
        if !is_locally_scoped(db, &definitions) {
            let packages = target_packages(db, &definitions);
            collect_package_qualified_uses(db, file, packages, name, &mut uses);
        }
        // A parameter is local, but its callers can be in any workspace file.
        uses.extend(caller_argument_names(db, &definitions));
    }
    References::Bound { uses, definitions }
}

/// Argument names in workspace calls that may select a parameter among
/// `definitions`. See [`CallMatches::possible_names()`].
///
/// [`CallMatches::possible_names()`]: crate::CallMatches::possible_names
fn caller_argument_names<'db>(db: &'db dyn Db, definitions: &[Definition<'db>]) -> Vec<NameSite> {
    let parameters = searched_parameters(db, definitions);
    if parameters.is_empty() {
        return Vec::new();
    }
    let names: Vec<&str> = parameters
        .iter()
        .map(|(function, slot)| function.signature(db).formals()[*slot].name())
        .collect();
    argument_names_selecting(db, &parameters, |call| may_name(call, &names))
}

/// Workspace parameters to search for, each identified by its function and
/// its index in the signature. R doesn't match `...` by name. Oak also skips
/// parameters whose names it can't read reliably.
fn searched_parameters<'db>(
    db: &'db dyn Db,
    definitions: &[Definition<'db>],
) -> Vec<(FunctionId<'db>, usize)> {
    definitions
        .iter()
        .filter(|definition| matches!(definition.kind(db), DefinitionKind::Parameter(_)))
        .filter(|definition| workspace_files(db).contains(&definition.file(db)))
        .filter_map(|definition| {
            let name = definition.name(db).text(db).as_str();
            if name == "..." || is_uncertain_name(name) {
                return None;
            }
            let function = definition.file(db).function(db, definition.scope(db))?;
            Some((function, function.signature(db).position(name)?))
        })
        .collect()
}

/// Argument names in workspace calls that may select one of `parameters`.
/// `keep` can rule out a call before Oak looks up its head.
fn argument_names_selecting<'db>(
    db: &'db dyn Db,
    parameters: &[(FunctionId<'db>, usize)],
    keep: impl Fn(&RCall) -> bool,
) -> Vec<NameSite> {
    let lookup = CallLookup::new(db);
    let mut names = Vec::new();
    for &file in workspace_files(db) {
        for (scope, call) in file.analyzed_calls(db, &keep) {
            let answer = lookup.resolve(scope, &call);
            let Some(arguments) = answer.arguments() else {
                continue;
            };
            // One name can reach the parameter directly and at many sites.
            let selecting: BTreeSet<usize> = answer
                .possible_names(parameters)
                .into_iter()
                .map(|name| name.argument)
                .collect();
            names.extend(selecting.into_iter().filter_map(|argument| {
                let name = arguments.syntax(argument)?.name_clause()?.name().ok()?;
                Some(NameSite {
                    file,
                    range: name.syntax().text_trimmed_range(),
                })
            }));
        }
    }
    names
}

/// A call can name a parameter only with its full name or a prefix.
/// Decode names as the matcher does, so `"\x77"` counts as a prefix of
/// `width`.
fn may_name(call: &RCall, names: &[&str]) -> bool {
    let Ok(arguments) = call.arguments() else {
        return false;
    };
    arguments
        .items()
        .iter()
        .filter_map(|argument| argument.ok()?.name_clause()?.name().ok())
        .any(|written| {
            let written = supplied_name(&written);
            names.iter().any(|name| name.starts_with(&written))
        })
}

fn is_replacement(db: &dyn Db, def: Definition<'_>) -> bool {
    matches!(def.kind(db), DefinitionKind::Replacement { .. })
}

/// The uses of `name` that may resolve to one of `target_defs`, both traced
/// through replacement writes.
fn reaching_uses<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: &[Definition<'db>],
    cursor: Option<&ResolvedCursor<'db>>,
) -> Vec<NameSite> {
    let targets: HashSet<Definition<'db>> = target_defs.iter().copied().collect();
    let mut results = Vec::new();

    let resolver = Resolver::new(db);
    let cursor_package = file.package(db);
    for file in reference_files(db, file, name, target_defs) {
        // Resolving uses can trigger type inference in the installed
        // package, even though the editor discards these references.
        if is_library_file(db, file) && file.package(db) != cursor_package {
            continue;
        }
        for resolved in resolver.resolve_uses_of(file, name, cursor) {
            let origins = navigation_targets(db, resolved.resolution.definitions).origins;
            if origins.iter().any(|origin| targets.contains(origin)) {
                results.push(NameSite {
                    file,
                    range: resolved.range,
                });
            }
        }
    }

    results
}

/// Follow workspace uses of `name` until none adds a definition to
/// `target_defs`. An installed definition prevents the rename. Installed
/// uses neither link definitions nor contribute edits.
///
/// A replacement write's root use links the write itself with the
/// definitions the root resolves to. Uses resolve without tracing
/// replacements, so in `x <- 1; x$a <- 2; x$b <- 3` the root of `x$b`
/// resolves to the write `x$a`, whose own root links it to `x <- 1`.
///
/// A qualified use `p::x` is linked like a bare use, through what
/// [`Package::resolve()`] returns for `x` in `p`. After
/// `if (c) x <- 1 else x <- 2` in `p`, it links both bindings. A package is
/// considered once it is one of the [`target_packages()`], and links only
/// when some `p::x` or `p:::x` site selects it: without one, the two
/// bindings stay apart unless a bare use links them. A file-scope
/// write `x$a <- 2` in `p` joins the targets through its root, but a later
/// `x <- 10` in `p` is what `p::x` names, so `p::x` doesn't link the write
/// unless `x <- 10` is a target too.
///
/// Each use and each package is resolved once. A use that meets no target
/// yet is kept for later rounds, since a later use may add one of its
/// definitions. A search confined to the cursor file expands to the
/// workspace if a file-scope definition joins the targets.
fn linked_uses<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: &mut Vec<Definition<'db>>,
    cursor: &ResolvedCursor<'db>,
) -> Result<Vec<NameSite>, RenameConflict<'db>> {
    let resolver = Resolver::new(db);
    let mut targets: HashSet<Definition<'db>> = target_defs.iter().copied().collect();
    let mut searched_files: HashSet<File> = HashSet::new();
    let mut searched_packages: HashSet<Package> = HashSet::new();
    let mut searched_targets = 0;
    let mut unmatched: Vec<(LinkedSite, Resolution<'db>)> = Vec::new();
    let mut matched = Vec::new();
    let mut qualified_files = Vec::new();
    let text = name.text(db).as_str();
    let mut locally_scoped = is_locally_scoped(db, target_defs);
    let mut candidate_files = if locally_scoped {
        std::slice::from_ref(&file).iter()
    } else {
        workspace_files(db).iter()
    };

    loop {
        for &candidate_file in &mut candidate_files {
            if !searched_files.insert(candidate_file) {
                continue;
            }
            let source = candidate_file.source_text(db);
            if source.contains(text) {
                qualified_files.push(candidate_file);
            } else if !locally_scoped && !may_spell(source, text) {
                continue;
            }
            for resolved in resolver.resolve_uses_of(candidate_file, name, Some(cursor)) {
                let site = NameSite {
                    file: candidate_file,
                    range: resolved.range,
                };
                let mut linked = resolved.resolution;
                linked.definitions.extend(resolved.replacement);
                unmatched.push((LinkedSite::Use(site), linked));
            }
        }

        for package in target_packages(db, &target_defs[searched_targets..]) {
            if !searched_packages.insert(package) {
                continue;
            }
            let sites = package_qualified_uses(db, &qualified_files, package, name);
            if sites.is_empty() {
                continue;
            }
            let linked = package.resolve(db, name, NamespaceVisibility::Internal);
            unmatched.push((LinkedSite::Qualified(sites), Resolution {
                definitions: linked,
                ..Resolution::default()
            }));
        }
        searched_targets = target_defs.len();

        let mut added = false;
        let mut pending = Vec::new();
        for (site, linked) in unmatched.drain(..) {
            if !linked.definitions.iter().any(|def| targets.contains(def)) {
                pending.push((site, linked));
                continue;
            }
            check_use(name, &linked)?;
            check_definitions(db, name, &linked.definitions)?;
            for def in linked.definitions {
                if targets.insert(def) {
                    target_defs.push(def);
                    added = true;
                }
            }
            match site {
                LinkedSite::Use(site) => matched.push(site),
                LinkedSite::Qualified(sites) => matched.extend(sites),
            }
        }
        unmatched = pending;
        if !added {
            break;
        }

        if locally_scoped && !is_locally_scoped(db, target_defs) {
            locally_scoped = false;
            candidate_files = workspace_files(db).iter();
        }
    }

    Ok(matched)
}

/// A site that links the definitions it may resolve to in [`linked_uses()`].
enum LinkedSite {
    Use(NameSite),
    /// The `p::name` and `p:::name` sites that select one package. Never
    /// empty.
    Qualified(Vec<NameSite>),
}

/// The `package::name` and `package:::name` sites in `files` whose file
/// resolves `package` to this copy.
fn package_qualified_uses<'db>(
    db: &'db dyn Db,
    files: &[File],
    package: Package,
    name: Name<'db>,
) -> Vec<NameSite> {
    let mut sites = Vec::new();
    collect_namespace_uses(
        db,
        files,
        package.name(db).as_str(),
        name.text(db).as_str(),
        &[Some(package)],
        &mut sites,
    );
    sites
}

fn is_locally_scoped(db: &dyn Db, target_defs: &[Definition<'_>]) -> bool {
    let file_scope = ScopeId::from(0);
    target_defs.iter().all(|d| d.scope(db) != file_scope)
}

fn reference_files<'db>(
    db: &'db dyn Db,
    file: File,
    name: Name<'db>,
    target_defs: &[Definition<'db>],
) -> Vec<File> {
    if is_locally_scoped(db, target_defs) {
        vec![file]
    } else {
        let text = name.text(db).as_str();
        // String call heads and function-name arguments can spell the name
        // with escapes. Resolution decides whether a use reaches a target.
        matching_files(db, file, |source| may_spell(source, text))
    }
}

/// The packages whose `pkg::name` names the binding of `target_defs`: those
/// owning a file-scope definition among them.
///
/// Only file-scope definitions bind the package-level name. A local binding
/// can join the targets through a shared use, as when the root of
/// `local({ if (flag) x <- 1; x$a <- 2 })` in package `p` may read `q`'s
/// imported `x`, but that doesn't make `p::x` the same symbol.
fn target_packages<'db>(db: &'db dyn Db, target_defs: &[Definition<'db>]) -> Vec<Package> {
    let file_scope = ScopeId::from(0);
    target_defs
        .iter()
        .filter(|def| def.scope(db) == file_scope)
        .filter_map(|def| def.file(db).package(db))
        .collect()
}

/// Add `pkg::name` / `pkg:::name` sites for these package-level bindings.
///
/// Bare `name` and `pkg::name` are the same symbol when `name` is defined in
/// package `pkg`, so a reference search from the bare name should surface the
/// qualified sites too. We scan structurally. The `pkg::` text alone doesn't
/// confirm the symbol: each site's file resolves `pkg` in its own
/// environment, and the site counts only when that selects one of
/// `packages`.
///
/// The packages can include several installed copies of one package, e.g.
/// when a helper sourced from two environments resolves a bare name in each.
/// A qualified site that selects any of these copies is a reference.
///
/// The reverse direction (cursor on `pkg::name` also finding bare `name`) runs
/// through [`namespace_references`], which resolves `name` in `pkg` and
/// hands the definitions to `definition_references`.
fn collect_package_qualified_uses<'db>(
    db: &'db dyn Db,
    cursor_file: File,
    packages: impl IntoIterator<Item = Package>,
    name: Name<'db>,
    results: &mut Vec<NameSite>,
) {
    let mut copies: BTreeMap<&str, Vec<Option<Package>>> = BTreeMap::new();
    for package in packages {
        let copies = copies.entry(package.name(db).as_str()).or_default();
        if !copies.contains(&Some(package)) {
            copies.push(Some(package));
        }
    }
    if copies.is_empty() {
        return;
    }
    let name = name.text(db).as_str();
    let files = all_matching_files(db, cursor_file, name);
    for (package, targets) in copies {
        collect_namespace_uses(db, &files, package, name, &targets, results);
    }
}

/// Collect `package::name` and `package:::name` sites whose
/// [`File::environment()`] resolves `package` to one of `targets`. The same
/// name can select different installed copies in different files. A `None`
/// target keeps sites where lookup also fails.
fn collect_namespace_uses(
    db: &dyn Db,
    files: &[File],
    package: &str,
    name: &str,
    targets: &[Option<Package>],
    results: &mut Vec<NameSite>,
) {
    for &file in files {
        let ranges = file.namespace_uses_of(db, package, name);
        if ranges.is_empty() {
            continue;
        }
        if !targets.contains(&file.package_by_name(db, package)) {
            continue;
        }
        results.extend(ranges.into_iter().map(|range| NameSite { file, range }));
    }
}

fn member_references<'db>(
    db: &'db dyn Db,
    file: File,
    name: &str,
    kind: MemberKind,
) -> References<'db> {
    let mut sites = Vec::new();
    for file in all_matching_files(db, file, name) {
        for range in file.member_uses_of(db, name, kind) {
            sites.push(NameSite { file, range });
        }
    }
    References::SameSpelling { sites }
}

/// References for a `pkg::name` cursor.
///
/// For a known `pkg` (a workspace or installed package in the db), reference
/// searches include unexported bindings for both `::` and `:::`. `Internal`
/// visibility finds those bindings but does not follow `importFrom()`. If
/// internal lookup finds no definition, only `::` falls back to `Exported`
/// to reach re-exports. R's `:::` cannot reach names that `pkg` only imports.
///
/// `pkg` resolves in `primary`'s environment, as `::` does at runtime.
///
/// If lookup finds no package or no definition of `name`, match qualified
/// uses by text. Keep only sites that resolve `pkg` to the same copy as
/// `primary`, or that also fail to resolve `pkg`.
fn namespace_references<'db>(
    db: &'db dyn Db,
    primary: File,
    package: Name<'db>,
    name: Name<'db>,
    visibility: NamespaceVisibility,
) -> References<'db> {
    let package = package.text(db).as_str();
    let target = primary.package_by_name(db, package);

    if let Some(target) = target {
        let mut defs = target.resolve(db, name, NamespaceVisibility::Internal);
        if defs.is_empty() && visibility == NamespaceVisibility::Exported {
            defs = target.resolve(db, name, NamespaceVisibility::Exported);
        }
        // If a replacement has no non-replacement definition, as in
        // `foo$a <- 1` with no other binding of `foo`, match qualified uses
        // by text.
        let defs = navigation_targets(db, defs).origins;
        if !defs.is_empty() {
            return definition_references(db, primary, name, &defs, None);
        }
    }

    let mut sites = Vec::new();
    let name = name.text(db).as_str();
    let files = all_matching_files(db, primary, name);
    collect_namespace_uses(db, &files, package, name, &[target], &mut sites);
    References::SameSpelling { sites }
}

fn all_matching_files(db: &dyn Db, cursor_file: File, text: &str) -> Vec<File> {
    matching_files(db, cursor_file, |source| source.contains(text))
}

/// Searches the workspace, its dependencies, and `cursor_file`'s package.
///
/// The cursor package may not be a workspace dependency, but references within
/// it must still be found.
fn matching_files(db: &dyn Db, cursor_file: File, matches: impl Fn(&str) -> bool) -> Vec<File> {
    let cursor_package_files = cursor_file
        .package(db)
        .into_iter()
        .flat_map(|package| package.files(db).iter().chain(package.scripts(db)));

    let mut seen = HashSet::new();
    all_used_files(db)
        .iter()
        .chain(cursor_package_files)
        .filter(|&&file| seen.insert(file) && matches(file.source_text(db)))
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use aether_path::FilePath;
    use oak_core::string::may_spell;
    use oak_db::OakDatabase;
    use oak_scan::DbScan;
    use url::Url;

    use super::all_matching_files;
    use super::argument_names_selecting;
    use super::caller_argument_names;
    use super::searched_parameters;

    #[test]
    fn filtered_and_full_searches_find_the_same_caller_argument_names() {
        let calls = [
            "h(width = 1); h(w = 1); h(1); h(we = 1); h(weight = 1, w = 2); h(size = 1)",
            r#"h("\x77idth" = 1); h('w' = 1); h(`wid` = 1); h(`\x77idth` = 1); h("" = 1)"#,
            "h(width = , 1); h(width = 1, w = 2); h(width = 1, ...); h(w = 1, ...); h(widths = 1)",
            "1 |> h(width = _); 1 |> h(w = 2); 1 |> relay(weight = _); 1 %>% h(width = 1)",
            "relay(w = 1, weight = 2); relay(width = 1); relay(...); relay(width = 1, ...)",
            "both(w = 1); both(width = 1); both(weight = 1); both(size = 1)",
            "f(width = 1); h(y, width = 1)[1] <- 2; y[h(y, width = 1)] <- 2",
            "h(..., w = 1); h(w = 1, ..., ...); h(w = 1, we = 2, ...); relay(w = 1, ...); both(w = 1, ...)",
            "own <- function(weight, ...) { h(w = 1, ...); relay(w = 1, ...); f(w = 1, ...) }",
            "h(width = ...); h(width = 1",
        ];
        for calls in calls {
            let mut db = OakDatabase::new();
            let source = format!(
                "h <- function(width, weight = 1, ...) width
k <- function(weight, ...) weight
relay <- function(...) h(width = 1, ...)
both <- function(size, ...) c(h(...), k(...))
f <- if (flag) h else k
escaped <- function(`\\x77idth`, ...) 1
{calls}
"
            );
            let url = Url::parse("file:///main.R").unwrap();
            let file = db.upsert_editor(FilePath::from_url(&url), source);
            let scopes = file.scopes(&db).iter();
            // Neither `...` nor the escaped name can be a target.
            let mut searched = 0;
            for definition in scopes.flat_map(|scope| scope.definitions(&db)) {
                let parameters = searched_parameters(&db, &[definition]);
                if parameters.is_empty() {
                    continue;
                }
                searched += 1;
                assert_eq!(
                    caller_argument_names(&db, &[definition]),
                    argument_names_selecting(&db, &parameters, |_| true)
                );
            }
            let own = usize::from(calls.starts_with("own"));
            assert_eq!(searched, 4 + own);
        }
    }

    #[test]
    fn ordinary_escapes_do_not_trigger_searches() {
        let mut db = OakDatabase::new();
        let file = db.upsert_editor(
            FilePath::from_url(&Url::parse("file:///main.R").unwrap()),
            r#"g <- \(x) paste(x, "\n", "\\d+")"#.to_owned(),
        );
        assert!(!may_spell(file.source_text(&db), "rare"));
        assert_eq!(all_matching_files(&db, file, "rare"), []);
        for escape in [r"\x66", r"\u0066", r"\U00000066", r"\146"] {
            assert!(may_spell(escape, "f"));
        }
    }
}
