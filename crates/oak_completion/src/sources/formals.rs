//! The formals of the call at the cursor, from the callee's static
//! description.

use oak_db::Db;
use oak_db::File;
use oak_ide::CallSite;
use oak_ide::CalleeLookup;
use oak_ide::callee_description;
use stdext::result::ResultExt;

use crate::answer::Candidates;
use crate::answer::Exactness;
use crate::answer::Fit;
use crate::answer::NameShape;
use crate::answer::Origin;
use crate::answer::Reach;
use crate::answer::Relevance;
use crate::answer::Source;
use crate::item::ItemBuilder;
use crate::item::PackageBuild;

/// Adds formals in signature order. If callee resolution consults an
/// unsettled package, marks the answer incomplete even when no description
/// is available. Pending sources can still supply the callee or change its
/// formals.
pub(crate) fn add_formals(
    db: &dyn Db,
    file: File,
    call: &CallSite,
    items: &ItemBuilder,
    out: &mut Candidates,
) {
    let CalleeLookup {
        description,
        packages,
    } = callee_description(db, file, call.callee_range);
    out.incompleteness.unsettled_packages |=
        packages.iter().any(|package| package.is_pending(db));

    let Some(description) = description else {
        return;
    };
    // The defining function's name and package key its help together. For a
    // re-export, both come from the package that defines the function.
    let Some(definition) = description.definitions.first() else {
        return;
    };
    let function = definition.name(db).text(db).as_str();

    let build = description
        .package
        .and_then(|package| PackageBuild::of(db, package));
    let origin = match description.package {
        Some(_) => Origin::Package,
        None => Origin::File,
    };

    for formal in &description.formals {
        let item = items.parameter(&formal.name, function, build.clone());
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
        out.push(Source::Formals, relevance, item);
    }
}
