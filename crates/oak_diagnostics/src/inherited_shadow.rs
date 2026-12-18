use std::borrow::Cow;

use oak_db::Db;
use oak_db::File;
use oak_db::InheritedShadow;
use oak_db::ShadowOrigin;
use oak_semantic::semantic_index::CalleeUsage;

use crate::Diagnostic;
use crate::DiagnosticKind;

pub(crate) fn report(db: &dyn Db, shadow: &InheritedShadow) -> Diagnostic {
    let callee = shadow.callee();
    let summary = match shadow.usage() {
        CalleeUsage::Effects => format!("What `{callee}()` does can depend on which file sources this one."),
        CalleeUsage::Value => format!(
            "The value of `{callee}()` may change because another file supplies a different function."
        ),
        CalleeUsage::Lookups => format!(
            "How `{callee}()` looks up names in its arguments can depend on which file sources this one."
        ),
    };

    // `conflicts()` has no repeats, but two sourcing files can share a base
    // name, so distinct conflicts can still read the same.
    let mut clauses: Vec<String> = Vec::new();
    for conflict in shadow.conflicts() {
        let clause = format!(
            "Sourced by `{sourcing}`: {resolution}",
            resolution = describe(db, &conflict.origin),
            sourcing = file_name(db, conflict.sourcing)
        );
        if !clauses.contains(&clause) {
            clauses.push(clause);
        }
    }

    Diagnostic::new(
        DiagnosticKind::InheritedShadow,
        format!(
            "{summary}\nOn its own: {alone}\n{clauses}",
            alone = describe(db, shadow.standalone()),
            clauses = clauses.join("\n"),
        ),
        shadow.range(),
        Vec::new(),
    )
}

fn describe(db: &dyn Db, origin: &ShadowOrigin) -> String {
    match origin {
        ShadowOrigin::Binding(file) => format!("a binding in `{}`", file_name(db, *file)),
        ShadowOrigin::Package(package) => format!("package `{}`", package.name(db)),
        ShadowOrigin::ImportFrom(importer) => format!("an import of `{}`", importer.name(db)),
        ShadowOrigin::Base => "package `base`".to_string(),
        ShadowOrigin::Unknown => "no known binding".to_string(),
    }
}

fn file_name(db: &dyn Db, file: File) -> Cow<'_, str> {
    file.path(db).file_name().unwrap_or_default()
}
