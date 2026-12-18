use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::Loader;

use crate::Diagnostic;
use crate::DiagnosticKind;

/// Anchor at the file start because cycle records carry no source range.
///
/// Report every participant. Recovery rebuilds without cross-file resolution,
/// so we can't identify the exact source call or effect that formed the cycle.
pub(crate) fn report(loader: Option<Loader>) -> Diagnostic {
    let cause = match loader {
        Some(loader) => {
            let (name, loads) = describe(loader);
            format!(
                "{name} already loads {loads}. Check for a `source()` call that loads one of them again."
            )
        },
        None => {
            "Check for files that source each other or load a file that already runs automatically."
                .to_string()
        },
    };

    Diagnostic::new(
        DiagnosticKind::SourceCycle,
        format!(
            "This file is part of a loading cycle.\n{cause}\nOak may miss definitions from other files."
        ),
        TextRange::empty(TextSize::from(0)),
        Vec::new(),
    )
}

/// The loader as a sentence subject, and what completes "<subject> already
/// loads <what>".
fn describe(loader: Loader) -> (&'static str, &'static str) {
    match loader {
        Loader::Package => ("The package", "its `R/` files in collation order"),
        Loader::Notebook => ("This notebook", "its cells in document order"),
        Loader::ShinyApp => (
            "This Shiny app",
            "its `global.R` and `R/` files through `shiny::loadSupport()`",
        ),
        Loader::Testthat => ("testthat", "`helper*.R` and `setup*.R` before your tests"),
    }
}
