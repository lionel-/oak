use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Formal;
use oak_db::Package;

use crate::documentation_target::lookup_resolution;
use crate::name_resolution::resolve_name;
use crate::name_resolution::NameResolution;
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
    /// layer and its full re-export chain (the untyped supplier report). Pending
    /// sources can change the callee or its formals, so hosts need this list
    /// even when `description` is `None`.
    pub packages: Vec<Package>,
}

/// A callee's formal parameters from its source definition, without R
/// evaluation. Defaults retain their source spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalleeDescription<'db> {
    pub formals: Vec<Formal>,
    /// The definitions the callee resolves to, in lookup order. Each has
    /// these formals.
    pub definitions: Vec<Definition<'db>>,
    /// The package whose files hold the first definition, telling a package
    /// function from one defined outside any package, such as in a script
    /// (`None`), for example to rank completions by origin. For a re-export,
    /// this is the package that defines the function, not the one the callee
    /// names. It doesn't identify the documentation: use
    /// [`documentation_target()`](crate::documentation_target()) for that.
    pub package: Option<Package>,
}

/// Describe the callee whose expression spans `callee` in `file`, such as
/// `f` in `f(x)` or `pkg::f` in `pkg::f(x)`. This shares supplier evidence with
/// [`documentation_target()`], so signature help and documentation lookup
/// derive their results from the same lookup.
///
/// For a bare name, the untyped supplier report lists possible suppliers.
/// Lazy data is ignored because R skips non-functions when looking up a
/// callee. A known binding that may not be in effect is passed over when a
/// definite binding is behind it on the same lookup path, and the conditions
/// below concern the remaining candidates. Qualified names use
/// [`Package::resolve()`], respecting `::` export
/// visibility, and consult the named package's re-export chain
/// ([`Package::reexport_chain()`]). Primitives with function-definition
/// stubs in `base`'s files are described like other functions.
///
/// The description is `None` under any of these conditions.
///
/// - The callee is another kind of expression, such as `obj$f` or `f()`.
/// - Nothing reachable binds the name, or the package's sources aren't
///   available.
/// - For a bare name, a candidate supplier has no definition, even when a
///   later layer does. After `library(dplyr)` without dplyr's sources,
///   formals from `stats::filter()` would describe the wrong function.
///   Matching export patterns without sources and `importFrom()` entries
///   naming unknown packages also prevent formals from being shown.
/// - A definition isn't a function definition. This includes `.Primitive()`
///   stubs, aliases such as `f <- g`, and wrapped functions such as
///   `f <- memoise(g)`.
/// - A replacement write reaches the call. Oak does not infer formals
///   through replacement writes, since writes such as `formals(f) <- v`
///   can change them.
/// - Several candidate definitions reach the call and their formals differ,
///   including their defaults' source text. Choosing one could show the wrong formals.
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
    let documentation = lookup_resolution(db, file, &resolved);
    CalleeHelp {
        callee: describe_resolution(db, resolved),
        documentation,
    }
}

fn describe_resolution<'db>(db: &'db dyn Db, resolved: NameResolution<'db>) -> CalleeLookup<'db> {
    let NameResolution {
        definitions,
        packages,
        ..
    } = resolved;
    let description = agreed_formals(db, &definitions).map(|formals| CalleeDescription {
        formals,
        package: definitions
            .first()
            .and_then(|definition| definition.file(db).package(db)),
        definitions,
    });

    CalleeLookup {
        description,
        packages,
    }
}

fn agreed_formals(db: &dyn Db, definitions: &[Definition]) -> Option<Vec<Formal>> {
    let (first, rest) = definitions.split_first()?;
    let formals = first.function(db)?.formals(db)?;

    for definition in rest {
        if definition.function(db)?.formals(db)? != formals {
            return None;
        }
    }

    Some(formals)
}
