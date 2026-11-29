//! The formals of the call at the cursor, from the callee's static
//! description.

use oak_db::Db;
use oak_db::File;
use oak_ide::CallSite;
use oak_ide::CalleeHelp;
use oak_ide::CalleeLookup;
use oak_ide::callee_help;
use stdext::result::ResultExt;

use crate::answer::Candidates;
use crate::answer::Exactness;
use crate::answer::Fit;
use crate::answer::NameShape;
use crate::answer::Origin;
use crate::answer::Reach;
use crate::answer::Relevance;
use crate::answer::Source;
use crate::documentation::DocumentationRoute;
use crate::documentation::PackageDocumentation;
use crate::item::ItemBuilder;

/// Adds formals in signature order. If callee resolution consults an
/// unsettled package, marks the answer incomplete even when no description
/// is available. Pending sources can still supply the callee or change its
/// formals.
///
/// Formals use the callee's documentation target because its help page
/// documents them. If [`callee_help()`] finds no target, the formals have
/// none either.
pub(crate) fn add_formals(
    db: &dyn Db,
    file: File,
    call: &CallSite,
    items: &ItemBuilder,
    out: &mut Candidates,
) {
    let CalleeHelp {
        callee: CalleeLookup {
            description,
            packages,
        },
        documentation,
    } = callee_help(db, file, call.callee_range);
    out.retry.packages_unsettled |= packages.iter().any(|package| package.is_pending(db));

    let Some(description) = description else {
        return;
    };
    // Re-exports need the defining function's name for parameter help, but
    // the candidate's documentation target chooses the packages to search.
    let Some(definition) = description.definitions.first() else {
        return;
    };
    let function = definition.name(db).text(db).as_str();

    let origin = match description.package {
        Some(_) => Origin::Package,
        None => Origin::File,
    };
    let documentation = documentation.target.and_then(|target| {
        let route = DocumentationRoute::callee(db, file, call.callee_range)?;
        Some(PackageDocumentation { target, route })
    });

    for formal in &description.formals {
        let item = items.parameter(&formal.name, function);
        let Some(item) = item.log_err() else {
            continue;
        };

        let relevance = Relevance {
            fit: Fit::Specific,
            exact: Exactness::of(&formal.name, items.cursor),
            reach: Reach::Visible,
            // Do not demote `.data` or `...` as symbolic names. Equally exact
            // formals retain signature order regardless of their first character.
            shape: NameShape::Word,
            origin,
        };
        out.push_with_documentation(Source::Formals, relevance, item, documentation.clone());
    }
}
