use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Identifier;
use oak_db::Package;
use oak_db::SupplierAlternative;
use oak_db::SupplierEvidence;
use oak_db::SupplierReport;
use oak_semantic::ScopeId;

use crate::documentation_target::definition_package;
use crate::documentation_target::qualified_packages;
use crate::documentation_target::reversed_route;
use crate::DocumentingPackage;

/// The shared result of [`resolve_name()`], with documentation candidates
/// and definitions for formals. Documentation can identify a package without
/// a definition, while formals require source definitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NameResolution<'db> {
    /// The packages that document the name, in help priority order, or `None`
    /// when no package does or the suppliers are ambiguous.
    pub(crate) documentation: Option<Vec<DocumentingPackage>>,
    /// Whether `documentation` falls back to `base` because its exports are
    /// unknown and no known supplier binds the bare name
    /// ([`SupplierEvidence::Unindexed`]).
    pub(crate) documentation_guessed: bool,
    /// Whether a definition local to a function or outside any package's
    /// namespace files may bind the name. See
    /// [`DocumentationLookup::non_package_binding`](crate::DocumentationLookup::non_package_binding).
    pub(crate) non_package_binding: bool,
    /// Definitions to read formals from, in lookup order. Empty if any bare
    /// name candidate lacks definitions or has unknown bindings, even when
    /// another candidate has definitions.
    pub(crate) definitions: Vec<Definition<'db>>,
    /// The installed packages ([`Package::is_installed()`]) consulted, in
    /// lookup order. Pending sources in any of them can change the verdict.
    pub(crate) packages: Vec<Package>,
}

/// Resolve the name expression spanning `expression` in `file`, such as `f`
/// or `pkg::f`, for both signature help and documentation lookup. Bare names
/// are treated as callees because hover and signature help only look them up
/// in calls and at the names of function definitions, where the definition
/// resolves to itself.
///
/// For a qualified name, find the package in [`File::environment()`],
/// then use [`Package::resolve()`] and follow
/// [`documentation_target()`](crate::documentation_target()) for help.
/// Bare names use [`File::suppliers_at()`], reduced by [`bare_resolution()`].
///
/// Returns `None` when `expression` is another kind of expression, such as
/// `obj$f` or `f()`, or if package lookup in `file`'s environment fails.
pub(crate) fn resolve_name<'db>(
    db: &'db dyn Db,
    file: File,
    expression: TextRange,
) -> Option<NameResolution<'db>> {
    // At the expression's end, `obj$f` classifies as a member and `f()` has
    // no name token.
    match Identifier::classify(db, file, expression.end())? {
        // Reject a range spanning more than the classified name, such as
        // `-f` (classified as `f`) or `-pkg::f` (classified as `pkg::f`).
        Identifier::Variable { range, .. } if range == expression => {
            let report = file.suppliers_at(db, range.start())?;
            Some(bare_resolution(db, report))
        },
        Identifier::NamespaceAccess {
            package,
            name,
            visibility,
            range,
        } if range == expression => {
            let package = file.package_by_name(db, package.text(db).as_str())?;
            let text = name.text(db).as_str();
            let definitions = package.resolve(db, name, visibility);
            let documentation =
                qualified_packages(db, package, text, visibility, || definitions.clone());
            Some(NameResolution {
                documentation: Some(documentation),
                documentation_guessed: false,
                non_package_binding: false,
                packages: package
                    .reexport_chain(db, text, visibility)
                    .into_iter()
                    .filter(|package| package.is_installed(db))
                    .collect(),
                definitions,
            })
        },
        Identifier::Variable { .. } |
        Identifier::NamespaceAccess { .. } |
        Identifier::Member { .. } => None,
    }
}

