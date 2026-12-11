//! Cycles in a workspace spec's model, judged from the spec alone.
//!
//! The model over-approximates some cycles and misses others: loader order
//! adds edges that a query's closure may not traverse, and directory and
//! nested sources are left out (see [`SourceGraph`]). Callers use it to
//! classify comparisons, not to predict recovery.

use crate::fuzz::source_graph::SourceGraph;
use crate::fuzz::spec::WorkspaceSpec;

/// Whether the spec models a cycle: a `source()` or loader-order cycle among
/// its files, a `(package, name)` re-export chain that revisits a package, or
/// a `Depends:` cycle.
pub(super) fn model_cyclic(spec: &WorkspaceSpec) -> bool {
    SourceGraph::of_spec(spec).is_cyclic() || reexport_cyclic(spec) || depends_cyclic(spec)
}

/// Re-exports of different names never continue each other's chain, so each
/// name gets its own graph.
fn reexport_cyclic(spec: &WorkspaceSpec) -> bool {
    let mut names: Vec<&str> = spec
        .packages
        .iter()
        .flat_map(|package| &package.reexports)
        .map(|reexport| reexport.name.as_str())
        .collect();
    names.sort_unstable();
    names.dedup();

    names.into_iter().any(|name| {
        let edges: Vec<(&str, &str)> = spec
            .packages
            .iter()
            .flat_map(|package| {
                package
                    .reexports
                    .iter()
                    .filter(move |reexport| reexport.name == name)
                    .map(move |reexport| (package.name.as_str(), reexport.from.as_str()))
            })
            .collect();
        cyclic(&edges)
    })
}

fn depends_cyclic(spec: &WorkspaceSpec) -> bool {
    let edges: Vec<(&str, &str)> = spec
        .depends
        .iter()
        .flat_map(|(package, depends)| {
            depends
                .iter()
                .map(move |dependency| (package.as_str(), dependency.as_str()))
        })
        .collect();
    cyclic(&edges)
}

/// Whether the directed graph of named nodes given by `edges` has a cycle.
fn cyclic(edges: &[(&str, &str)]) -> bool {
    let mut nodes: Vec<&str> = edges.iter().flat_map(|&(from, to)| [from, to]).collect();
    nodes.sort_unstable();
    nodes.dedup();

    let index = |node: &str| match nodes.binary_search(&node) {
        Ok(index) => index,
        Err(_) => panic!("harness bug: `{node}` is not a node of its own edges"),
    };
    let indexed: Vec<(usize, usize)> = edges
        .iter()
        .map(|&(from, to)| (index(from), index(to)))
        .collect();
    SourceGraph::from_edges(nodes.len(), &indexed).is_cyclic()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cyclic_names() {
        assert!(!cyclic(&[]));
        assert!(!cyclic(&[("a", "b"), ("b", "c"), ("a", "c")]));
        assert!(cyclic(&[("a", "a")]));
        assert!(cyclic(&[("a", "b"), ("c", "a"), ("b", "c")]));
    }
}
