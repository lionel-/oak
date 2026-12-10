//! Control cases for name lookup across `source()` calls in scripts.

use std::fs;
use std::path::Path;

use aether_path::FilePath;
use criterion::measurement::WallTime;
use criterion::BatchSize;
use criterion::BenchmarkGroup;
use oak_db::workspace_files;
use oak_db::OakDatabase;
use oak_lsp::harness::LspHarness;
use oak_source::SourceCache;

use super::build_script_world;
use super::corpus::read_source;
use super::corpus::scan_workspace;
use super::corpus::Fixtures;
use super::NameCheck;
use super::SCRIPT;

#[derive(Clone, Copy)]
enum Graph {
    FanIn(usize),
    Repeated(usize),
    Chain(usize),
    Lattice(usize),
    FanOut(usize),
}

const CASES: [(&str, Graph); 10] = [
    ("gin50", Graph::FanIn(50)),
    ("gin3", Graph::FanIn(3)),
    ("grep50", Graph::Repeated(50)),
    ("grep3", Graph::Repeated(3)),
    ("gdep20", Graph::Chain(20)),
    ("gdep3", Graph::Chain(3)),
    ("glat4", Graph::Lattice(4)),
    ("glat2", Graph::Lattice(2)),
    ("gout50", Graph::FanOut(50)),
    ("gout3", Graph::FanOut(3)),
];

pub(super) fn bench(
    group: &mut BenchmarkGroup<'_, WallTime>,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    for (id, _) in CASES {
        let workspace = fixtures.root.join(id);
        let source = read_source(&workspace.join(SCRIPT));
        let setup = || {
            build_script_world(
                fixtures,
                cache,
                workspace.clone(),
                &source,
                NameCheck::Facts,
            )
            .unwrap_or_else(|err| panic!("Can't prepare {id}: {err:?}"))
        };
        let diagnose = |world: &LspHarness, target: &FilePath| {
            world
                .diagnose(target, world.snapshot())
                .unwrap_or_else(|err| panic!("Can't diagnose {id}: {err:?}"))
        };
        group.bench_function(format!("{id}.cold"), |bencher| {
            bencher.iter_batched_ref(
                setup,
                |(world, target)| diagnose(world, target),
                BatchSize::PerIteration,
            );
        });
        group.bench_function(format!("{id}.warm"), |bencher| {
            let (world, target) = setup();
            // A disabled fact-based name check would make these timings misleading.
            assert!(diagnose(&world, &target).iter().any(
                |diagnostic| diagnostic.message == "No symbol named 'graph_unbound' in scope."
            ));
            bencher.iter(|| diagnose(&world, &target));
        });
    }
}

pub(super) fn populate(fixtures: &Fixtures) -> anyhow::Result<()> {
    for (id, graph) in CASES {
        let workspace = fixtures.root.join(id);
        if workspace.exists() {
            fs::remove_dir_all(&workspace)?;
        }
        fs::create_dir_all(&workspace)?;
        write_graph(&workspace, graph)?;

        // Check the scanner sees the edges, not just the open target buffer.
        // Use a separate database so these checks don't warm the cold cases.
        let mut db = OakDatabase::new();
        scan_workspace(&mut db, workspace);
        let resolved = workspace_files(&db)
            .iter()
            .flat_map(|file| file.source_sites(&db))
            .filter(|site| site.target().is_some())
            .count();
        let expected = match graph {
            Graph::FanIn(n) | Graph::Repeated(n) | Graph::Chain(n) | Graph::FanOut(n) => n,
            Graph::Lattice(levels) => (levels - 1) * 9 + 3,
        };
        assert_eq!(resolved, expected, "{id}");
    }
    Ok(())
}

fn write_graph(workspace: &Path, graph: Graph) -> anyhow::Result<()> {
    let mut target = String::new();
    let source_target = format!("source(\"{SCRIPT}\")\n");
    match graph {
        Graph::FanIn(files) => {
            for file in 0..files {
                let mut script = bindings(file, files);
                script.push_str(&source_target);
                fs::write(workspace.join(format!("caller{file}.R")), script)?;
            }
        },
        Graph::Repeated(calls) => {
            let mut script = bindings(0, 1);
            script.push_str("library(cli)\n");
            for call in 0..calls {
                script.push_str(&format!("shared_value <- {call}L\n{source_target}"));
            }
            fs::write(workspace.join("caller.R"), script)?;
        },
        Graph::Chain(depth) => {
            for level in 0..depth {
                let mut script = bindings(level, depth);
                if level + 1 == depth {
                    script.push_str(&source_target);
                } else {
                    script.push_str(&format!("source(\"level{}.R\")\n", level + 1));
                }
                fs::write(workspace.join(format!("level{level}.R")), script)?;
            }
        },
        Graph::Lattice(levels) => {
            for level in 0..levels {
                for file in 0..3 {
                    let mut script = bindings(3 * level + file, 3 * levels);
                    if level + 1 == levels {
                        script.push_str(&source_target);
                    } else {
                        for next in 0..3 {
                            script.push_str(&format!("source(\"level{}-{next}.R\")\n", level + 1));
                        }
                    }
                    fs::write(workspace.join(format!("level{level}-{file}.R")), script)?;
                }
            }
        },
        Graph::FanOut(files) => {
            for file in 0..files {
                let name = format!("child{file}.R");
                fs::write(workspace.join(&name), bindings(file, files))?;
                target.push_str(&format!("source(\"{name}\")\n"));
            }
        },
    }
    target.push_str("target_value <- 1L\nprobe <- function() graph_unbound\n");
    for block in 0..NAMES {
        target.push_str(&format!(
            "shared_value + target_value + outer_{block}\n\
             glue(\"item\")\n\
             f_{block} <- function(x) {{\n\
             \x20 abs(x) + outer_{block} + target_value + shared_value\n\
             \x20 cli_text(\"item\")\n\
             }}\n"
        ));
    }
    fs::write(workspace.join(SCRIPT), target)?;
    Ok(())
}

const NAMES: usize = 60;

/// Distribute the same names among the scripts in either twin.
fn bindings(slot: usize, slots: usize) -> String {
    let package = ["glue", "cli"][slot % 2];
    let mut script = format!("library({package})\nshared_value <- {slot}L\n");
    for name in (slot..NAMES).step_by(slots) {
        script.push_str(&format!("outer_{name} <- {name}L\n"));
    }
    script
}