/// Decide documentation candidates and definitions for formals from a bare
/// name's supplier report.
///
/// Candidates include the shared prefix definitions and the evidence from
/// each alternative. An entry before the stopping entry is still a candidate
/// because it may bind the name. An alternative with no candidates is neutral,
/// so a helper can use a package attached by its sourcing file even when its
/// own context finds nothing.
///
/// - Lazy data is ignored because R skips non-functions in callee lookup.
/// - A candidate definition local to a function or outside package namespace
///   files sets `non_package_binding`, even when no documentation target or
///   formals can be resolved.
/// - `base` without sources ([`SupplierEvidence::Unindexed`]) is retained
///   only when no other candidate exists in the prefix or any alternative.
///   Its generated stubs do not establish its other exports. For formals,
///   it is neutral only in an alternative where it is the sole candidate.
///   When an alternative's other candidates may not bind the name (a
///   conditional binding, or an attach from a parent with an unknown call position),
///   that alternative can fall through to `base`, so formals are withheld.
/// - A pattern blocker or unknown package withholds both documentation and
///   formals because its bindings cannot be checked.
/// - Documentation requires all candidates to identify the same supplying
///   package. Function-local definitions and definitions outside package
///   namespace files get no target.
/// - Formals require definitions from every candidate. An explicit export
///   without sources can identify the documentation package but cannot
///   provide formals.
fn bare_resolution<'db>(db: &'db dyn Db, report: SupplierReport<'db>) -> NameResolution<'db> {
    let SupplierReport {
        prefix,
        alternatives,
        packages,
        uncertain_eager_attach,
    } = report;
    let non_package_binding = has_non_package_definition(db, &prefix, &alternatives);
    if uncertain_eager_attach {
        // A navigable package definition is not necessarily the callee on
        // the path where the optional attach did not run.
        return NameResolution {
            documentation: None,
            documentation_guessed: false,
            non_package_binding,
            definitions: Vec::new(),
            packages,
        };
    }

    let prefix = (!prefix.is_empty()).then(|| SupplierEvidence::Definitions {
        definitions: prefix,
        route: Vec::new(),
    });
    let is_unindexed =
        |evidence: &&SupplierEvidence| matches!(evidence, SupplierEvidence::Unindexed { .. });
    let mut candidates: Vec<&SupplierEvidence> = prefix.iter().collect();
    let mut reaches_base_past_others = false;
    for alternative in &alternatives {
        let start = candidates.len();
        candidates.extend(alternative_candidates(alternative));
        let added = &candidates[start..];
        reaches_base_past_others |=
            added.iter().any(is_unindexed) && !added.iter().all(is_unindexed);
    }
    // Applying the `base` fallback per alternative would make a helper's
    // own context contradict a package attached by its sourcing file.
    // Across alternatives, a real `base` supplier can instead be ignored.
    let documentation_guessed = !candidates.is_empty() && candidates.iter().all(is_unindexed);
    if !documentation_guessed {
        candidates.retain(|evidence| !is_unindexed(evidence));
    }

    let declines = candidates.iter().any(|evidence| {
        matches!(
            evidence,
            SupplierEvidence::PatternBlocker { .. } | SupplierEvidence::UnknownPackage { .. }
        )
    });
    if declines {
        return NameResolution {
            documentation: None,
            documentation_guessed: false,
            non_package_binding,
            definitions: Vec::new(),
            packages,
        };
    }

    // An alternative whose other candidates don't stop its walk before
    // `base` can call `base`'s function, whose formals are unknown. Formals
    // need every candidate's definitions, so they are withheld.
    let definitions = match reaches_base_past_others {
        true => Vec::new(),
        false => candidate_definitions(&candidates),
    };
    NameResolution {
        documentation: documenting_packages(db, &candidates),
        documentation_guessed,
        non_package_binding,
        definitions,
        packages,
    }
}

/// Definitions reached through package attaches or imports are namespace
/// definitions, so they do not count as non-package bindings.
fn has_non_package_definition(
    db: &dyn Db,
    prefix: &[Definition],
    alternatives: &[SupplierAlternative],
) -> bool {
    let file_scope = ScopeId::from(0);
    let alternative_definitions = alternatives
        .iter()
        .flat_map(|alternative| &alternative.suppliers)
        .filter_map(|supplier| match &supplier.evidence {
            SupplierEvidence::Definitions { definitions, .. } => Some(definitions),
            _ => None,
        })
        .flatten();
    prefix
        .iter()
        .chain(alternative_definitions)
        .any(|definition| {
            definition.scope(db) != file_scope || definition_package(db, *definition).is_none()
        })
}

