//! Tags in a roxygen comment.

use oak_db::Db;
use oak_db::File;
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

/// Uses tags from the `roxygen2` package visible in the file's environment,
/// preferring a workspace copy to an installed one. Without `roxygen2`, adds
/// no items.
pub(crate) fn add_tags(db: &dyn Db, file: File, items: &ItemBuilder, out: &mut Candidates) {
    let Some(roxygen2) = file.package_by_name(db, "roxygen2") else {
        return;
    };

    for tag in roxygen2.roxygen_tags(db) {
        let template = tag
            .template
            .as_deref()
            .map(|template| template.replace('\n', "\n#' "));
        let item = items.roxygen_tag(&tag.name, template.as_deref(), tag.description.as_deref());
        let Some(item) = item.log_err() else {
            continue;
        };

        let relevance = Relevance {
            fit: Fit::Specific,
            exact: Exactness::of(&tag.name, items.cursor),
            reach: Reach::Visible,
            shape: NameShape::of(&tag.name),
            origin: Origin::Package,
        };
        out.push(Source::RoxygenTags, relevance, item);
    }
}
