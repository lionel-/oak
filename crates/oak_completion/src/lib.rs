//! Completions for R on Oak's database.
//!
//! [recognize()] reads the syntax tree at the cursor and returns a
//! [CompletionContext], an owned value saying which kind of completion
//! applies and what is known about the cursor. Everything after recognition
//! reads that value and the database, never the tree.

mod context;
mod name_usage;
mod recognize;
mod syntax;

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
