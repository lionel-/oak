//! Names after `pkg::` or `pkg:::`.

use oak_db::BindingKind;
use oak_db::Db;
use oak_db::File;
use oak_db::NamespaceVisibility;
use oak_ide::namespace_completions;
use oak_ide::namespace_documentation_target;
use stdext::result::ResultExt;

use crate::answer::Candidates;
use crate::answer::Exactness;
use crate::answer::Fit;
use crate::answer::ItemDocumentation;
use crate::answer::NameShape;
use crate::answer::Origin;
use crate::answer::Reach;
use crate::answer::Relevance;
use crate::answer::Source;
use crate::documentation::DocumentationRoute;
use crate::documentation::PackageDocumentation;
use crate::item::CompletionData;
use crate::item::ItemBuilder;

/// An unknown package adds nothing. The `Namespace` context runs no other
/// source, so `foo::` for a missing `foo` lists nothing (posit-dev/ark#833).
///
/// Use the documentation target of `package::name` or `package:::name`
/// when the supplier is unambiguous.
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
    out.retry.packages_unsettled |= completions.incomplete;

    for entry in &completions.items {
        let name = entry.name.as_str();
        let item = match entry.kind {
            BindingKind::Function => {
                let data = CompletionData::Function {
                    name: name.to_string(),
                };
                items.function(name, Some(package), data)
            },
            BindingKind::Unknown => items.namespace_object(name, package),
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
        let documentation =
            match namespace_documentation_target(db, file, completions.package, name, visibility) {
                None => ItemDocumentation::Undocumented,
                Some(target) => ItemDocumentation::Documented(PackageDocumentation {
                    target,
                    route: DocumentationRoute::Qualified {
                        package: package.to_string(),
                        name: name.to_string(),
                        visibility,
                    },
                }),
            };
        out.push_with_documentation(Source::Namespace, relevance, item, documentation);
    }
}
