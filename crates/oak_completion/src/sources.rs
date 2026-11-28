//! Item sources read the context and database queries to build candidates.
//! [crate::completions::candidates()] selects which sources run.

pub(crate) mod argument_values;
pub(crate) mod file_paths;
pub(crate) mod formals;
pub(crate) mod keywords;
pub(crate) mod names;
pub(crate) mod namespace;
pub(crate) mod roxygen;
