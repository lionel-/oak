//! Cold and warm lookup work as the number of source calls or files grows.

use biome_rowan::TextSize;
use salsa::Setter;

use super::lookup_cost::measure;
use super::lookup_cost::Cost;
use super::lookup_cost::Reader;
use super::lookup_readers::install_library;
use super::lookup_readers::workspace_scripts;
use super::lookup_readers::Library;
use super::lookup_readers::P;
use super::lookup_readers::Q;
use super::lookup_readers::STATS;
use super::test_db::TestDb;
use crate::LookupCounts;

/// Each eager call adds a chain and a binding lookup at that call. Writes
/// between calls can change the binding, but not the number of calls visited.
#[test]
fn test_repeated_calls() {
    for between in ["", "other <- 1\n", "f <- 1\n"] {
        let fixture = |size, reader| {
            let calls = vec!["source('target.R')\n"; size].join(between);
            read(reader, &[("caller.R".into(), calls)], "f\n", &[], 2)
        };
        assert_linear(fixture, |_| {
            let warm = LookupCounts {
                step_evaluations: if between == "f <- 1\n" { 1 } else { 2 },
                alternative_chains: 1,
                source_call_bindings: 1,
                source_call_candidates: usize::from(between == "f <- 1\n"),
                file_layer_bindings: 1,
                ..LookupCounts::default()
            };
            [
                Cost {
                    work: LookupCounts {
                        source_call_views: 1,
                        load_contexts: 1,
                        ..warm
                    },
                    binding_at_source_call: 1,
                    ..Cost::default()
                },
                Cost {
                    work: warm,
                    ..Cost::default()
                },
            ]
        });
    }
}

/// As in `grep50.warm`, writes distinguish the calls, but every call
/// sees the same search-path tail. The caller and target each expand it once.
#[test]
fn test_repeated_calls_share_search_path_tail() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        P,
        Q,
        STATS,
        ("base", "export(library, source)", None, ""),
    ]);
    let calls = "x <- 1\nsource('target.R')\n".repeat(50);
    let caller = format!("library(p)\nlibrary(q)\n{calls}");
    let target = workspace_scripts(&mut db, &[("caller.R", &caller), ("target.R", "x\n")])[1];
    let offset = TextSize::from(0);
    measure(&db, target, Reader::Report, offset);
    let warm = measure(&db, target, Reader::Report, offset);
    assert_eq!(warm.work.alternative_chains, 51);
    assert_eq!(warm.work.source_call_bindings, 50);
    assert_eq!(warm.work.tail_expansions, 2);

    // A filter inside the chain hides the tail's length from `collect`,
    // making each five-layer vector grow to eight slots.
    for (_, layers) in target.lookup_alternatives_at(&db, offset, false, true) {
        assert_eq!(layers.len(), 5);
        assert_eq!(layers.capacity(), layers.len());
    }
}

/// Each caller adds a file layer and a package layer. Eager reads see the
/// bindings at the call; function bodies also check for later writes.
/// A definite binding in the target ends lookup before either kind of chain.
#[test]
fn test_fan_in() {
    for (target, lazy, own) in [
        ("f\n", false, false),
        ("read <- function() f\n", true, false),
        ("f <- 1\nf\n", false, true),
    ] {
        let fixture = |size, reader| {
            let callers: Vec<_> = (0..size)
                .map(|index| {
                    (
                        format!("caller{index}.R"),
                        "library(p)\nsource('target.R')\n".into(),
                    )
                })
                .collect();
            read(
                reader,
                &callers,
                target,
                &[P],
                if own { 0 } else { size + 1 },
            )
        };
        assert_linear(fixture, |reader| {
            if own {
                return [Cost::default(), Cost::default()];
            }
            let report = usize::from(matches!(reader, Reader::Report));
            let warm = LookupCounts {
                step_evaluations: 2,
                alternative_chains: 1,
                tail_expansions: 1,
                source_call_bindings: 1,
                file_layer_bindings: 1 + usize::from(lazy),
                reexport_chains: report,
                defining_routes: report,
                ..LookupCounts::default()
            };
            [
                Cost {
                    work: LookupCounts {
                        tail_expansions: 3,
                        source_call_views: 1,
                        load_contexts: 3 + usize::from(lazy),
                        ..warm
                    },
                    cross_file_layers: 1 + usize::from(lazy),
                    inherited_layers: 1,
                    binding_at_source_call: 1,
                    resolve_export: 0,
                },
                Cost {
                    work: warm,
                    ..Cost::default()
                },
            ]
        });
    }
}

