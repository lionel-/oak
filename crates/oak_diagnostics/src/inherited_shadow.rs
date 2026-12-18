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
        CalleeUsage::Effects => format!("This `{callee}` call has an ambiguous effect."),
        CalleeUsage::Value => format!(
            "This `{callee}()` call resolves differently depending on the sourcing context."
        ),
        CalleeUsage::Lookups => format!(
            "This `{callee}()` call looks up its arguments differently depending on the \
             sourcing context."
        ),
    };

    // `conflicts()` has no repeats, but two sourcing files can share a base
    // name, so distinct conflicts can still read the same.
    let mut clauses: Vec<String> = Vec::new();
    for conflict in shadow.conflicts() {
        let clause = format!(
            "to {resolution} when sourced by `{sourcing}`",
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
            "{summary}\nIt resolves through {alone} when the file is sourced on its own, \
             {clauses}.",
            alone = describe(db, shadow.standalone()),
            clauses = join_clauses(&clauses),
        ),
        shadow.range(),
        Vec::new(),
    )
}

fn join_clauses(clauses: &[String]) -> String {
    let mut joined = String::new();
    for (position, clause) in clauses.iter().enumerate() {
        if position > 0 {
            joined.push_str(", ");
        }
        if position + 1 == clauses.len() {
            joined.push_str("and ");
        }
        joined.push_str(clause);
    }
    joined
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
