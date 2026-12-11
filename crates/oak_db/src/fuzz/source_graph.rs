//! Models the file-level dependency graph that `source()` calls and loaders
//! create, so generators and mutations can close or break a cycle on purpose
//! instead of by chance.
//!
//! A file depends on each file it sources and on each file its loader runs
//! before it. The second kind matters because a `source()` call from an
//! earlier collation member to a later one closes a cycle that no `source()`
//! path shows: the later file's analysis reads the earlier file's definitions.
//!
//! Only top-level `source()` and `tar_source()` calls whose path names a file
//! of the same owner count as edges. Directory sources, nested calls, and
//! unresolvable paths are left out, so the graph can miss a cycle that runs
//! through them. Generated drafts only use top-level file sources.

use oak_semantic::effects::fuzz::EffectRecipe;
use oak_semantic::effects::fuzz::SourceProvider;
use oak_semantic::fuzz::Program;
use oak_semantic::fuzz::Stmt;

use crate::fuzz::spec::is_collation_member;
use crate::fuzz::spec::Owner;
use crate::fuzz::spec::WorkspaceSpec;

/// Package-relative directory of a package's `inst/app/` Shiny app.
const INST_APP: &str = "inst/app/";

const SHINY_ENTRIES: [&str; 3] = ["app.R", "ui.R", "server.R"];

/// Successor lists indexed by file position.
pub(super) struct SourceGraph {
    successors: Vec<Vec<usize>>,
}

impl SourceGraph {
    /// Builds the graph over `files`, each given as its owner, its path
    /// relative to that owner's root, and its program.
    pub(super) fn new(files: &[(Owner, &str, &Program)]) -> SourceGraph {
        let placed: Vec<(Owner, &str)> = files
            .iter()
            .map(|(owner, path, _)| (*owner, *path))
            .collect();
        let keys = load_keys(&placed);

        let successors = files
            .iter()
            .enumerate()
            .map(|(index, (owner, _, program))| {
                let sourced = program
                    .statements
                    .iter()
                    .filter_map(source_file_target)
                    .filter_map(|target| {
                        files
                            .iter()
                            .position(|(other, path, _)| other == owner && *path == target)
                    });
                let loaded_first = (0..files.len()).filter(|&earlier| {
                    files[earlier].0 == *owner && runs_before(&keys[earlier], &keys[index])
                });
                sourced.chain(loaded_first).collect()
            })
            .collect();
        SourceGraph { successors }
    }

    #[cfg(test)]
    pub(super) fn from_edges(files: usize, edges: &[(usize, usize)]) -> SourceGraph {
        let mut successors = vec![Vec::new(); files];
        for &(from, to) in edges {
            successors[from].push(to);
        }
        SourceGraph { successors }
    }

    pub(super) fn of_spec(spec: &WorkspaceSpec) -> SourceGraph {
        let files: Vec<(Owner, &str, &Program)> = spec
            .files
            .iter()
            .map(|file| (file.owner, file.path.as_str(), &file.program))
            .collect();
        SourceGraph::new(&files)
    }

    /// Whether `to` is reachable from `from` through at least one edge.
    pub(super) fn reaches(&self, from: usize, to: usize) -> bool {
        let mut seen = vec![false; self.successors.len()];
        let mut stack: Vec<usize> = self.successors[from].clone();
        while let Some(file) = stack.pop() {
            if file == to {
                return true;
            }
            if seen[file] {
                continue;
            }
            seen[file] = true;
            stack.extend(&self.successors[file]);
        }
        false
    }

    /// Whether an edge `from -> to`, present or not, lies on a cycle.
    pub(super) fn closes_cycle(&self, from: usize, to: usize) -> bool {
        from == to || self.reaches(to, from)
    }

    pub(super) fn is_cyclic(&self) -> bool {
        (0..self.successors.len()).any(|file| self.reaches(file, file))
    }

