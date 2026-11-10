//! Completions for R on Oak's database.
//!
//! [recognize()] reads the syntax tree at the cursor and returns a
//! [CompletionContext], an owned value saying which kind of completion
//! applies and what is known about the cursor. Everything after recognition
//! reads that value and the database, never the tree.
//! [CompletionAnswer::new()] deduplicates and ranks completion candidates
//! into LSP items.

mod answer;
mod context;
mod name_usage;
mod recognize;
mod syntax;

pub use answer::Candidate;
pub use answer::Candidates;
pub use answer::CompletionAnswer;
pub use answer::Exactness;
pub use answer::Fit;
pub use answer::Incompleteness;
pub use answer::NameShape;
pub use answer::Origin;
pub use answer::Reach;
pub use answer::Relevance;
pub use answer::Source;
pub use context::CompletionContext;
pub use context::ContextKind;
pub use context::CursorFacts;
pub use context::Dispatch;
pub use context::ExtractOperator;
pub use context::GeneralContext;
pub use context::PipeSite;
pub use context::StringContext;
pub use context::StringSite;
pub use context::StringToken;
pub use context::SubsetOperator;
pub use context::SubsetSite;
pub use context::TypedText;
pub use name_usage::ArgumentsStatus;
pub use name_usage::NameUsage;
pub use name_usage::Reference;
pub use recognize::recognize;