/// Each child asks for its own deferred view. A caller edit that moves all
/// sites without changing their ranks should not rebuild those views.
#[test]
fn test_fan_out_lazy_reads() {
    for size in [4, 8, 16] {
        let mut db = TestDb::new();
        let names: Vec<_> = (0..size).map(|index| format!("h{index}.R")).collect();
        let main: String = names
            .iter()
            .map(|name| format!("source('{name}')\n"))
            .collect();
        let mut scripts = vec![("main.R", main.as_str())];
        let child = "f <- function() x";
        scripts.extend(names.iter().map(|name| (name.as_str(), child)));
        let files = workspace_scripts(&mut db, &scripts);
        for edit in [false, true] {
            if edit {
                files[0]
                    .set_source_text_override(&mut db)
                    .to(Some(format!("# moved\n{main}")));
            }
            for file in &files[1..] {
                let read = TextSize::from((child.len() - 1) as u32);
                assert!(file.resolve_at(&db, read).is_empty());
            }
            assert_eq!(
                db.executions_of("File::sourcing_edges"),
                1 + usize::from(edit)
            );
            assert_eq!(db.executions_of("File::lazy_source_calls"), size);
        }
    }
}

/// Each new file adds one ancestor to the leaf's single sourcing chain.
/// Both reads reach its end: the root is the last file the walk checks.
#[test]
fn test_chain() {
    for root_binding in ["", "f <- 1\n"] {
        let fixture = |depth, reader| {
            let mut scripts = Vec::new();
            for level in 1..depth {
                let next = if level + 1 == depth {
                    "target.R".into()
                } else {
                    format!("f{}.R", level + 1)
                };
                let binding = if level == 1 { root_binding } else { "" };
                scripts.push((
                    format!("f{level}.R"),
                    format!("{binding}source('{next}')\n"),
                ));
            }
            read(reader, &scripts, "f\n", &[], depth)
        };
        assert_linear(fixture, |_| {
            let warm = LookupCounts {
                step_evaluations: 1,
                source_call_bindings: 1,
                file_layer_bindings: 1,
                ..LookupCounts::default()
            };
            [
                Cost {
                    work: LookupCounts {
                        tail_expansions: 1,
                        source_call_views: 1,
                        load_contexts: 3,
                        ..warm
                    },
                    cross_file_layers: 1,
                    inherited_layers: 1,
                    binding_at_source_call: 1,
                    ..Cost::default()
                },
                Cost {
                    work: warm,
                    ..Cost::default()
                },
            ]
        });
    }
}

/// Linear in depth past two levels, including warm, with `width^3` visits per
/// added level: `build_inherited_layers()` lifts each layer once per file, so
/// a shared ancestor's layers occur once in each parent's chain rather than
/// once per path to the leaf, giving `width + width^2 + (depth - 2) * width^3`
/// visits. The two levels nearest the leaf are reached through different
/// calls, so their layers stay distinct. Merged parents' bindings are
/// possible rather than definite; even a hit in every root does not stop the
/// walk. Salsa computes a binding once per edge cold, but the walk reads it
/// once per occurrence on both runs. At fixed depth the edge count itself is
/// quadratic in width: each pair of adjacent wide levels contributes
/// `width * width` cold call views, binding query executions and loader
/// context builds.
#[test]
fn test_lattice() {
    for root_binding in ["", "f <- 1\n"] {
        for (width, visits) in [(2, [6, 14, 22]), (3, [12, 39, 66])] {
            for (depth, visits) in [2, 3, 4].into_iter().zip(visits) {
                let scripts = lattice_files(width, depth, root_binding);
                let files = width * depth + 1;
                let edges = width + (depth - 1) * width * width;
                let warm = LookupCounts {
                    step_evaluations: 1 + visits + width + 1,
                    alternative_builds: 1,
                    alternative_chains: width + 1,
                    tail_expansions: width + 1,
                    source_call_bindings: visits,
                    // Only calls from a root that binds f have candidates.
                    source_call_candidates: if root_binding.is_empty() {
                        0
                    } else {
                        width.pow(depth.min(3) as u32)
                    },
                    file_layer_bindings: visits,
                    load_contexts: 1,
                    ..LookupCounts::default()
                };
                let expected = [
                    Cost {
                        work: LookupCounts {
                            tail_expansions: files + width,
                            source_call_views: edges,
                            load_contexts: files * 2 + edges + 1,
                            ..warm
                        },
                        cross_file_layers: files,
                        inherited_layers: files,
                        binding_at_source_call: edges,
                        ..Cost::default()
                    },
                    Cost {
                        work: warm,
                        ..Cost::default()
                    },
                ];
                for reader in [Reader::Goto, Reader::Report] {
                    assert_eq!(read(reader, &scripts, "f\n", &[], files), expected);
                }
            }
        }
    }
}

