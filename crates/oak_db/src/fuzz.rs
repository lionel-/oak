//! Exercises Salsa queries across mutated workspaces and edit histories.
//!
//! Each selected query must complete without panicking or hanging. Recovery
//! firings provide context but do not identify Salsa's repeated key. The generic
//! runner does not compare query results with expected values.
//!
//! See `crates/oak_db/fuzz/README.md` for commands, CI budgets, corpus
//! maintenance, and failure replay. This module describes query coverage.
//!
//! `seed_corpus()` supplies fixed starting scenarios, and `ScenarioMutator`
//! mutates them. The test suite replays shrunken failures so the trace, panic
//! location, and artifact describe the same scenario. Save it as an explicit
//! `Scenario` test.
//!
//! # Coverage
//!
//! `Query` has 32 variants, selected from tracked queries in the Salsa
//! inventory and untracked position-specific methods.
//! It includes production roots such as `diagnostics()`, `imports()`,
//! `imports_at()` and `suppliers_at()` at a cursor and at a lazy use,
//! the untyped probes `resolve_at()`, `resolve_variable_at()` and
//! `resolve_uses_of()`, `used_packages()`,
//! `sourced_by()`, and the completion sources `visible_names_at()` and
//! `Package::names()`. The fuzzer exercises all nine workspace aggregates,
//! including `workspace_analysis_limit()`, `deferred_reload_groups()` and
//! `private_callers_by_target()`. It also tests
//! cold entry into the nine queries with `cycle_result` handlers, including
//! `Package::resolve()`.
//!
//! `File::untyped_callee_domains()` runs through fetch demand, not as a
//! separate `Query`. The type inference readers in
//! `oak_semantic` cannot be `Query` variants, since `oak_semantic` depends on `oak_db`.
//! `oak_semantic` probes them itself at every checkpoint through [`probe`].
//!
//! Mutation reaches every `EffectRecipe` variant, both invocation forms, and
//! all three `SourceProvider` variants, including an effect escaped through a
//! `bquote()` hole. Renaming changes one definition or use at a time, including
//! names declared by `NAMESPACE`, so an export or re-export chain can become
//! unresolved. It also reaches `Package::resolve()` both directly through
//! `Query::PackageResolve` and indirectly through a consumer's `library()`
//! attach or a package's own `importFrom`, across acyclic chains, mutual
//! re-export cycles, and effect-name shadowing through `package_binding()`.
//!
//! About half of each seed corpus starts cyclic: four cyclic source motifs,
//! rotated across seeds so every cyclic shape takes every position within five
//! seeds, two of them paired with the re-export cycle and its matching cold
//! entry, plus a loader cycle. The acyclic motifs give the fresh-database
//! oracle checkpoints to compare, and histories usually break an initial
//! source cycle, so later checkpoints compare again. `seed_corpus()` assigns
//! motifs and package layers by position so unrelated changes to random draws
//! cannot remove that coverage. Generated histories and mutations also close a
//! cycle along an existing `source()` path or break one on purpose, while
//! random edge toggles in an acyclic draft never close one.
//!
//! Generated bindings draw from a value palette: numbers, strings, logicals
//! with `NA`, `NULL`, `c()` folds, and reads of other generated bindings,
//! which can flow constants across `source()` edges. Files also rebind names
//! through `x[1] <-`, `names(x) <-`, `if` statements whose two branches
//! bind the same name, and `for` and `while` loops that fold a name's
//! previous value into it. The value scan folds only `c()`, so the palette has
//! no other call. An `if` or a loop is a leaf for mutation slots: its branches
//! or body hold only statements without blocks or effects.
//!
//! A loop's binding reads itself, which `oak_semantic` infers as a fixpoint.
//! Two shapes make bindings of two files read each other without a `source()`
//! cycle, so no `oak_db` cycle handler fires: the double-source motif binds
//! the sourcing file's value between its two calls, and a value cycle drafted
//! in every seed binds a Shiny `app.R`'s value before it sources an `R/` file
//! that the loader also runs first. Named cases pin both shapes.
//! Histories and a mutation step also rewrite one constant without touching
//! any name, so value queries change while queries over names can cut off
//! early.
//!
//! Package-owned `R/*.R` files form the loadable collation, while its remaining
//! files are standalone scripts. A motif-position layout rotation ensures every
//! seed corpus contains a `tests/testthat/` workspace whose test files testthat
//! loads after the package collation, and a Shiny app whose `app.R` marker
//! toggle moves its `R/` siblings between autoload members and plain scripts.
//! An independent rotation covers Shiny-specific detection: disabled `R/`
//! autoload, paired `ui.R` and `server.R` entries, package `inst/app/`, and a
//! nested `R/app.R`. A third rotation covers testthat support ordering and
//! exclusions: `setup*.R`, `teardown*.R`, and nested files.
//!
//! `DESCRIPTION` files are served through a map-backed `FileReader`.
//! A named fixture covers a direct `R/` child that `Collate:` excludes from the
//! package namespace, leaving it a standalone script; the generator does not
//! yet draw this layout.
//!
//! Library packages can declare `exportPattern()` and receive host export-name
//! facts. Histories can record ingestion or failure and toggle whether facts may
//! be computed. The fresh-database oracle compares `visible_names_at()` as well
//! as definition lists, including lookup order, blocking, and `incomplete`, and
//! compares supplier reports, variable lookups, resolved uses, and
//! `File::export_values()`.
//!
//! Scenarios give installed, library, and workspace packages `Depends:` fields
//! to exercise dependency attachment through chains, cycles, and uninstalled
//! names. Histories edit these lists and can create or remove an installed or
//! library package's `DESCRIPTION`, changing its content-derived description
//! revision.
//!
//! Histories of a re-export cycle draft, and a mutation step on any scenario,
//! remove a package's re-export of a name through the package's `NAMESPACE`
//! input. That breaks a re-export cycle in the metadata itself, so the
//! oracle compares the former cycle's reader after the edited database drops
//! its `Package::resolve()` fallback. Library-owned sources, `import()` bulk
//! imports, file renaming, edits to `Collate:`, other `NAMESPACE` edits, and
//! other revision changes are excluded.
//!
//! Only `Query` variants are cold entries. Layout queries such as
//! `collation_siblings()`, `source_dir_scripts()`, and `shiny_autoload()` accept
//! `&dyn SourceDb`, so they cannot call a recursive semantic query or become a
//! Salsa repeated key. Add one as an entry only if it declares or reaches a
//! `cycle_result` handler.
//!
//! [`classify_in_package()`]: crate::classify_in_package

mod artifact;
mod budgets;
mod build;
mod choose;
pub(crate) mod corpus;
mod driver;
mod generate;
mod limits;
mod mutate;
pub(crate) mod oracle;
mod panics;
pub mod probe;
mod run;
mod scenario;
mod source_graph;
mod spec;
mod targets;
mod traversal;

pub use driver::execute_json;
pub use driver::mutate_json;
#[cfg(test)]
pub(crate) use generate::seed_corpus;
#[cfg(test)]
pub(crate) use mutate::ScenarioMutator;
// Keep direct `World` access for regression assertions. External callers run
// whole scenarios so extra queries cannot warm the database before the cold entry.
#[cfg(test)]
pub(crate) use run::start;
#[cfg(test)]
pub(crate) use run::Answer;
pub use run::Runner;
#[cfg(test)]
pub(crate) use run::Unobserved;
#[cfg(test)]
pub(crate) use run::World;
#[cfg(test)]
pub(crate) use scenario::Scenario;
#[cfg(test)]
pub(crate) use spec::FileId;
#[cfg(test)]
pub(crate) use spec::PackageId;
#[cfg(test)]
pub(crate) use spec::WorkspaceSpec;
