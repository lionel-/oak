//! Completions for R on Oak's database.
//!
//! [completions()] answers a request in three stages. [recognize()] reads the
//! syntax tree at the cursor and returns a [CompletionContext] with owned
//! text, ranges and cursor facts. Where a name would supply an argument, it
//! also looks up the callee to decide whether a function completes as a name or
//! a call. [candidates()] selects item sources from the context. Sources read
//! the context and database queries, not syntax nodes.
//! [CompletionAnswer::new()] deduplicates and ranks the candidates into LSP
//! items.

mod answer;
mod completions;
mod context;
mod documentation;
mod enclosing_call;
mod item;
mod name_usage;
mod recognize;
mod sources;
mod symbol;
mod syntax;

pub use answer::Candidate;
pub use answer::Candidates;
pub use answer::CompletionAnswer;
pub use answer::DocumentedItem;
pub use answer::Exactness;
pub use answer::Fit;
pub use answer::ItemDocumentation;
pub use answer::NameShape;
pub use answer::Origin;
pub use answer::Reach;
pub use answer::Relevance;
pub use answer::RetryReasons;
pub use answer::Source;
pub use completions::CompletionOptions;
pub use completions::candidates;
pub use completions::completions;
pub use completions::find_item;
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
pub use documentation::DocumentationRoute;
pub use documentation::PackageDocumentation;
pub use enclosing_call::EnclosingCall;
pub use item::CompletionData;
pub use item::ItemBuilder;
pub use item::ResolveRequest;
pub use name_usage::ArgumentsStatus;
pub use name_usage::NameUsage;
pub use name_usage::Reference;
pub use oak_ide::CalleeTopic;
pub use recognize::recognize;
