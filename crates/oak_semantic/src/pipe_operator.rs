//! Whether a `%>%` in the document is magrittr's.

use aether_syntax::RBinaryExpression;
use biome_rowan::AstNode;
use oak_db::Db;
use oak_db::File;
use oak_db::Package;
use oak_db::SupplierOutcome;
use oak_db::TypedSupplierPath;

use crate::Resolver;
use crate::Type;

/// The answer to [`SemanticModel::pipe_operator()`].
///
/// [`SemanticModel::pipe_operator()`]: crate::SemanticModel::pipe_operator()
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipeOperator {
    /// Whether the lookup identifies magrittr's shipped pipe declaration,
    /// directly or through re-exports. At least one path must exist, and on
    /// every path the declaration must be the only supplier that contributes
    /// a value and must end the lookup.
    ///
    /// An uncertain attach or any recorded attach in the left operand rules
    /// this out, even if every path ends at magrittr. So does an installed
    /// package in [`Self::packages`] whose `NAMESPACE` Oak can't read and
    /// whose export names are unknown.
    pub is_magrittr: bool,
    /// The installed packages that the lookup consulted, whatever it found.
    /// Pending sources or facts in any of them can change `is_magrittr`.
    pub packages: Vec<Package>,
}

pub(crate) fn pipe_operator(db: &dyn Db, file: File, pipe: &RBinaryExpression) -> PipeOperator {
    let (Ok(input), Ok(operator)) = (pipe.left(), pipe.operator()) else {
        return PipeOperator::default();
    };
    let start = operator.text_trimmed_range().start();
    let Some(report) = Resolver::new(db).suppliers_at(file, start) else {
        return PipeOperator::default();
    };

    // R finds the operator before it runs the input, but attach visibility
    // follows source offsets. In `{ library(magrittr); x } %>% f()`, the lookup
    // sees an attach that comes too late.
    let attaches_in_input = file.attaches_within(db, input.syntax().text_trimmed_range());

    let is_magrittr = !attaches_in_input &&
        !report.uncertain_attach &&
        !report.paths.is_empty() &&
        report.paths.iter().all(|path| ends_at_magrittr(db, path)) &&
        !report
            .packages
            .iter()
            .any(|package| has_unreadable_exports(db, *package));
    PipeOperator {
        is_magrittr,
        packages: report.packages,
    }
}

/// Without a readable `NAMESPACE` or known export names, lookup can skip a
/// package that exports its own `%>%` and reach magrittr instead.
fn has_unreadable_exports(db: &dyn Db, package: Package) -> bool {
    package.export_names(db).is_none() && package.read_namespace(db).is_err()
}

/// Whether the declaration of magrittr's pipe is the only supplier on `path`
/// that can give the operator's value, and ends the path.
fn ends_at_magrittr<'db>(db: &'db dyn Db, path: &TypedSupplierPath<'db, Type<'db>>) -> bool {
    let mut suppliers = path
        .suppliers
        .iter()
        .filter(|supplier| supplier.outcome != SupplierOutcome::NonBinding);
    let (Some(supplier), None) = (suppliers.next(), suppliers.next()) else {
        return false;
    };
    let Type::Function(function) = supplier.value else {
        return false;
    };
    supplier.outcome == SupplierOutcome::EndsPath &&
        supplier
            .declared_by
            .is_some_and(|package| package.name(db) == "magrittr") &&
        function.is_shipped(db) &&
        function
            .declaration(db)
            .as_ref()
            .is_some_and(|declaration| declaration.is_magrittr_pipe())
}
