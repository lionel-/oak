//! Names after `pkg::` or `pkg:::`.

use oak_db::BindingKind;
use oak_db::Db;
use oak_db::File;
use oak_db::NamespaceVisibility;
use oak_ide::namespace_completions;
use stdext::result::ResultExt;

use crate::answer::Candidates;
use crate::answer::Exactness;
use crate::answer::Fit;
use crate::answer::NameShape;
use crate::answer::Origin;
use crate::answer::Reach;
use crate::answer::Relevance;
use crate::answer::Source;
use crate::item::CompletionData;
use crate::item::ItemBuilder;
use crate::item::PackageBuild;

/// An unknown package adds nothing. The `Namespace` context runs no other
/// source, so `foo::` for a missing `foo` lists nothing (posit-dev/ark#833).
pub(crate) fn add_names(
    db: &dyn Db,
    file: File,
    package: &str,
    visibility: NamespaceVisibility,
    items: &ItemBuilder,
    out: &mut Candidates,
) {
    let Some(completions) = namespace_completions(db, file, package, visibility) else {
        return;
    };
    out.incompleteness.unsettled_packages |= completions.incomplete;

    let build = file
        .package_by_name(db, package)
        .and_then(|package| PackageBuild::of(db, package));

    for entry in &completions.items {
        let name = entry.name.as_str();
        let item = match entry.kind {
            BindingKind::Function => {
                let data = CompletionData::Function {
                    name: name.to_string(),
                    package: build.clone(),
                };
                items.function(name, Some(package), data)
            },
            BindingKind::Unknown => items.namespace_object(name, package, build.clone()),
        };
        let Some(item) = item.log_err() else {
            continue;
        };

        let relevance = Relevance {
            fit: Fit::Specific,
            exact: Exactness::of(name, items.cursor),
            reach: Reach::Visible,
            shape: NameShape::of(name),
            origin: Origin::Package,
        };
        out.push(Source::Namespace, relevance, item);
    }
}
