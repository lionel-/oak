//! Cycles in a workspace spec's model, judged from the spec alone.
//!
//! [`model_cyclic()`] over-approximates some cycles and misses others: loader
//! order adds edges that a query's closure may not traverse, and directory and
//! nested sources are left out (see [`SourceGraph`]). It classifies
//! comparisons and predicts no recovery. [`resolves_on_library_cycle()`]
//! covers one narrow shape whose answer is known exactly.

use crate::fuzz::source_graph::SourceGraph;
use crate::fuzz::spec::PackageId;
use crate::fuzz::spec::PackageKind;
use crate::fuzz::spec::PackageSpec;
use crate::fuzz::spec::WorkspaceSpec;

/// Whether the spec models a cycle: a `source()` or loader-order cycle among
/// its files, a `(package, name)` re-export chain that revisits a package, or
/// a `Depends:` cycle.
pub(super) fn model_cyclic(spec: &WorkspaceSpec) -> bool {
    SourceGraph::of_spec(spec).is_cyclic() || reexport_cyclic(spec) || depends_cyclic(spec)
}

/// Whether resolving `name` in `package` lands on a re-export cycle among
/// library packages, so `Package::resolve()` must answer no definitions,
/// recovery or not. That holds when every package reachable from `package`
/// through re-exports of `name` is a modeled `Library`, which owns no files
/// and so binds nothing, and those re-exports form a cycle. The generator's
/// `PackageLayer::Cycle` builds this shape, and mutation can keep or break it.
///
/// A re-export source that names no package, a workspace package, or a name
/// that several packages share makes the answer depend on more than the
/// cycle, so it disqualifies the query.
pub(super) fn resolves_on_library_cycle(
    spec: &WorkspaceSpec,
    package: PackageId,
    name: &str,
) -> bool {
    let library = |package: &str| -> bool {
        let mut matches = spec
            .packages
            .iter()
            .filter(|candidate| candidate.name == package);
        let is_library =
            matches!(matches.next(), Some(found) if found.kind == PackageKind::Library);
        is_library &&
            matches.next().is_none() &&
            !spec.installed.iter().any(|installed| installed == package)
    };

    let Some(start) = spec.packages.get(package.0) else {
        return false;
    };
    if !library(&start.name) {
        return false;
    }

    let mut edges: Vec<(&str, &str)> = Vec::new();
    let mut seen: Vec<&str> = vec![start.name.as_str()];
    let mut stack: Vec<&PackageSpec> = vec![start];
    while let Some(current) = stack.pop() {
        for reexport in current
            .reexports
            .iter()
            .filter(|reexport| reexport.name == name)
        {
            if !library(&reexport.from) {
                return false;
            }
            edges.push((current.name.as_str(), reexport.from.as_str()));
            if seen.contains(&reexport.from.as_str()) {
                continue;
            }
            seen.push(reexport.from.as_str());
            let Some(source) = spec
                .packages
                .iter()
                .find(|candidate| candidate.name == reexport.from)
            else {
                return false;
            };
            stack.push(source);
        }
    }
    cyclic(&edges)
}

/// Whether a `(package, name)` re-export chain revisits a package. Re-exports
/// of different names never continue each other's chain, so each name gets
/// its own graph.
pub(super) fn reexport_cyclic(spec: &WorkspaceSpec) -> bool {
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
    use crate::fuzz::spec::Reexport;

    fn package(name: &str, kind: PackageKind, reexports: &[(&str, &str)]) -> PackageSpec {
        PackageSpec {
            name: name.to_string(),
            kind,
            exports: vec!["exp_0".to_string()],
            reexports: reexports
                .iter()
                .map(|(name, from)| Reexport {
                    name: name.to_string(),
                    from: from.to_string(),
                })
                .collect(),
            collate: None,
            export_patterns: Vec::new(),
        }
    }

    fn packages(packages: Vec<PackageSpec>) -> WorkspaceSpec {
        WorkspaceSpec {
            installed: vec!["base".to_string()],
            packages,
            files: Vec::new(),
            facts: Default::default(),
            depends: Default::default(),
        }
    }

    #[test]
    fn test_a_library_reexport_cycle_qualifies_from_either_side() {
        let spec = packages(vec![
            package("lib0", PackageKind::Library, &[("exp_0", "lib1")]),
            package("lib1", PackageKind::Library, &[("exp_0", "lib0")]),
        ]);

        assert!(resolves_on_library_cycle(&spec, PackageId(0), "exp_0"));
        assert!(resolves_on_library_cycle(&spec, PackageId(1), "exp_0"));
        assert!(!resolves_on_library_cycle(&spec, PackageId(0), "exp_1"));
        assert!(model_cyclic(&spec));
    }

    #[test]
    fn test_a_chain_or_a_workspace_package_disqualifies() {
        let chain = packages(vec![
            package("lib0", PackageKind::Library, &[("exp_0", "lib1")]),
            package("lib1", PackageKind::Library, &[]),
        ]);
        assert!(!resolves_on_library_cycle(&chain, PackageId(0), "exp_0"));
        assert!(!model_cyclic(&chain));

        let through_workspace = packages(vec![
            package("mypkg", PackageKind::Workspace, &[("exp_0", "lib0")]),
            package("lib0", PackageKind::Library, &[("exp_0", "mypkg")]),
        ]);
        assert!(!resolves_on_library_cycle(
            &through_workspace,
            PackageId(1),
            "exp_0"
        ));

        let dangling = packages(vec![
            package("lib0", PackageKind::Library, &[("exp_0", "lib1")]),
            package("lib1", PackageKind::Library, &[
                ("exp_0", "lib0"),
                ("exp_0", "gone"),
            ]),
        ]);
        assert!(!resolves_on_library_cycle(&dangling, PackageId(0), "exp_0"));
    }

    #[test]
    fn test_cyclic_names() {
        assert!(!cyclic(&[]));
        assert!(!cyclic(&[("a", "b"), ("b", "c"), ("a", "c")]));
        assert!(cyclic(&[("a", "a")]));
        assert!(cyclic(&[("a", "b"), ("c", "a"), ("b", "c")]));
    }
}