    /// New `source()` edges `(sourcing, target)` that close a cycle along an
    /// existing path `target -> ... -> sourcing`. Pairs where `sourcing`
    /// already depends on `target` directly are excluded, since the edge would
    /// add no cycle.
    pub(super) fn back_edges(&self) -> Vec<(usize, usize)> {
        let files = self.successors.len();
        let mut out = Vec::new();
        for target in 0..files {
            for sourcing in 0..files {
                if self.successors[sourcing].contains(&target) {
                    continue;
                }
                if self.reaches(target, sourcing) {
                    out.push((sourcing, target));
                }
            }
        }
        out
    }
}

/// The path of a top-level statement that sources one file, if any. Directory
/// providers are excluded because one call can reach several files.
pub(super) fn source_file_target(stmt: &Stmt) -> Option<&str> {
    match stmt {
        Stmt::Effect {
            recipe:
                EffectRecipe::Source {
                    path,
                    provider: SourceProvider::File | SourceProvider::FileOrDir,
                },
            ..
        } => Some(path),
        _ => None,
    }
}

/// Each file's position in a total order that extends every loader's order,
/// with files no loader runs placed last by index. Orienting each `source()`
/// edge from a later to an earlier position keeps a graph acyclic, loader
/// dependencies included.
pub(super) fn load_order(files: &[(Owner, &str)]) -> Vec<usize> {
    let keys = load_keys(files);
    let mut sorted: Vec<usize> = (0..files.len()).collect();
    sorted.sort_by_key(|&index| match keys[index] {
        Some((tier, name)) => (tier, name, index),
        None => (u8::MAX, "", index),
    });
    let mut positions = vec![0; files.len()];
    for (position, index) in sorted.into_iter().enumerate() {
        positions[index] = position;
    }
    positions
}

type LoadKey<'a> = Option<(u8, &'a str)>;

fn runs_before(earlier: &LoadKey<'_>, later: &LoadKey<'_>) -> bool {
    match (earlier, later) {
        (Some(earlier), Some(later)) => earlier < later,
        _ => false,
    }
}

/// Orders each file among the files of its owner that a loader runs before
/// it. Package collation runs `R/` members by name. testthat runs the
/// collation, then `helper*.R` and `setup*.R` by name, then the other direct
/// `tests/testthat/` files. A Shiny app, recognized by an entry file at the
/// script root or in a package's `inst/app/`, runs `global.R`, then `R/` files
/// by name, then its entry files. `None` for files no loader runs with
/// others, such as plain workspace scripts.
///
/// Keys are compared across loaders and across files one loader keeps apart,
/// like two testthat test files. The extra dependencies are acyclic, since
/// keys are totally ordered, and only make a `source()` edge look like it
/// closes a cycle when it would not.
fn load_keys<'a>(files: &[(Owner, &'a str)]) -> Vec<LoadKey<'a>> {
    files
        .iter()
        .map(|&(owner, path)| {
            let shiny_prefix = match owner {
                Owner::Script => "",
                Owner::Package(_) => INST_APP,
            };
            let shiny = files.iter().any(|&(other, other_path)| {
                other == owner &&
                    other_path
                        .strip_prefix(shiny_prefix)
                        .is_some_and(|name| SHINY_ENTRIES.contains(&name))
            });
            load_key(owner, path, shiny.then_some(shiny_prefix))
        })
        .collect()
}

