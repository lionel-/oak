use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Formal;
use oak_db::FunctionId;
use oak_db::Package;

use crate::documentation_target::lookup_resolution;
use crate::name_resolution::resolve_name;
use crate::name_resolution::NameResolution;
use crate::CallSite;
use crate::DocumentationLookup;

/// What [`callee_description()`] finds for a callee.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CalleeLookup<'db> {
    /// The callee's formals and where they come from, or `None` under the
    /// conditions listed on [`callee_description()`].
    pub description: Option<CalleeDescription<'db>>,
    /// The installed packages resolution consulted
    /// ([`Package::is_installed()`]), in lookup order, whether or not they
    /// supplied a definition. For bare names, this includes each stopping
    /// layer and its full re-export chain (the typed supplier report). Pending
    /// sources can change the callee or its formals, so hosts need this list
    /// even when `description` is `None`.
    pub packages: Vec<Package>,
}

/// Formal parameters from the callable function literals, without R
/// evaluation. Defaults retain their source spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalleeDescription<'db> {
    pub formals: Vec<Formal>,
    /// Real bindings in lookup order. This list can be empty or partial
    /// when a candidate has no site. An alias gives the alias binding,
    /// and a declaration can give different formals from a real site.
    pub definitions: Vec<Definition<'db>>,
    /// The first binding's package, or the declaring package without a
    /// real site. A script alias or an absent package gives `None`.
    /// For a re-export this can be the donor, not the written package.
    /// For documentation use [`documentation_target()`](crate::documentation_target()).
    pub package: Option<Package>,
}

/// Describe the callee whose expression spans `callee` in `file`, such as
/// `f` in `f(x)` or `pkg::f` in `pkg::f(x)`. This shares supplier evidence with
/// [`documentation_target()`], so signature help and documentation lookup
/// derive their results from the same lookup.
///
/// Bare calls skip non-functions. Possible writes count for agreement.
/// When a write can hold a function or a non-function, both its callable
/// members and the outer candidates count.
/// Qualified calls respect `::` export visibility. Aliases and declarations
/// give the formals of their function literal, not the binding's source.
///
/// A description needs a name and at least one function in the head type.
/// All function members must agree on the displayed formals, including
/// the spelling of defaults. Unknown supplies no competing signature.
///
/// [`documentation_target()`]: crate::documentation_target()
pub fn callee_description<'db>(
    db: &'db dyn Db,
    file: File,
    callee: TextRange,
) -> CalleeLookup<'db> {
    let Some(resolved) = resolve_name(db, file, callee) else {
        return CalleeLookup::default();
    };
    describe_resolution(db, resolved)
}

/// A callee's static description and documentation candidates, computed
/// from shared name resolution by [`callee_help()`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CalleeHelp<'db> {
    /// What [`callee_description()`] finds.
    pub callee: CalleeLookup<'db>,
    /// What [`documentation_target()`] finds.
    ///
    /// [`documentation_target()`]: crate::documentation_target()
    pub documentation: DocumentationLookup,
}

/// Describe the callee spanning `callee` in `file` and find its documentation
/// candidates. Returns the results of [`callee_description()`] and
/// [`documentation_target()`](crate::documentation_target()) from one name
/// resolution. Use this when both results are needed to avoid walking the
/// same lookup layers twice.
pub fn callee_help<'db>(db: &'db dyn Db, file: File, callee: TextRange) -> CalleeHelp<'db> {
    let Some(resolved) = resolve_name(db, file, callee) else {
        return CalleeHelp::default();
    };
    help_from_resolution(db, file, resolved)
}

/// One enclosing call lookup for argument values, formals and their page.
pub struct ResolvedCall<'site, 'db> {
    pub(crate) site: &'site CallSite,
    pub(crate) db: &'db dyn Db,
    pub(crate) file: File,
    pub(crate) resolved: Option<NameResolution<'db>>,
}

impl CallSite {
    pub fn resolve<'site, 'db>(
        &'site self,
        db: &'db dyn Db,
        file: File,
    ) -> ResolvedCall<'site, 'db> {
        ResolvedCall {
            site: self,
            db,
            file,
            resolved: resolve_name(db, file, self.callee_range),
        }
    }
}

impl<'site, 'db> ResolvedCall<'site, 'db> {
    pub fn site(&self) -> &'site CallSite {
        self.site
    }

    pub fn documentation(&self) -> DocumentationLookup {
        self.resolved
            .as_ref()
            .map(|resolved| lookup_resolution(self.db, self.file, resolved))
            .unwrap_or_default()
    }

    pub fn help(self) -> CalleeHelp<'db> {
        self.resolved
            .map(|resolved| help_from_resolution(self.db, self.file, resolved))
            .unwrap_or_default()
    }
}

fn help_from_resolution<'db>(
    db: &'db dyn Db,
    file: File,
    resolved: NameResolution<'db>,
) -> CalleeHelp<'db> {
    let documentation = lookup_resolution(db, file, &resolved);
    CalleeHelp {
        callee: describe_resolution(db, resolved),
        documentation,
    }
}

fn describe_resolution<'db>(db: &'db dyn Db, resolved: NameResolution<'db>) -> CalleeLookup<'db> {
    let NameResolution {
        functions,
        definitions,
        declaring_package,
        packages,
        ..
    } = resolved;
    let description = agreed_formals(db, &functions).map(|formals| CalleeDescription {
        formals,
        package: match definitions.first() {
            Some(definition) => definition.file(db).package(db),
            None => declaring_package,
        },
        definitions,
    });

    CalleeLookup {
        description,
        packages,
    }
}

fn agreed_formals(db: &dyn Db, functions: &[FunctionId]) -> Option<Vec<Formal>> {
    let (first, rest) = functions.split_first()?;
    let formals = first.formals(db)?;

    for function in rest {
        if function.formals(db)? != formals {
            return None;
        }
    }

    Some(formals)
}
