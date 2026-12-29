//! Builds the semantic index of one R file.
//!
//! [`build_index()`] scans a parsed file and returns its
//! [`SemanticIndex`](semantic_index::SemanticIndex). The index records scopes,
//! symbols, definitions and uses. It tracks which definitions can reach each
//! use through control flow.
//!
//! For calls such as `assign()`, `library()`, `source()` and `local()`, the
//! scan uses the resolved function's declaration to determine the call's
//! effects. It asks an [`ImportsResolver`] about imported functions, sourced
//! files and other bindings from outside the file.

/// Builds the [`SemanticIndex`](semantic_index::SemanticIndex) for one R file.
pub mod builder {
    pub use crate::semantic_index::builder::*;
}
pub mod declaration;
pub mod effects;
#[cfg(feature = "testing")]
pub mod fuzz;
pub mod magrittr;
pub mod name_set;
pub mod replacement;
pub mod resolver;
pub mod semantic_index;
pub mod signature;
pub mod source_operation;
pub mod stubs;
pub mod use_def_map;
pub mod value;
pub mod value_eval;

pub use builder::build_index;
pub use declaration::Declaration;
pub use effects::Effects;
pub use effects::ResolvedArgumentEffects;
pub use resolver::ExportFact;
pub use resolver::ExportWrites;
pub use resolver::ImportsResolver;
pub use resolver::NoopImportsResolver;
pub use resolver::SourceContext;
pub use resolver::SourceMiss;
pub use resolver::SourceResolution;
pub use resolver::WriteKinds;
pub use semantic_index::DefinitionId;
pub use semantic_index::ScopeId;
pub use semantic_index::ScopedUseId;
pub use semantic_index::UseId;
