use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::FunctionId;
use oak_db::Package;
use oak_db::SupplierEvidence;
use oak_db::TypedSupplierReport;
use oak_semantic::ResolvedName;
use oak_semantic::Resolver;
use oak_semantic::Type;

use crate::documentation_target::site_packages;
use crate::DocumentingPackage;

/// The shared result of [`resolve_name()`], with documentation candidates
/// and the callable identities that supply formals.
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
    /// The function members of the head type, in lookup order.
    pub(crate) functions: Vec<FunctionId<'db>>,
    /// Real bindings, not the literals that supply formals.
    pub(crate) definitions: Vec<Definition<'db>>,
    pub(crate) declaring_package: Option<Package>,
    /// The installed packages ([`Package::is_installed()`]) consulted, in
    /// lookup order. Pending sources in any of them can change the verdict.
    pub(crate) packages: Vec<Package>,
}

/// Resolve an exact name expression. The index distinguishes a bare
/// callee, a value read and a definition site. Only callees skip scalars.
pub(crate) fn resolve_name<'db>(
    db: &'db dyn Db,
    file: File,
    expression: TextRange,
) -> Option<NameResolution<'db>> {
    match Resolver::new(db).resolve_name(file, expression)? {
        ResolvedName::Bare { report, value } => Some(bare_resolution(db, report, value)),
        ResolvedName::Qualified {
            package,
            name,
            visibility,
            resolution,
            value,
        } => {
            let text = name.text(db);
            let sites = resolution.sites(db);
            let declaring_package = resolution.declared_by(db);
            let documentation = package.and_then(|package| {
                let route = package.supplying_route(db, text, visibility);
                site_packages(db, sites.definitions(), route.as_deref(), declaring_package)
            });
            let packages = package
                .into_iter()
                .flat_map(|package| package.reexport_chain(db, text, visibility))
                .filter(|package| package.is_installed(db))
                .collect();
            Some(NameResolution {
                documentation,
                documentation_guessed: false,
                non_package_binding: false,
                functions: candidate_functions(db, &value).collect(),
                definitions: sites.definitions().to_vec(),
                declaring_package,
                packages,
            })
        },
    }
}

/// Keep supplier order for pages, including exports without a navigation
/// target. Coverage determines which writes reach us, not which to prefer.
fn bare_resolution<'db>(
    db: &'db dyn Db,
    report: TypedSupplierReport<'db, Type<'db>>,
    value: Type<'db>,
) -> NameResolution<'db> {
    let candidates = report.paths.iter().flat_map(|path| &path.suppliers);
    let mut definitions = Vec::new();
    let mut pages = Vec::new();
    let mut base = None;
    let mut non_package_binding = false;
    let mut declaring_package = None;
    for supplier in candidates {
        let declared = supplier.declared_by;
        declaring_package = declaring_package.or(declared);
        let (sites, route) = match &supplier.evidence {
            SupplierEvidence::Definitions { definitions, route } => {
                (definitions.as_slice(), Some(route.as_slice()))
            },
            SupplierEvidence::MixedReexport { definitions } => (definitions.as_slice(), None),
            SupplierEvidence::Exported { route } => (&[][..], Some(route.as_slice())),
            SupplierEvidence::Unindexed { package } => {
                base = *package;
                continue;
            },
            _ => continue,
        };
        for &definition in sites {
            if !definitions.contains(&definition) {
                definitions.push(definition);
            }
        }
        let Some(owners) = site_packages(db, sites, route, declared) else {
            non_package_binding |= !sites.is_empty();
            continue;
        };
        for owner in owners {
            if !pages.contains(&owner) {
                pages.push(owner);
            }
        }
    }
    let guessed = base.filter(|_| pages.is_empty() && !non_package_binding);
    if let Some(package) = guessed {
        pages.push(DocumentingPackage::new(db, package));
    }
    NameResolution {
        documentation: (!non_package_binding && !pages.is_empty()).then_some(pages),
        documentation_guessed: guessed.is_some(),
        non_package_binding,
        functions: candidate_functions(db, &value).collect(),
        definitions,
        declaring_package,
        packages: report.packages,
    }
}

/// Unknown gives no information about formals. Only function members
/// supply a signature or an argument domain.
pub(crate) fn candidate_functions<'a, 'db>(
    db: &'db dyn Db,
    value: &'a Type<'db>,
) -> impl Iterator<Item = FunctionId<'db>> + use<'a, 'db> {
    let members = match value {
        Type::Union(union) => union.elements(db),
        _ => std::slice::from_ref(value),
    };
    members.iter().filter_map(|member| match member {
        Type::Function(function) => Some(*function),
        _ => None,
    })
}