/// Ignore lazy data and possible exports in a callee lookup. A possible
/// export has neither a definition nor a definite documentation package.
/// The report already stops at the first entry for which
/// [`oak_db::Supplier::stops()`] is true, and `base` fallback evidence is
/// handled across alternatives by [`bare_resolution()`].
fn alternative_candidates<'a, 'db>(
    alternative: &'a SupplierAlternative<'db>,
) -> impl Iterator<Item = &'a SupplierEvidence<'db>> {
    alternative
        .suppliers
        .iter()
        .map(|supplier| &supplier.evidence)
        .filter(|evidence| {
            !matches!(
                evidence,
                SupplierEvidence::LazyData { .. } | SupplierEvidence::PossibleExport { .. }
            )
        })
}

/// Package namespace definitions share an identity across files. Definitions
/// outside package namespaces keep their file identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupplierIdentity {
    Package(Package),
    File(File),
}

/// Require one supplying package across all candidates. When several
/// wrappers re-export the same donor, use the first available route in help
/// priority order. The donor comes first, then that route's wrappers.
fn documenting_packages(
    db: &dyn Db,
    candidates: &[&SupplierEvidence],
) -> Option<Vec<DocumentingPackage>> {
    let file_scope = ScopeId::from(0);
    let is_local = |definition: &Definition| definition.scope(db) != file_scope;
    let mut identities = Vec::new();
    for evidence in candidates {
        match evidence {
            SupplierEvidence::Definitions { definitions, route } if route.is_empty() => {
                // A local binding wins over package functions, and its
                // documentation, if any, isn't in a package.
                if definitions.iter().any(is_local) {
                    return None;
                }
                identities.extend(
                    definitions
                        .iter()
                        .map(|definition| definition_identity(db, *definition)),
                );
            },
            SupplierEvidence::Definitions { route, .. } |
            SupplierEvidence::ExplicitExport { route } => {
                identities.push(SupplierIdentity::Package(*route.last()?));
            },
            SupplierEvidence::LazyData { package } | SupplierEvidence::Unindexed { package } => {
                identities.push(SupplierIdentity::Package(*package));
            },
            SupplierEvidence::PatternBlocker { .. } |
            SupplierEvidence::UnknownPackage { .. } |
            SupplierEvidence::PossibleExport { .. } => {
                return None;
            },
        }
    }

    let (first, rest) = identities.split_first()?;
    if rest.iter().any(|identity| identity != first) {
        return None;
    }
    let SupplierIdentity::Package(package) = *first else {
        return None;
    };

    let route = candidates.iter().find_map(|evidence| match evidence {
        SupplierEvidence::Definitions { route, .. } |
        SupplierEvidence::ExplicitExport { route }
            if !route.is_empty() =>
        {
            Some(route)
        },
        _ => None,
    });
    match route {
        Some(route) => Some(reversed_route(db, route)),
        None => Some(vec![DocumentingPackage::new(db, package)]),
    }
}

fn definition_identity(db: &dyn Db, definition: Definition) -> SupplierIdentity {
    match definition_package(db, definition) {
        Some(package) => SupplierIdentity::Package(package),
        None => SupplierIdentity::File(definition.file(db)),
    }
}

/// Formals require definitions from every candidate. Keep their lookup order
/// without duplicates.
fn candidate_definitions<'db>(candidates: &[&SupplierEvidence<'db>]) -> Vec<Definition<'db>> {
    let mut all = Vec::new();
    for evidence in candidates {
        let SupplierEvidence::Definitions { definitions, .. } = evidence else {
            return Vec::new();
        };
        for definition in definitions {
            if !all.contains(definition) {
                all.push(*definition);
            }
        }
    }
    all
}
