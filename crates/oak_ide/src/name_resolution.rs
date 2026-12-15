use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Identifier;
use oak_db::Package;
use oak_db::Supplier;
use oak_db::SupplierEvidence;
use oak_db::SupplierReport;

use crate::documentation_target::namespace_definition_package;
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
    /// [`BindingOwner::UserCode`](crate::BindingOwner::UserCode).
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
/// Bare names use the untyped supplier report, reduced by [`bare_resolution()`].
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
            let report = file
                .cursor_lookup(db, range.start())?
                .suppliers_without_skipping();
            Some(bare_resolution(db, report))
        },
        Identifier::NamespaceAccess {
            package,
            name,
            visibility,
            range,
        } if range == expression => {
            let (package, resolution) = file.resolve_qualified_name(db, package, name, visibility);
            let package = package?;
            let text = name.text(db).as_str();
            let definitions = resolution.sites(db).definitions().to_vec();
            let documentation = qualified_packages(db, package, text, visibility);
            Some(NameResolution {
                documentation,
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
/// Each path gives its candidates through [`path_candidates()`]:
/// the binding that definitely ends the path, without the possible bindings
/// in front of it. A path with no candidates is neutral, so a helper can use
/// a package attached by its sourcing file even when its own context finds
/// nothing.
///
/// - Lazy data is ignored because R skips non-functions in callee lookup.
/// - A candidate definition in a scope or file layer that is local to a
///   function or outside package namespace files sets `non_package_binding`,
///   even when no documentation target or formals can be resolved.
/// - `base` without sources ([`SupplierEvidence::Unindexed`]) is retained
///   only when no other candidate exists on any path. Its generated stubs do
///   not establish its other exports. It is neutral only on a path where it
///   is the sole candidate. When a path's other candidates may not bind the
///   name (a conditional binding with no definite binding behind it, or an
///   attach from a parent with an unknown call position), that path can fall
///   through to `base`, so documentation and formals are withheld.
/// - A pattern export or unknown package withholds both documentation and
///   formals because its bindings cannot be checked.
/// - Documentation requires all candidates to identify the same supplying
///   package. Function-local definitions and definitions outside package
///   namespace files get no target.
/// - Formals require definitions from every candidate. An explicit export
///   without sources can identify the documentation package but cannot
///   provide formals.
fn bare_resolution<'db>(db: &'db dyn Db, report: SupplierReport<'db>) -> NameResolution<'db> {
    let SupplierReport {
        paths,
        packages,
        uncertain_attach,
    } = report;

    let paths: Vec<Vec<&SupplierEvidence>> = paths
        .iter()
        .map(|path| path_candidates(path.suppliers.iter()))
        .collect();
    let non_package_binding = paths
        .iter()
        .flatten()
        .any(|evidence| has_non_package_definition(db, evidence));
    if uncertain_attach {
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

    let is_unindexed =
        |evidence: &&SupplierEvidence| matches!(evidence, SupplierEvidence::Unindexed { .. });
    let mut candidates: Vec<&SupplierEvidence> = Vec::new();
    let mut reaches_base_past_others = false;
    for path in paths {
        reaches_base_past_others |= path.iter().any(is_unindexed) && !path.iter().all(is_unindexed);
        candidates.extend(path);
    }
    // Applying the `base` fallback per path would make a helper's own
    // context contradict a package attached by its sourcing file. Across
    // paths, a real `base` supplier can instead be ignored.
    let documentation_guessed = !candidates.is_empty() && candidates.iter().all(is_unindexed);
    if !documentation_guessed {
        candidates.retain(|evidence| !is_unindexed(evidence));
    }

    let declines = candidates.iter().any(|evidence| {
        matches!(
            evidence,
            SupplierEvidence::PatternExport { .. } |
                SupplierEvidence::UnknownPackage { .. } |
                SupplierEvidence::MixedReexport { .. }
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

    // A path whose other candidates don't stop its walk before `base` can
    // call `base`'s function, whose page and formals are unknown.
    let definitions = match reaches_base_past_others {
        true => Vec::new(),
        false => candidate_definitions(&candidates),
    };
    NameResolution {
        documentation: (!reaches_base_past_others)
            .then(|| documenting_packages(db, &candidates))
            .flatten(),
        documentation_guessed,
        non_package_binding,
        definitions,
        packages,
    }
}

/// The help candidates of one path, from its suppliers in lookup order.
///
/// A possible binding is a known candidate that may not be in effect at the
/// use: a definition or export that doesn't bind the name on every path, or
/// isn't certainly in front of the use. When a definite binding ends the
/// path, the possible bindings in front of it are dropped, so help answers
/// from the binding that holds whichever way the conditions go. Inside the
/// branch that makes a conditional binding, flow already binds the use
/// definitely, so no rule is needed there. Without a definite binding, the
/// possible ones stay candidates.
///
/// An unknown is different: Oak can't tell what is there. Unindexed `base`,
/// a pattern export without sources and an `importFrom()` of an unknown
/// package are kept in front of a definite binding, since they may hold the
/// callee, and [`bare_resolution()`] withholds help for them.
///
/// Lazy data and a conditional export without definitions are skipped: R's
/// callee lookup skips non-functions, and the conditional export has nothing
/// to offer.
fn path_candidates<'a, 'db>(
    suppliers: impl Iterator<Item = &'a Supplier<'db>>,
) -> Vec<&'a SupplierEvidence<'db>> {
    // An unidentified environment may shadow any candidate but has no
    // documentation or formals of its own to offer instead.
    let suppliers: Vec<&Supplier> = suppliers
        .filter(|supplier| {
            !matches!(
                supplier.evidence,
                SupplierEvidence::UnidentifiedEnvironment |
                    SupplierEvidence::LazyData { .. } |
                    SupplierEvidence::ConditionalExport { .. }
            )
        })
        .collect();
    let binds = |supplier: &Supplier| {
        matches!(
            supplier.evidence,
            SupplierEvidence::Definitions { .. } | SupplierEvidence::Exported { .. }
        )
    };
    // An `importFrom()` of an unknown package ends the path but is an unknown
    // here, so it doesn't drop the possible bindings in front of it.
    let end = suppliers
        .iter()
        .position(|supplier| supplier.ends_path() && binds(supplier));
    suppliers
        .iter()
        .enumerate()
        .filter(|(position, supplier)| match end {
            Some(end) => *position == end || (*position < end && !binds(supplier)),
            None => true,
        })
        .map(|(_, supplier)| &supplier.evidence)
        .collect()
}

/// Only scopes and file layers (definitions with an empty route) can hold
/// a non-package binding. Definitions reached through a package's exports
/// belong to that package even when they live outside its namespace files,
/// as when a package file sources `inst/h.R`, so they are classified by
/// their supplier, as in [`documenting_packages()`]. Otherwise `f` after
/// `library(pkg)` would disagree with `pkg::f`.
fn has_non_package_definition(db: &dyn Db, evidence: &SupplierEvidence) -> bool {
    match evidence {
        SupplierEvidence::Definitions { definitions, route } if route.is_empty() => definitions
            .iter()
            .any(|definition| namespace_definition_package(db, *definition).is_none()),
        _ => false,
    }
}

/// Require one supplying package across all candidates. When several
/// wrappers re-export the same donor, use the first available route in help
/// priority order. The donor comes first, then that route's wrappers.
fn documenting_packages(
    db: &dyn Db,
    candidates: &[&SupplierEvidence],
) -> Option<Vec<DocumentingPackage>> {
    let mut suppliers = Vec::new();
    for evidence in candidates {
        match evidence {
            SupplierEvidence::Definitions { definitions, route } if route.is_empty() => {
                // A local binding or a definition outside package namespace
                // files wins over package functions, and its documentation,
                // if any, isn't in a package.
                for definition in definitions {
                    suppliers.push(namespace_definition_package(db, *definition)?);
                }
            },
            SupplierEvidence::Definitions { route, .. } | SupplierEvidence::Exported { route } => {
                suppliers.push(*route.last()?);
            },
            SupplierEvidence::LazyData { package, .. } |
            SupplierEvidence::Unindexed {
                package: Some(package),
            } => {
                suppliers.push(*package);
            },
            SupplierEvidence::Unindexed { package: None } |
            SupplierEvidence::UnidentifiedEnvironment |
            SupplierEvidence::MixedReexport { .. } |
            SupplierEvidence::PatternExport { .. } |
            SupplierEvidence::UnknownPackage { .. } |
            SupplierEvidence::ConditionalExport { .. } => {
                return None;
            },
        }
    }

    let (package, rest) = suppliers.split_first()?;
    if rest.iter().any(|supplier| supplier != package) {
        return None;
    }

    let route = candidates.iter().find_map(|evidence| match evidence {
        SupplierEvidence::Definitions { route, .. } | SupplierEvidence::Exported { route }
            if !route.is_empty() =>
        {
            Some(route)
        },
        _ => None,
    });
    match route {
        Some(route) => Some(reversed_route(db, route)),
        None => Some(vec![DocumentingPackage::new(db, *package)]),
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