fn lattice_files(width: usize, depth: usize, root_binding: &str) -> Vec<(String, String)> {
    let mut scripts = Vec::new();
    for level in 0..depth {
        let calls: String = if level + 1 == depth {
            "source('target.R')\n".into()
        } else {
            (0..width)
                .map(|column| format!("source('f{}_{column}.R')\n", level + 1))
                .collect()
        };
        let binding = if level == 0 { root_binding } else { "" };
        for column in 0..width {
            scripts.push((format!("f{level}_{column}.R"), format!("{binding}{calls}")));
        }
    }
    scripts
}

/// A definite sourced binding reaches the caller's own top level, regardless
/// of which call supplies it. A miss reads the reverse map: one `source_targets`
/// execution per workspace file cold. Neither walk visits a layer per child.
#[test]
fn test_fan_out() {
    for supplier in ["first", "last", "none"] {
        let fixture = |size, reader| {
            let mut target = String::new();
            let mut files = Vec::new();
            for index in 0..size {
                let path = format!("child{index}.R");
                target.push_str(&format!("source('{path}')\n"));
                let binds = (supplier == "first" && index == 0) ||
                    (supplier == "last" && index + 1 == size);
                files.push((path, if binds { "f <- 1\n" } else { "other <- 1\n" }.into()));
            }
            target.push_str("f\n");
            read(
                reader,
                &files,
                &target,
                &[],
                if supplier == "none" { size + 1 } else { 0 },
            )
        };
        assert_linear(fixture, |_| [Cost::default(), Cost::default()]);
    }
}

/// The first lazy miss reads the reverse map, which checks `source_targets`
/// once per script. The warm read reuses it. With no sourcing file, the
/// lookup walk itself is flat on both reads.
#[test]
fn test_unsourced_workspace() {
    let fixture = |size, reader| {
        let files: Vec<_> = (1..size)
            .map(|index| (format!("unused{index}.R"), "other <- 1\n".into()))
            .collect();
        read(reader, &files, "read <- function() f\n", &[], size)
    };
    assert_linear(fixture, |_| [Cost::default(), Cost::default()]);
}

/// Register the target and its neighbors on a fresh database. Every target
/// ends in the read of `f`, so finding its offset needs no query.
fn read(
    reader: Reader,
    files: &[(String, String)],
    target: &str,
    libraries: &[Library],
    cold_targets: usize,
) -> [Cost; 2] {
    let mut db = TestDb::new();
    if !libraries.is_empty() {
        install_library(&mut db, libraries);
    }
    let mut scripts: Vec<_> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    scripts.push(("target.R", target));
    let file = workspace_scripts(&mut db, &scripts)[files.len()];
    let Some(prefix) = target.strip_suffix("f\n") else {
        panic!("Missing final read of f")
    };
    let offset = TextSize::from(prefix.len() as u32);
    [cold_targets, 0].map(|targets| {
        let before = db.executions("source_targets");
        let cost = measure(&db, file, reader, offset);
        assert_eq!(db.executions("source_targets") - before, targets);
        cost
    })
}

/// Compare each adjacent pair without integer division: a zero increment
/// asserts equality, and a nonzero increment is per added call or file.
fn assert_linear(
    fixture: impl Fn(usize, Reader) -> [Cost; 2],
    increment: impl Fn(Reader) -> [Cost; 2],
) {
    for reader in [Reader::Goto, Reader::Report] {
        let rates = increment(reader);
        let sizes = [2, 4, 8];
        let samples = sizes.map(|size| fixture(size, reader));
        for ([small, large], [before, after]) in sizes.array_windows().zip(samples.array_windows())
        {
            for ((before, after), rate) in before.iter().zip(after).zip(&rates) {
                macro_rules! check {
                    ($($field:ident).+) => {
                        assert_eq!(after.$($field).+, before.$($field).+ + (large - small) * rate.$($field).+)
                    };
                }
                check!(work.step_evaluations);
                check!(work.alternative_builds);
                check!(work.alternative_chains);
                check!(work.tail_expansions);
                check!(work.source_call_views);
                check!(work.source_call_bindings);
                check!(work.source_call_candidates);
                check!(work.file_layer_bindings);
                check!(work.reexport_chains);
                check!(work.reexport_hops);
                check!(work.defining_routes);
                check!(work.load_contexts);
                check!(cross_file_layers);
                check!(inherited_layers);
                check!(binding_at_source_call);
                check!(resolve_export);
            }
        }
    }
}
