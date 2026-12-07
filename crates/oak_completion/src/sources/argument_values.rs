use oak_db::Db;
use oak_db::File;
use oak_ide::argument_values;
use oak_semantic::effects::Domain;
use stdext::result::ResultExt;

use crate::answer::Candidates;
use crate::answer::Exactness;
use crate::answer::Fit;
use crate::answer::NameShape;
use crate::answer::Origin;
use crate::answer::Reach;
use crate::answer::Relevance;
use crate::answer::Source;
use crate::documentation::package_name_documentation;
use crate::item::ItemBuilder;

/// A recognized domain owns the argument even when its package list is empty.
pub(crate) fn add(db: &dyn Db, file: File, items: &ItemBuilder, out: &mut Candidates) -> bool {
    let Some(values) = argument_values(db, file, items.cursor.offset) else {
        return false;
    };
    for name in values.values {
        let (item, documentation) = match values.domain {
            Domain::Package { .. } => (
                items.package(&name, values.syntax),
                package_name_documentation(db, file, &name),
            ),
        };
        let Some(item) = item.log_err() else {
            continue;
        };
        let relevance = Relevance {
            fit: Fit::Specific,
            exact: Exactness::of(&name, items.cursor),
            reach: Reach::Visible,
            shape: NameShape::of(&name),
            origin: Origin::Package,
        };
        out.push_with_documentation(Source::ArgumentValues, relevance, item, documentation);
    }
    true
}