fn load_key<'a>(owner: Owner, path: &'a str, shiny_prefix: Option<&str>) -> LoadKey<'a> {
    if let Some(name) = shiny_prefix.and_then(|prefix| path.strip_prefix(prefix)) {
        if name == "global.R" {
            return Some((0, name));
        }
        if name.starts_with("R/") {
            return Some((1, name));
        }
        if SHINY_ENTRIES.contains(&name) {
            return Some((2, name));
        }
    }
    match owner {
        Owner::Script => None,
        Owner::Package(_) => {
            if is_collation_member(path) {
                return Some((0, path));
            }
            let name = path.strip_prefix("tests/testthat/")?;
            if name.contains('/') {
                return None;
            }
            if name.starts_with("helper") || name.starts_with("setup") {
                Some((1, name))
            } else {
                Some((2, name))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz::build::binding;
    use crate::fuzz::build::source;
    use crate::fuzz::spec::PackageId;

    fn program(statements: Vec<Stmt>) -> Program {
        Program { statements }
    }

    fn graph(owner: Owner, paths: &[&str], programs: &[Program]) -> SourceGraph {
        let files: Vec<(Owner, &str, &Program)> = programs
            .iter()
            .enumerate()
            .map(|(index, program)| (owner, paths[index], program))
            .collect();
        SourceGraph::new(&files)
    }

    #[test]
    fn test_chain_is_acyclic_and_offers_back_edges_along_its_path() {
        let programs = [
            program(vec![source("b.R"), binding("x")]),
            program(vec![source("c.R")]),
            program(vec![]),
        ];
        let graph = graph(Owner::Script, &["a.R", "b.R", "c.R"], &programs);

        assert!(!graph.is_cyclic());
        assert!(graph.reaches(0, 2));
        assert!(!graph.reaches(2, 0));
        assert!(!graph.closes_cycle(0, 1));
        assert!(graph.closes_cycle(2, 0));
        assert!(graph.closes_cycle(1, 1));
        assert_eq!(graph.back_edges(), vec![(1, 0), (2, 0), (2, 1)]);
    }

    #[test]
    fn test_mutual_sources_form_a_cycle() {
        let programs = [
            program(vec![source("b.R")]),
            program(vec![source("a.R")]),
            program(vec![source("missing.R")]),
        ];
        let graph = graph(Owner::Script, &["a.R", "b.R", "c.R"], &programs);

        assert!(graph.is_cyclic());
        assert!(graph.closes_cycle(0, 1));
        assert!(!graph.closes_cycle(2, 0));
        assert_eq!(graph.back_edges(), vec![(0, 0), (1, 1)]);
    }

    /// `R/b.R` runs after `R/a.R` in the collation, so `R/a.R` sourcing it
    /// closes a cycle, while `R/b.R` sourcing `R/a.R` does not.
    #[test]
    fn test_collation_order_adds_dependencies() {
        let owner = Owner::Package(PackageId(0));
        let paths = ["R/a.R", "R/b.R", "inst/sub/c.R"];

        let forward = [
            program(vec![source("R/b.R")]),
            program(vec![]),
            program(vec![]),
        ];
        assert!(graph(owner, &paths, &forward).is_cyclic());

        let backward = [
            program(vec![]),
            program(vec![source("R/a.R")]),
            program(vec![]),
        ];
        let graph = graph(owner, &paths, &backward);
        assert!(!graph.is_cyclic());
        assert!(graph.closes_cycle(0, 1));
        assert!(!graph.closes_cycle(2, 0));
    }

    #[test]
    fn test_load_order_follows_testthat_and_shiny_loaders() {
        let owner = Owner::Package(PackageId(0));
        let testthat = [
            (owner, "R/a.R"),
            (owner, "tests/testthat/helper-b.R"),
            (owner, "tests/testthat/test-c.R"),
            (owner, "tests/testthat/helper-d.R"),
            (owner, "tests/testthat/sub/e.R"),
        ];
        assert_eq!(load_order(&testthat), vec![0, 1, 3, 2, 4]);

        let shiny = [
            (Owner::Script, "app.R"),
            (Owner::Script, "global.R"),
            (Owner::Script, "R/c.R"),
            (Owner::Script, "R/b.R"),
        ];
        assert_eq!(load_order(&shiny), vec![3, 0, 2, 1]);

        let plain = [(Owner::Script, "b.R"), (Owner::Script, "a.R")];
        assert_eq!(load_order(&plain), vec![0, 1]);
    }
}
