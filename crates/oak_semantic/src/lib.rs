//! Typed questions about an R file, answered lazily over the finished semantic
//! index.
//!
//! [`SemanticModel`] gives the inferred types of expressions and call heads.
//! [`Resolver`] finds the bindings a name can refer to, using types to decide
//! which lookups apply and where they stop.
//!
//! The eager layers (`oak_index`, `oak_db`) never read these types. This
//! crate consumes semantic information through `oak_db`. Per-scope queries
//! isolate some reads from unrelated index changes, while definition and
//! scope accessors can still read the whole index.

mod display;
mod events;
mod forwarding;
mod infer;
mod length;
mod place;
mod place_load;
mod printer;
mod resolver;
mod semantic_model;
mod types;
mod union;
#[cfg(feature = "testing")]
mod value_trace;

#[cfg(test)]
mod tests;

pub use display::DisplayType;
pub use forwarding::CompleteRoute;
pub use forwarding::ForwardedCall;
pub use forwarding::ForwardingLookup;
pub use forwarding::ForwardingSite;
pub use forwarding::ReceiverMatch;
pub use forwarding::Substitution;
pub use forwarding::Unresolved;
pub use forwarding::WrapperMatch;
pub use length::Length;
pub use printer::print_types;
#[cfg(feature = "testing")]
pub use resolver::assert_lookup_paths;
pub use resolver::ResolvedCursor;
pub use resolver::ResolvedName;
pub use resolver::ResolvedUse;
pub use resolver::ResolvedVariable;
pub use resolver::Resolver;
pub use semantic_model::SemanticModel;
pub use types::AtomicKind;
pub use types::AtomicType;
pub use types::DivergentType;
pub use types::LiteralType;
pub use types::Type;
pub use union::UnionType;
#[cfg(feature = "testing")]
pub use value_trace::value_steps;
