//! Which binding does `source(p)` read inside and after `local()`? The scan
//! needs one exact path. The walk can find several reaching definitions.
//!
//! In a standalone script, `source("config.R")` replaces the script's `p`
//! even inside a block. With `local = TRUE`, it binds `p` only in the block.
//!
//! A privately sourced file can itself call `source()` globally. For example,
//! `mid.R` writes the script's `p` through `leaf.R`. Its report doesn't say
//! whether it also binds `p` privately, so the scan trusts neither value.

use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::CalleeKind;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SemanticDiagnostic;
use oak_semantic::value::Value;
use oak_semantic::ExportFact;
use oak_semantic::WriteKinds;
use salsa::Setter;

use crate::test_path::file_path;
use crate::testing::install_library;
use crate::tests::test_db::make_package;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::Package;

const FILES: &[(&str, &str)] = &[
    ("w/config.R", "p <- \"data.R\"\n"),
    ("w/data.R", "fit <- 1\n"),
    ("w/old.R", "old <- 1\n"),
    ("w/private.R", "private <- 1\n"),
    ("w/same.R", "same <- 1\n"),
    ("w/other.R", "other <- 1\n"),
    ("w/cdef.R", "c <- \"x.R\"\n"),
    ("w/delayed.R", "delayedAssign(\"q\", p <- \"other.R\")\n"),
    ("w/leaf.R", "p <- \"leaf.R\"\n"),
    ("w/mid.R", "source(\"leaf.R\")\n"),
    ("w/mid_local.R", "source(\"leaf.R\", local = TRUE)\n"),
    ("w/mid_inner.R", "p <- \"inner.R\"\nsource(\"leaf.R\")\n"),
    (
        "w/mid_private.R",
        "source(\"leaf.R\")\np <- \"private.R\"\n",
    ),
    (
        "w/mid_private_local.R",
        "source(\"leaf.R\", local = TRUE)\np <- \"private.R\"\n",
    ),
    (
        "w/mid_assign.R",
        "assign(\"p\", \"leaf.R\", envir = globalenv())\n",
    ),
    ("w/mid_block.R", "local(source(\"leaf.R\"))\n"),
    ("w/mid_fn.R", "f <- function() source(\"leaf.R\")\n"),
    (
        "w/mid_unknown.R",
        "source(\"leaf.R\")\nassign(nm, 1, envir = globalenv())\n",
    ),
    ("w/fwd.R", "source(\"mid.R\", local = TRUE)\n"),
    ("w/fwd_block.R", "local(source(\"mid.R\", local = TRUE))\n"),
    (
        "w/fwd_block_assign.R",
        "local(source(\"mid.R\", local = TRUE))\nlocal(assign(\"p\", \"x.R\", inherits = TRUE))\n",
    ),
    (
        "w/mid_evalq.R",
        "evalq(source(\"leaf.R\", local = TRUE), base::globalenv())\n",
    ),
    (
        "w/mid_evalq_assign.R",
        "evalq(p <- \"leaf.R\", base::globalenv())\n",
    ),
    ("w/block.R", "local({\n  p <- \"private.R\"\n})\n"),
    ("w/helpers.R", "clean <- function(x) x\n"),
    (
        "w/settings.R",
        "source(\"helpers.R\")\nmodel_file <- \"linear.R\"\nbackend <- \"splines\"\nprivate <- TRUE\n",
    ),
    ("w/linear.R", "fit <- function() 1\n"),
    ("w/plot.R", "plot_fit <- function() 1\n"),
    ("w/a.R", "a <- 1\n"),
    ("w/x.R", "x <- 1\n"),
    (
        "w/mid_q_block.R",
        "p <- \"inner.R\"\nlocal(source(\"leaf.R\"))\nq <- p\n",
    ),
    (
        "w/mid_q.R",
        "p <- \"inner.R\"\nsource(\"leaf.R\")\nq <- p\n",
    ),
    (
        "w/mid_q_alias.R",
        "p <- \"inner.R\"\nlocal(source(\"leaf.R\"))\nq <- p\nr <- q\n",
    ),
    (
        "w/mid_q_join.R",
        "p <- \"inner.R\"\nlocal(source(\"leaf.R\"))\nif (k) q <- p else q <- \"leaf.R\"\n",
    ),
    (
        "w/mid_q_over.R",
        "p <- \"inner.R\"\nlocal(source(\"leaf.R\"))\nq <- p\nq <- \"x.R\"\n",
    ),
    ("w/reexport.R", "source(\"mid_q_block.R\")\nr <- q\n"),
    (
        "w/reexport_local.R",
        "source(\"mid_q_block.R\", local = TRUE)\nr <- q\n",
    ),
    (
        "w/mid_inherits.R",
        "assign(\"p\", \"leaf.R\", inherits = TRUE)\n",
    ),
    (
        "w/mid_inherits_nm.R",
        "nm <- \"p\"\nassign(nm, \"leaf.R\", inherits = TRUE)\n",
    ),
    (
        "w/mid_inherits_false.R",
        "nm <- \"p\"\nassign(nm, \"leaf.R\", inherits = FALSE)\n",
    ),
    (
        "w/mid_inherits_later.R",
        "nm <- \"p\"\nassign(nm, \"other.R\", inherits = TRUE)\np <- \"inner.R\"\n",
    ),
    (
        "w/mid_inherits_env.R",
        "assign(\"p\", \"other.R\", envir = base::environment(), inherits = TRUE)\np <- \"inner.R\"\n",
    ),
    (
        "w/mid_inherits_env_nm.R",
        "nm <- \"p\"\nassign(nm, \"other.R\", envir = base::environment(), inherits = TRUE)\np <- \"inner.R\"\n",
    ),
    (
        "w/mid_inherits_env_maybe.R",
        "nm <- \"p\"\nassign(nm, \"other.R\", envir = base::environment(), inherits = k)\np <- \"inner.R\"\n",
    ),
    (
        "w/mid_inherits_env_false.R",
        "nm <- \"p\"\nassign(nm, \"other.R\", envir = base::environment(), inherits = FALSE)\np <- \"inner.R\"\n",
    ),
    ("w/mid_env.R", "assign(\"p\", \"other.R\", envir = e)\n"),
    (
        "w/mid_env_nm.R",
        "nm <- \"p\"\nassign(nm, \"other.R\", envir = e)\n",
    ),
    (
        "w/mid_env_later.R",
        "assign(\"p\", \"other.R\", envir = e)\np <- \"inner.R\"\n",
    ),
    (
        "w/mid_env_nm_later.R",
        "nm <- \"p\"\nassign(nm, \"other.R\", envir = e)\np <- \"inner.R\"\n",
    ),
    ("w/closure_super.R", "f <- function() p <<- \"other.R\"\n"),
    (
        "w/mid_global.R",
        "assign(\"p\", \"other.R\", envir = globalenv())\n",
    ),
    (
        "w/mid_global_nm.R",
        "nm <- \"p\"\nassign(nm, \"other.R\", envir = globalenv())\n",
    ),
    (
        "w/mid_global_block.R",
        "local(assign(\"p\", \"other.R\", envir = globalenv()))\n",
    ),
    (
        "w/mid_global_env.R",
        "assign(\"p\", \"other.R\", envir = globalenv())\nassign(\"p\", \"other.R\", envir = e)\n",
    ),
    (
        "w/mid_global_env_nm.R",
        "nm <- \"p\"\nassign(nm, \"other.R\", envir = globalenv())\nassign(nm, \"other.R\", envir = e)\n",
    ),
    (
        "w/mid_global_changed.R",
        "g <- globalenv()\nassign(\"p\", { g <- e; \"other.R\" }, envir = g)\n",
    ),
    (
        "w/mid_evalq_env.R",
        "evalq(p <- \"other.R\", envir = e)\np <- \"inner.R\"\n",
    ),
    (
        "w/mid_local_env.R",
        "local(p <- \"other.R\", envir = e)\np <- \"inner.R\"\n",
    ),
    ("w/mid_eval_env.R", "eval(quote(p <- \"other.R\"), e)\n"),
    (
        "w/mid_delayed_env.R",
        "delayedAssign(\"x\", p <- \"other.R\", eval.env = e)\nx\n",
    ),
    (
        "w/mid_eval_env_later.R",
        "eval(quote(p <- \"other.R\"), e)\np <- \"inner.R\"\n",
    ),
    (
        "w/mid_eval_unknown.R",
        "eval(quote(assign(nm, \"other.R\")), e)\np <- \"inner.R\"\n",
    ),
    ("w/fwd_global.R", "source(\"mid_global.R\")\n"),
    ("w/fwd_env.R", "source(\"mid_env.R\")\n"),
    ("w/fwd_global_env.R", "source(\"mid_global_env.R\")\n"),
    ("w/fwd_eval_unknown.R", "source(\"mid_eval_unknown.R\")\n"),
    ("w/inner.R", "inner <- 1\n"),
    ("w/fwd_block_global.R", "source(\"fwd_block.R\")\n"),
    ("w/fwd_block_global_block.R", "local(source(\"fwd_block.R\"))\n"),
    ("w/fwd_block_global_2.R", "source(\"fwd_block_global.R\")\n"),
    ("w/leaf_return.R", "return <- 1\n"),
    (
        "w/mid_return_block.R",
        "return <- function(x) x\nsource(\"leaf_return.R\")\nk <- \"a.R\"\nq <- \"x.R\"\nevalq({\n  return(1)\n  q <- \"inner.R\"\n})\n",
    ),
    (
        "w/mid_return_block_base.R",
        "return <- function(x) x\nsource(\"leaf_return.R\")\nk <- \"a.R\"\nq <- \"x.R\"\nevalq({\n  base::return(1)\n  q <- \"inner.R\"\n})\n",
    ),
    (
        "w/mid_return_block_own.R",
        "return <- 1\nk <- \"a.R\"\nq <- \"x.R\"\nevalq({\n  return(1)\n  q <- \"inner.R\"\n})\n",
    ),
    (
        "w/fwd_block_global_private.R",
        "source(\"fwd_block_global.R\", local = TRUE)\n",
    ),
    (
        "w/fwd_block_assign_global.R",
        "source(\"fwd_block_assign.R\")\n",
    ),
    ("w/leaf_d.R", "if (k) d <- 1 else d <- 2\n"),
    ("w/mid_c.R", "local(source(\"leaf_d.R\"))\nc <- d\n"),
    (
        "w/mid_skip.R",
        "p <- function() \"inner.R\"\nsource(\"leaf.R\")\nk <- \"a.R\"\ng <- function() \"x.R\"\nh <- function(g) g()\nq <- h(p)\n",
    ),
    (
        "w/mid_skip_effect.R",
        "p <- function() source(\"inner.R\")\nsource(\"leaf.R\")\nk <- \"a.R\"\ng <- function() source(\"x.R\")\nh <- function(g) g()\nh(p)\n",
    ),
    (
        "w/mid_return.R",
        "return <- function(x) x\nsource(\"leaf_return.R\")\nk <- \"a.R\"\nf <- function() {\n  return(\"x.R\")\n  \"inner.R\"\n}\nq <- f()\n",
    ),
    (
        "w/mid_return_formal.R",
        "return <- function(x) x\nsource(\"leaf_return.R\")\nk <- \"a.R\"\nf <- function(return) {\n  return(\"x.R\")\n  \"inner.R\"\n}\nq <- f(1)\n",
    ),
    (
        "w/mid_return_local.R",
        "return <- function(x) x\nsource(\"leaf_return.R\")\nk <- \"a.R\"\nf <- function() {\n  return <- 1\n  return(\"x.R\")\n  \"inner.R\"\n}\nq <- f()\n",
    ),
    (
        "w/mid_return_base.R",
        "return <- function(x) x\nsource(\"leaf_return.R\")\nk <- \"a.R\"\nf <- function() {\n  base::return(\"x.R\")\n  \"inner.R\"\n}\nq <- f()\n",
    ),
    (
        "w/mid_return_own_formal.R",
        "k <- \"a.R\"\nf <- function(return) {\n  return(\"x.R\")\n  \"inner.R\"\n}\nq <- f(1)\n",
    ),
    (
        "w/mid_return_own_local.R",
        "k <- \"a.R\"\nf <- function() {\n  return <- 1\n  return(\"x.R\")\n  \"inner.R\"\n}\nq <- f()\n",
    ),
];

/// Register `main.R` with `main` beside [`FILES`] and return it.
fn setup(db: &mut TestDb, main: &str) -> File {
    let files = setup_files(db, main);
    files[files.len() - 1]
}

/// Register `main.R` with `main` beside [`FILES`] and return every file,
/// `main.R` last.
fn setup_files(db: &mut TestDb, main: &str) -> Vec<File> {
    let root = workspace_root(db, "w");
    let main = [("w/main.R", main)];
    let files: Vec<File> = FILES
        .iter()
        .chain(&main)
        .map(|(name, contents)| {
            File::new(
                db,
                file_path(name),
                FileRevision::zero(),
                Some(contents.to_string()),
                None,
            )
        })
        .collect();
    root.set_scripts(db).to(files.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

/// Paths the scan identifies in `main.R`, in call order. Unknown paths
/// are absent. Every reported path must resolve to a fixture file.
fn sourced_paths(main: &str) -> Vec<String> {
    let mut db = TestDb::new();
    let file = setup(&mut db, main);
    file.source_sites(&db)
        .iter()
        .map(|site| {
            assert!(site.target().is_some());
            site.path().to_string()
        })
        .collect()
}

/// The definitions the read of `p` at the start of the last occurrence of
/// `needle` reaches, each as `<file>: <statement>`, where the statement runs
/// from the bound name to the next `;` or newline.
fn reaching(main: &str, needle: &str) -> Vec<String> {
    reaching_sites(main, needle)
        .into_iter()
        .map(|(name, statement, _)| format!("{name}: {statement}"))
        .collect()
}

/// As [`reaching()`], with the offset of each definition's name in its file.
fn reaching_sites(main: &str, needle: &str) -> Vec<(String, String, usize)> {
    let mut db = TestDb::new();
    let file = setup(&mut db, main);
    let offset = main.rfind(needle).unwrap();
    assert!(main[offset..].starts_with('p'));
    file.resolve_at(&db, TextSize::from(offset as u32))
        .into_iter()
        .map(|definition| {
            let origin = definition.file(&db);
            let name = origin.path(&db).file_name().unwrap().to_string();
            let text = origin.source_text(&db);
            let start = usize::from(definition.name_range(&db).unwrap().start());
            let statement = text[start..].split([';', '\n']).next().unwrap().trim();
            (name, statement.to_string(), start)
        })
        .collect()
}

/// The sorted names `path` reports as global writes, and whether others
/// may exist.
fn global_writes(path: &str) -> (Vec<String>, bool) {
    let mut db = TestDb::new();
    let files = setup_files(&mut db, "");
    let index = FILES.iter().position(|(name, _)| *name == path).unwrap();
    let writes = files[index].export_writes(&db);
    let mut names: Vec<String> = writes
        .targets()
        .filter(|(_, kinds)| kinds.contains(WriteKinds::GLOBAL))
        .map(|(name, _)| name.to_string())
        .collect();
    names.sort_unstable();
    (names, writes.incomplete().contains(WriteKinds::GLOBAL))
}

fn write_kinds(path: &str, name: &str) -> WriteKinds {
    let mut db = TestDb::new();
    let files = setup_files(&mut db, "");
    let index = FILES.iter().position(|(file, _)| *file == path).unwrap();
    files[index].export_writes(&db).kinds(name)
}

fn export_constant(path: &str, name: &str) -> Option<ExportFact<Value>> {
    let mut db = TestDb::new();
    let files = setup_files(&mut db, "");
    let index = FILES.iter().position(|(file, _)| *file == path).unwrap();
    files[index].export_values(&db).get(name).cloned()
}

fn path_constant(path: &str, requires_global_frame: bool) -> ExportFact<Value> {
    ExportFact::new(
        Value::Character(vec![Some(path.to_string())]),
        requires_global_frame,
    )
}

const OLD: &str = "main.R: p <- \"old.R\"";
const DATA: &str = "config.R: p <- \"data.R\"";

// The top-level call is the baseline for the two block cases.

#[test]
fn test_top_level_global_source_replaces_the_script_binding() {
    let main = "p <- \"old.R\"; source(\"config.R\"); source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "data.R"]);
    assert_eq!(reaching(main, "p)"), [DATA]);
}

#[test]
fn test_global_source_in_local_replaces_the_script_binding() {
    let main = "p <- \"old.R\"; local(source(\"config.R\")); source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "data.R"]);
    assert_eq!(reaching(main, "p)"), [DATA]);
}

#[test]
fn test_local_source_in_local_leaves_the_script_binding() {
    let main = "p <- \"old.R\"; local(source(\"config.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "old.R"]);
    assert_eq!(reaching(main, "p)"), [OLD]);
}

// The block reads its own `p`, which the global source doesn't touch. The
// script reads the global source's `p`.
#[test]
fn test_private_binding_survives_a_global_source_of_the_same_name() {
    let main = "p <- \"old.R\"; local({ p <- \"private.R\"; source(\"config.R\"); source(p) }); \
                source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "private.R", "data.R"]);
    assert_eq!(reaching(main, "p) });"), ["main.R: p <- \"private.R\""]);
    assert_eq!(reaching(main, "p)"), [DATA]);
}

#[test]
fn test_private_source_is_read_inside_the_block_only() {
    let main =
        "p <- \"old.R\"; local({ source(\"config.R\", local = TRUE); source(p) }); source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "data.R", "old.R"]);
    assert_eq!(reaching(main, "p) });"), [DATA]);
    assert_eq!(reaching(main, "p)"), [OLD]);
}

#[test]
fn test_write_to_an_enclosing_frame_survives_the_block() {
    let main = "p <- \"old.R\"; local(local(source(\"config.R\"))); source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "data.R"]);
    assert_eq!(reaching(main, "p)"), [DATA]);
}

// At file scope the scan records the `assign()` binding but not its value.
// From the block it can't place the write, so it invalidates the script's
// `p` without establishing a new value.
#[test]
fn test_assign_to_the_global_frame_from_a_block_ends_the_script_value() {
    let top = "p <- \"old.R\"; assign(\"p\", \"data.R\"); source(p)";
    let block = "p <- \"old.R\"; local(assign(\"p\", \"data.R\", envir = globalenv())); source(p)";
    assert_eq!(sourced_paths(top), Vec::<String>::new());
    assert_eq!(sourced_paths(block), Vec::<String>::new());
    assert_eq!(reaching(top, "p)"), ["main.R: \"p\", \"data.R\")"]);
}

// The second arm starts from the script's binding, whether the branch
// encloses the block or the block encloses the branch.
#[test]
fn test_second_arm_starts_from_the_script_binding() {
    let main = "p <- \"old.R\"; if (k) local(source(\"config.R\")) else source(p); source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "old.R"]);
    assert_eq!(reaching(main, "p); source"), [OLD]);
    assert_eq!(reaching(main, "p)"), [OLD, DATA]);

    let main = "p <- \"old.R\"; local({ if (k) source(\"config.R\") else source(p) }); source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "old.R"]);
    assert_eq!(reaching(main, "p) });"), [OLD]);
    assert_eq!(reaching(main, "p)"), [OLD, DATA]);
}

// The loop may not run. Both definitions reach the read, but they disagree
// on which file to source.
#[test]
fn test_loop_that_may_not_run_keeps_both_bindings() {
    let main = "p <- \"old.R\"; for (x in xs) local(source(\"config.R\")); source(p)";
    assert_eq!(sourced_paths(main), ["config.R"]);
    assert_eq!(reaching(main, "p)"), [OLD, DATA]);
}

// The loop may overwrite the script's `p`, but the enclosing block's
// private `p` still hides both possible script bindings.
#[test]
fn test_loop_block_keeps_its_private_binding_beside_a_possible_global_write() {
    let main =
        "p <- \"old.R\"; local({ p <- \"private.R\"; for (x in xs) local(source(\"config.R\")); \
                source(p) }); source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "private.R"]);
    assert_eq!(reaching(main, "p) });"), ["main.R: p <- \"private.R\""]);
    assert_eq!(reaching(main, "p)"), [OLD, DATA]);
}

// The conditional binding makes `local()` ambiguous. Oak reports that
// binding and treats the global import as possible, not definite.
#[test]
fn test_disputed_block_global_source_is_a_possible_write() {
    let main = "p <- \"old.R\"; if (k) local <- identity; local(base::source(\"config.R\")); \
                source(p)";
    assert_eq!(sourced_paths(main), ["config.R"]);
    assert_eq!(reaching(main, "p)"), [OLD, DATA]);
    let binding = main.find("local <- identity").unwrap();
    assert_eq!(ambiguous_callees(main), [("local".to_string(), binding)]);
}

// `local <- identity` can change which function the next iteration calls.
#[test]
fn test_loop_rebinding_the_block_keeps_the_global_source_possible() {
    let main = "p <- \"old.R\"; for (x in xs) { local(source(\"config.R\")); local <- identity }; \
                source(p)";
    assert_eq!(sourced_paths(main), ["config.R"]);
    assert_eq!(reaching(main, "p)"), [OLD, DATA]);
    let binding = main.find("local <- identity").unwrap();
    assert_eq!(ambiguous_callees(main), [("local".to_string(), binding)]);
}

/// Callees with a conditional shadow in `main.R` and the offset of each
/// competing binding.
fn ambiguous_callees(main: &str) -> Vec<(String, usize)> {
    let mut db = TestDb::new();
    let file = setup(&mut db, main);
    file.semantic_index(&db)
        .diagnostics()
        .iter()
        .filter_map(|diagnostic| match diagnostic {
            SemanticDiagnostic::AmbiguousCalleeResolution {
                name,
                reason: AmbiguityReason::ConditionalShadow { binding_range },
                ..
            } => Some((name.clone(), usize::from(binding_range.start()))),
            _ => None,
        })
        .collect()
}

// Qualifying `base::local()` rules out rebinding, not an empty loop.
#[test]
fn test_loop_with_a_qualified_block_keeps_both_bindings() {
    let main = "p <- \"old.R\"; for (x in xs) base::local(source(\"config.R\")); source(p)";
    assert_eq!(sourced_paths(main), ["config.R"]);
    assert_eq!(reaching(main, "p)"), [OLD, DATA]);
}

// A loop inside `local()` must join the file frame as well as the block's.
#[test]
fn test_loop_inside_a_block_keeps_both_bindings() {
    let main = "p <- \"old.R\"; local({ for (x in xs) source(\"config.R\") }); source(p)";
    assert_eq!(sourced_paths(main), ["config.R"]);
    assert_eq!(reaching(main, "p)"), [OLD, DATA]);
}

// The block binds `p` on one path only. When present it holds the same value
// as the script's binding, so the path stays exact.
#[test]
fn test_conditional_local_binding_agreeing_with_the_parent_stays_exact() {
    let main = "p <- \"same.R\"; local({ if (k) p <- \"same.R\"; source(p) })";
    assert_eq!(sourced_paths(main), ["same.R"]);
    let script = main.find("p <- ").unwrap();
    let block = main.rfind("p <- ").unwrap();
    let sites: Vec<(String, usize)> = reaching_sites(main, "p)")
        .into_iter()
        .map(|(name, _, start)| (name, start))
        .collect();
    assert_eq!(sites, [
        ("main.R".to_string(), block),
        ("main.R".to_string(), script)
    ]);

    let main = "p <- \"same.R\"; local({ if (k) p <- \"other.R\"; source(p) })";
    assert_eq!(sourced_paths(main), Vec::<String>::new());
}

// A bare call skips a known non-function, but a value read stops there.
// Even when sourced from a block, `cdef.R` binds a string in the script,
// so `c("old.R")` still finds `base::c()`.
#[test]
fn test_bare_call_skips_non_functions_across_frames() {
    assert_eq!(
        sourced_paths("local({ source <- 1; source(\"old.R\") })"),
        ["old.R"]
    );
    assert_eq!(sourced_paths("source <- 1; local(source(\"old.R\"))"), [
        "old.R"
    ]);
    assert_eq!(sourced_paths("source(\"cdef.R\"); source(c(\"old.R\"))"), [
        "cdef.R", "old.R"
    ]);
    assert_eq!(
        sourced_paths("local(source(\"cdef.R\")); source(c(\"old.R\"))"),
        ["cdef.R", "old.R"]
    );

    let main = "p <- \"old.R\"; local({ p <- 1; source(p) })";
    assert_eq!(sourced_paths(main), Vec::<String>::new());
    assert_eq!(reaching(main, "p)"), ["main.R: p <- 1"]);
}

// Oak can't identify the evaluation environment. It could be the script's
// own frame, so `source(p)` can't rely on `p` still holding `"old.R"`.
#[test]
fn test_writes_in_an_unidentified_environment_escape_a_block() {
    for block in [
        "local(evalq(p <- \"other.R\", globalenv()))",
        "local(evalq(p <- \"other.R\", e))",
        "local(local(p <- \"other.R\", envir = globalenv()))",
        "local(with(e, p <- \"other.R\"))",
        "local(bquote(.(p <- \"other.R\"), where = globalenv()))",
        "local({ delayedAssign(\"x\", p <- \"other.R\", eval.env = globalenv()); x })",
    ] {
        let main = format!("p <- \"old.R\"; {block}; source(p)");
        assert_eq!(sourced_paths(&main), Vec::<String>::new(), "{main}");
    }
}

// `local = TRUE` selects the frame where `evalq()` runs the call. Here
// that's the global environment, so `leaf.R` replaces the script's `p`.
#[test]
fn test_private_source_in_an_unidentified_environment_escapes_a_block() {
    let main = "p <- \"old.R\"; local(evalq(base::source(\"leaf.R\", local = TRUE), \
                base::globalenv())); source(p)";
    assert_eq!(sourced_paths(main), ["leaf.R"]);
}

// The destination is unknown, but the target is `q`. Neither binding of
// `p` can change.
#[test]
fn test_unidentified_environment_leaves_other_names_alone() {
    let main = "p <- \"old.R\"; local({ p <- \"private.R\"; evalq(q <- \"other.R\", e); \
                source(p) }); source(p)";
    assert_eq!(sourced_paths(main), ["private.R", "old.R"]);
}

// A block binds `p`, points the script's `e` at its own frame, then sources
// `mid` into the global environment. Only a write `mid` can't place, one
// reported as `WriteKinds::UNPLACED`, can reach the block's `p`: the global
// file frame is where every other write of `mid` lands. Each row gives the
// file `R` loads at the block's `source(p)`, checked with R. Oak must load
// `private.R` when R does and withhold `p` otherwise.
//
// - `globalenv()` and a closure's `<<-` write the global environment, even
//   from a `local()` block or with a name from `nm`.
// - `e` names the block's frame, through `assign()`, `evalq()`, `local()`,
//   `eval()` or the value of `delayedAssign()`, even when `mid` binds `p`
//   later or also writes `p` globally.
// - `g` starts out global, but the value argument points it at `e` before
//   `assign()` reads it.
// - `leaf.R` only binds `p`.
#[test]
fn test_global_source_reaches_a_private_binding_only_through_an_unplaced_write() {
    #[rustfmt::skip]
    let rows = [
        // (mid, reports `UNPLACED` for `p`, R loads at the block's `source(p)`)
        ("mid_global.R",          false, "private.R"),
        ("mid_global_nm.R",       false, "private.R"),
        ("mid_global_block.R",    false, "private.R"),
        ("closure_super.R",       false, "private.R"),
        ("leaf.R",                false, "private.R"),
        ("mid_env.R",             true,  "other.R"),
        ("mid_env_nm.R",          true,  "other.R"),
        ("mid_env_later.R",       true,  "other.R"),
        ("mid_env_nm_later.R",    true,  "other.R"),
        ("mid_global_env.R",      true,  "other.R"),
        ("mid_global_env_nm.R",   true,  "other.R"),
        ("mid_global_changed.R",  true,  "other.R"),
        ("mid_evalq_env.R",       true,  "other.R"),
        ("mid_local_env.R",       true,  "other.R"),
        ("mid_eval_env.R",        true,  "other.R"),
        ("mid_delayed_env.R",     true,  "other.R"),
    ];
    for (mid, unplaced, loaded) in rows {
        assert_eq!(
            write_kinds(&format!("w/{mid}"), "p").contains(WriteKinds::UNPLACED),
            unplaced,
            "{mid}"
        );
        let main = format!(
            "local({{ p <- \"private.R\"; e <<- environment(); source(\"{mid}\"); source(p) }})"
        );
        let expected: &[&str] = match loaded {
            "private.R" => &[mid, "private.R"],
            _ => &[mid],
        };
        assert_eq!(sourced_paths(&main), expected, "{mid}");
    }
}

// The same programs where the private `p` belongs to a function body
// instead of a block, so a global `source()` there writes the body's global
// view. As in a block, only a write that `mid` can't place reaches the
// body's `p`. The source is direct, nested in a `local()` block it can
// escape, or in a helper defined and called in the body, and forwarded
// through a second global `source()` in `fwd`. Each block form at file
// scope must load the same files as the function forms.
//
// - `mid_global.R` writes `p` only globally, and `mid_global_env.R` also
//   through `e`.
// - `mid_eval_env_later.R` writes `p` through `e`, then binds it globally.
//   The later binding doesn't undo the unplaced write.
// - `mid_eval_unknown.R` writes an unknown name through `e`, then binds `p`
//   globally. The unknown target leaves the body's `p` alone.
#[test]
fn test_global_source_in_a_body_reaches_its_binding_only_through_an_unplaced_write() {
    #[rustfmt::skip]
    let rows = [
        // (sourced file, unplaced writes to `p`, R loads at the body's `source(p)`)
        ("mid_global.R",          false, "private.R"),
        ("fwd_global.R",          false, "private.R"),
        ("closure_super.R",       false, "private.R"),
        ("leaf.R",                false, "private.R"),
        ("mid_env.R",             true,  "other.R"),
        ("fwd_env.R",             true,  "other.R"),
        ("mid_env_nm_later.R",    true,  "other.R"),
        ("mid_global_env.R",      true,  "other.R"),
        ("fwd_global_env.R",      true,  "other.R"),
        ("mid_eval_env.R",        true,  "other.R"),
        ("mid_eval_env_later.R",  true,  "other.R"),
        ("mid_eval_unknown.R",    false, "private.R"),
        ("fwd_eval_unknown.R",    false, "private.R"),
    ];
    let mut mismatches = Vec::new();
    for (sourced, unplaced, loaded) in rows {
        let path = format!("w/{sourced}");
        assert_eq!(
            write_kinds(&path, "p").contains(WriteKinds::UNPLACED),
            unplaced,
            "{sourced}"
        );
        let prelude = "p <- \"private.R\"; e <<- environment()";
        let call = format!("source(\"{sourced}\")");
        for main in [
            format!("local({{ {prelude}; {call}; source(p) }})"),
            format!("local({{ {prelude}; local({call}); source(p) }})"),
            format!("local({{ {prelude}; f <- function() {call}; f(); source(p) }})"),
            format!("run <- function() {{ {prelude}; {call}; source(p) }}"),
            format!("run <- function() {{ {prelude}; local({call}); source(p) }}"),
            format!("run <- function() {{ {prelude}; f <- function() {call}; f(); source(p) }}"),
            format!(
                "run <- function() {{ {prelude}; local({{ f <- function() {call}; f() }}); \
                 source(p) }}"
            ),
        ] {
            let paths = sourced_paths(&main);
            if paths.iter().any(|path| path == "private.R") != (loaded == "private.R") {
                mismatches.push((main, paths));
            }
        }
    }
    assert_eq!(mismatches, Vec::<(String, Vec<String>)>::new());
}

// The unknown name makes the report of unplaced writes incomplete, also
// when forwarded.
#[test]
fn test_unknown_eval_reports_incomplete_unplaced_writes() {
    for path in ["w/mid_eval_unknown.R", "w/fwd_eval_unknown.R"] {
        let mut db = TestDb::new();
        let files = setup_files(&mut db, "");
        let index = FILES.iter().position(|(file, _)| *file == path).unwrap();
        let writes = files[index].export_writes(&db);
        assert!(writes.incomplete().contains(WriteKinds::UNPLACED), "{path}");
    }
}

// The same blocks, with the script's own `p` read after the block. R loads
// `old.R` after `mid_global_changed.R` and `inner.R` after `mid_evalq_env.R`.
// Known gap: Oak can't tell that the unplaced write lands only in the
// block, so it withholds the script's `p` too.
#[test]
fn test_unplaced_write_of_a_global_source_withholds_the_script_binding() {
    for mid in ["mid_global_changed.R", "mid_evalq_env.R"] {
        let main = format!(
            "p <- \"old.R\"; local({{ p <- \"private.R\"; e <<- environment(); \
             source(\"{mid}\"); source(p) }}); source(p)"
        );
        assert_eq!(sourced_paths(&main), [mid], "{mid}");
    }
}

// The block doesn't bind `p`, so `inherits = TRUE` reaches the script's `p`
// whether the name comes from `nm` or a literal.
#[test]
fn test_assign_with_inherits_from_a_block_ends_the_script_value() {
    let main =
        "p <- \"old.R\"; local({ nm <- \"p\"; assign(nm, \"other.R\", inherits = TRUE) }); source(p)";
    assert_eq!(sourced_paths(main), Vec::<String>::new());
    let main = "p <- \"old.R\"; local(assign(\"p\", \"other.R\", inherits = TRUE)); source(p)";
    assert_eq!(sourced_paths(main), Vec::<String>::new());
}

// Whether `local()` resolves to `identity()` or `base::local()`, the
// explicit `base::local()` gives `mid.R` a fresh frame. Its global write
// bypasses the outer block's `p`. R reads `"private.R"` there and `"leaf.R"`
// in the script. Oak knows only the block's path.
#[test]
fn test_global_write_from_a_disputed_block_keeps_the_private_binding() {
    let main = "p <- \"old.R\"; local({ p <- \"private.R\"; if (k) local <- identity; \
                local(base::local(base::source(\"mid.R\", local = TRUE))); source(p) }); \
                source(p)";
    assert_eq!(sourced_paths(main), ["mid.R", "private.R"]);
}

// `mid.R` writes `p` only globally. Whether the inner `local()` shares the
// middle block's frame or not, the outer block's `p` keeps its value.
#[test]
fn test_global_write_in_a_disputed_block_keeps_an_intermediate_binding() {
    let main = "local({ p <- \"private.R\"; local({ if (k) local <- identity; \
                local(source(\"mid.R\", local = TRUE)) }); source(p) })";
    assert_eq!(sourced_paths(main), ["mid.R", "private.R"]);
}

// Forcing `q` would write `p` in the block's frame whether the block calls
// `delayedAssign()` directly or through `delayed.R`. The script keeps `"old.R"`.
#[test]
fn test_delayed_write_of_a_privately_sourced_file_stays_in_its_frame() {
    let main = "p <- \"old.R\"; local(source(\"delayed.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(main), ["delayed.R", "old.R"]);
    let main = "p <- \"old.R\"; local(delayedAssign(\"q\", p <- \"other.R\")); source(p)";
    assert_eq!(sourced_paths(main), ["old.R"]);
}

// Nothing forces `x`, so R reads `"old.R"`. Oak treats `source("config.R")`
// as a possible write. Both definitions reach `source(p)`, but neither
// supplies an exact path.
#[test]
fn test_delayed_source_keeps_the_script_binding() {
    for call in ["local(source(\"config.R\"))", "source(\"config.R\")"] {
        let main = format!("p <- \"old.R\"; delayedAssign(\"x\", {call}); source(p)");
        assert_eq!(sourced_paths(&main), ["config.R"]);
        assert_eq!(reaching(&main, "p)"), [OLD, DATA]);
    }
}

// `evalq()` runs `source()` or the assignment globally even when the file
// runs privately. R reads `"private.R"` in the block and `"leaf.R"` in the
// script. Oak should report a global write as it does for `mid.R`. That
// report can't rule out a private write too, so neither path would be exact.
#[test]
#[ignore = "at file scope `Global` collapses to `Caller`, so an `evalq()` that selects the global \
            environment records no global write"]
fn test_global_selection_through_evalq_is_a_global_write() {
    for mid in ["mid_evalq.R", "mid_evalq_assign.R"] {
        assert_eq!(
            global_writes(&format!("w/{mid}")),
            (vec!["p".to_string()], false)
        );
        let main = format!(
            "p <- \"old.R\"; local({{ p <- \"private.R\"; source(\"{mid}\", local = TRUE); \
             source(p) }}); source(p)"
        );
        assert_eq!(sourced_paths(&main), [mid]);
    }
}

// A known possible write leaves no stale exact path, while an unknown target
// leaves unrelated names alone.
#[test]
fn test_possible_writes_from_a_block_leave_no_stale_path() {
    // R sources `other.R`. Oak can't place the `<<-` write exactly, but it
    // must stop using the value from `config.R`.
    let main = "p <- \"old.R\"; local({ source(\"config.R\"); p <<- \"other.R\" }); source(p)";
    assert_eq!(sourced_paths(main), ["config.R"]);

    // `delayed.R` runs in the global environment, and forcing `q` there
    // later writes the script's `p`.
    let main = "p <- \"old.R\"; local(source(\"delayed.R\")); source(p)";
    assert_eq!(sourced_paths(main), ["delayed.R"]);

    let main = "p <- \"old.R\"; local(assign(nm, 1, envir = globalenv())); source(p)";
    assert_eq!(sourced_paths(main), ["old.R"]);
}

// Leaving the loop's block must preserve the delayed write to the script's
// `p`. Otherwise the scan could reuse `old.R` after the loop.
#[test]
fn test_global_source_from_a_loop_block_keeps_its_evidence() {
    let main = "p <- \"old.R\"; for (x in xs) local(source(\"delayed.R\")); source(p)";
    assert_eq!(sourced_paths(main), ["delayed.R"]);

    // In either loop, the possible import of `c` prevents the scan from
    // relying on `base::c()` to compute the path.
    let in_block = "for (x in xs) local(source(\"cdef.R\")); source(c(\"old.R\"))";
    let in_loop = "for (x in xs) source(\"cdef.R\"); source(c(\"old.R\"))";
    assert_eq!(sourced_paths(in_block), sourced_paths(in_loop));
    assert_eq!(sourced_paths(in_block), ["cdef.R"]);
}

// The scan records the path inside the function for editor requests, but
// the function definition doesn't execute `source("config.R")`.
#[test]
fn test_uncalled_function_does_not_install_its_imports() {
    let main = "p <- \"old.R\"; f <- function() source(\"config.R\"); source(p)";
    assert_eq!(sourced_paths(main), ["config.R", "old.R"]);
    assert_eq!(reaching(main, "p)"), [OLD]);
}

// A file whose block binds `p` privately doesn't write the `p` of a file
// that sources it.
#[test]
fn test_private_block_of_a_sourced_file_keeps_the_sourcing_binding() {
    assert_eq!(
        sourced_paths("p <- \"old.R\"; source(\"block.R\"); source(p)"),
        ["block.R", "old.R"]
    );
}

// In R both reads find `"leaf.R"` in the script. Oak can't tell whether
// `mid.R` also binds `p` in the block, so neither read gives an exact path.
#[test]
fn test_global_writes_of_a_privately_sourced_file_leave_no_stale_path() {
    let outside = "p <- \"old.R\"; local(source(\"mid.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(outside), ["mid.R"]);

    let inside = "p <- \"old.R\"; local({ source(\"mid.R\", local = TRUE); source(p) })";
    assert_eq!(sourced_paths(inside), ["mid.R"]);

    // `mid_local.R` sources `leaf.R` into its own frame, the block's.
    let outside = "p <- \"old.R\"; local(source(\"mid_local.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(outside), ["mid_local.R", "old.R"]);

    let inside = "p <- \"old.R\"; local({ source(\"mid_local.R\", local = TRUE); source(p) })";
    assert_eq!(sourced_paths(inside), ["mid_local.R", "leaf.R"]);
}

// In R, the block reads `private.R` and the script reads `leaf.R` when the
// sourced file writes `p` to the global environment, by `source()` or
// `assign()`. When it writes `p` in its own frame, the block reads `leaf.R`
// and the script keeps `old.R`.
#[test]
fn test_global_writes_of_a_privately_sourced_file_after_a_private_binding() {
    let block = |mid: &str| {
        format!(
            "p <- \"old.R\"; local({{ p <- \"private.R\"; source(\"{mid}\", local = TRUE); source(p) }})"
        )
    };
    let script = |mid: &str| {
        format!("p <- \"old.R\"; local({{ p <- \"private.R\"; source(\"{mid}\", local = TRUE) }}); source(p)")
    };

    for mid in ["mid.R", "mid_assign.R"] {
        assert_eq!(sourced_paths(&block(mid)), [mid]);
        assert_eq!(sourced_paths(&script(mid)), [mid]);
    }
    for mid in ["leaf.R", "mid_local.R"] {
        assert_eq!(sourced_paths(&block(mid)), [mid, "leaf.R"]);
        assert_eq!(sourced_paths(&script(mid)), [mid, "old.R"]);
    }
}

// The report doesn't say whether `mid_private.R` also binds `p` in its own
// frame after its global write, so neither frame gets an exact value. In R,
// the block reads `private.R` and the script reads `leaf.R`.
#[test]
fn test_global_write_survives_a_later_binding_of_the_same_name() {
    assert_eq!(
        global_writes("w/mid_private.R"),
        (vec!["p".to_string()], false)
    );

    let block = "p <- \"old.R\"; local({ source(\"mid_private.R\", local = TRUE); source(p) })";
    assert_eq!(sourced_paths(block), ["mid_private.R"]);
    let script = "p <- \"old.R\"; local(source(\"mid_private.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(script), ["mid_private.R"]);

    // `mid_private_local.R` writes `p` only in its own frame.
    assert_eq!(global_writes("w/mid_private_local.R"), (vec![], false));
    let block =
        "p <- \"old.R\"; local({ source(\"mid_private_local.R\", local = TRUE); source(p) })";
    assert_eq!(sourced_paths(block), ["mid_private_local.R", "private.R"]);
    let script = "p <- \"old.R\"; local(source(\"mid_private_local.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(script), ["mid_private_local.R", "old.R"]);
}

// A global write counts when a call selects the global environment while the
// file loads, including in a `local()` body, but not from a function body
// that may never run, or from a top-level assignment.
#[test]
fn test_global_writes_come_from_calls_that_run_while_loading() {
    assert_eq!(global_writes("w/mid.R"), (vec!["p".to_string()], false));
    assert_eq!(
        global_writes("w/mid_block.R"),
        (vec!["p".to_string()], false)
    );
    assert_eq!(global_writes("w/mid_fn.R"), (vec![], false));
    assert_eq!(global_writes("w/leaf.R"), (vec![], false));

    let main = "p <- \"old.R\"; local(source(\"mid_block.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(main), ["mid_block.R"]);
    let main = "p <- \"old.R\"; local(source(\"mid_fn.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(main), ["mid_fn.R", "old.R"]);
    let main = "p <- \"old.R\"; local(source(\"leaf.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(main), ["leaf.R", "old.R"]);
}

// `fwd.R` sources `mid.R` into its own frame, and `mid.R`'s global write
// still lands in the global environment.
#[test]
fn test_global_writes_are_forwarded_across_private_sources() {
    assert_eq!(global_writes("w/fwd.R"), (vec!["p".to_string()], false));
    let main = "p <- \"old.R\"; local(source(\"fwd.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(main), ["fwd.R"]);
}

// The unknown target makes the report incomplete. The known write to `p`
// still counts, and the scan keeps the unrelated value of `q`.
#[test]
fn test_unknown_global_writes_keep_named_ones() {
    assert_eq!(
        global_writes("w/mid_unknown.R"),
        (vec!["p".to_string()], true)
    );
    let main = "p <- \"old.R\"; q <- \"other.R\"; local(source(\"mid_unknown.R\", local = TRUE)); \
                source(p); source(q)";
    assert_eq!(sourced_paths(main), ["mid_unknown.R", "other.R"]);
}

// `mid.R` writes the script's `p`. Oak also allows for a write in the
// innermost block, where `mid.R` runs. Neither can change the outer
// block's private `p`.
#[test]
fn test_global_writes_leave_intermediate_frames_alone() {
    let main =
        "p <- \"old.R\"; local({ p <- \"private.R\"; local(source(\"mid.R\", local = TRUE)); \
                source(p) }); source(p)";
    assert_eq!(sourced_paths(main), ["mid.R", "private.R"]);
}

// `fwd_block.R` forwards `mid.R`'s global write of `p`. Reporting it as
// `NON_EXPORTED` too would wrongly invalidate the intervening block's
// `"private.R"`. R then reads `"leaf.R"` in the script, but Oak knows only
// that the global `p` may have changed.
#[test]
fn test_forwarded_global_write_from_a_block_leaves_intermediate_frames_alone() {
    assert_eq!(write_kinds("w/fwd_block.R", "p"), WriteKinds::GLOBAL);
    let main = "p <- \"old.R\"; local({ p <- \"private.R\"; \
                local(source(\"fwd_block.R\", local = TRUE)); source(p) }); source(p)";
    assert_eq!(sourced_paths(main), ["fwd_block.R", "private.R"]);
}

// In `fwd_block_assign.R`, `assign()` with `inherits = TRUE` reaches the
// block that binds `p <- "private.R"`. The forwarded global write can change
// the script's `p` too, so neither read has an exact path.
#[test]
fn test_inheriting_write_beside_a_forwarded_global_write_still_escapes() {
    assert_eq!(
        write_kinds("w/fwd_block_assign.R", "p"),
        WriteKinds::GLOBAL
            .union(WriteKinds::NON_EXPORTED)
            .union(WriteKinds::SUPER)
    );
    let main = "p <- \"old.R\"; local({ p <- \"private.R\"; \
                local(source(\"fwd_block_assign.R\", local = TRUE)); source(p) }); source(p)";
    assert_eq!(sourced_paths(main), ["fwd_block_assign.R"]);

    // A global source of the same file forwards the mix, so the block's `p`
    // still can't be trusted.
    assert!(write_kinds("w/fwd_block_assign_global.R", "p").contains(WriteKinds::NON_EXPORTED));
    let main = "p <- \"old.R\"; local({ p <- \"private.R\"; \
                local(source(\"fwd_block_assign_global.R\", local = TRUE)); source(p) }); source(p)";
    assert_eq!(sourced_paths(main), ["fwd_block_assign_global.R"]);
}

// Each file sources the next, ending with `fwd_block.R`, which writes `p` only
// globally. Run in the global environment, each file's frame is the global
// one, but run privately it isn't, so none of them reports a write to its own
// frame. In R, the block reads `"private.R"` and the script reads `"leaf.R"`.
#[test]
fn test_global_write_forwarded_by_a_global_source_leaves_intermediate_frames_alone() {
    for mid in [
        "fwd_block_global.R",
        "fwd_block_global_block.R",
        "fwd_block_global_2.R",
        "fwd_block_global_private.R",
    ] {
        assert_eq!(
            write_kinds(&format!("w/{mid}"), "p"),
            WriteKinds::GLOBAL,
            "{mid}"
        );
        let main = format!(
            "p <- \"old.R\"; local({{ p <- \"private.R\"; \
             local(source(\"{mid}\", local = TRUE)); source(p) }}); source(p)"
        );
        assert_eq!(sourced_paths(&main), [mid, "private.R"]);
    }
}

// When both files run in the global environment, the last write wins
// regardless of whether it explicitly selects that environment.
#[test]
fn test_global_writes_between_scripts_keep_their_values() {
    assert_eq!(
        sourced_paths("p <- \"old.R\"; source(\"mid.R\"); source(p)"),
        ["mid.R", "leaf.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"old.R\"; source(\"mid_private.R\"); source(p)"),
        ["mid_private.R", "private.R"]
    );
}

// A package file's frame is its namespace, not the global environment, so a
// global source from its block writes a frame the scan doesn't track.
#[test]
fn test_global_source_from_a_package_block_ends_the_value() {
    let mut db = TestDb::new();
    let (_, a, _) = package_workspace(&mut db, "ws/proj/data-raw/prep.R");
    assert_eq!(package_paths(&db, a), ["set.R"]);
}

// Reordering the package files reruns `file_frame_is_global()` but doesn't
// change its answer for `data-raw/prep.R`, so the script keeps its index.
#[test]
fn test_collation_change_keeps_the_index_of_a_package_script() {
    let mut db = TestDb::new();
    let (pkg, a, script) = package_workspace(&mut db, "ws/proj/data-raw/prep.R");
    let b = File::new(
        &db,
        file_path("ws/proj/R/b.R"),
        FileRevision::zero(),
        Some("b <- 1\n".to_string()),
        Some(pkg),
    );
    pkg.set_source_files(&mut db, vec![a, b]);
    assert_eq!(package_paths(&db, script), ["set.R", "y.R"]);
    let frame_runs = db.executions_for("file_frame_is_global", script);
    let index_runs = db.executions_for("File::semantic_index", script);

    pkg.set_source_files(&mut db, vec![b, a]);

    assert_eq!(package_paths(&db, script), ["set.R", "y.R"]);
    assert_eq!(
        db.executions_for("file_frame_is_global", script),
        frame_runs + 1
    );
    assert_eq!(
        db.executions_for("File::semantic_index", script),
        index_runs
    );
}

// `source("set.R")` always writes globally. Only while `extra.R` runs as
// a standalone script does that write replace its top-level `p`.
#[test]
fn test_loader_status_decides_where_a_global_source_from_a_block_writes() {
    let mut db = TestDb::new();
    let (pkg, a, extra) = package_workspace(&mut db, "ws/proj/R/extra.R");
    assert_eq!(package_paths(&db, extra), ["set.R", "y.R"]);

    pkg.set_scripts(&mut db).to(Vec::new());
    pkg.set_source_files(&mut db, vec![a, extra]);
    assert_eq!(package_paths(&db, extra), ["set.R"]);

    pkg.set_source_files(&mut db, vec![a]);
    pkg.set_scripts(&mut db).to(vec![extra]);
    assert_eq!(package_paths(&db, extra), ["set.R", "y.R"]);
}

const PACKAGE_BLOCK: &str = "p <- \"x.R\"\nlocal(source(\"set.R\"))\nsource(p)\n";

/// Both `R/a.R` and `script_path` contain [`PACKAGE_BLOCK`], but only
/// `R/a.R` is in the package's load order. `set.R` changes `p` to `"y.R"`
/// in the global environment. Returns the package and the two files in
/// that order.
fn package_workspace(db: &mut TestDb, script_path: &str) -> (Package, File, File) {
    let (pkg, members) = make_package(db, "proj", Namespace::default(), &[(
        "ws/proj/R/a.R",
        PACKAGE_BLOCK,
    )]);
    let script = File::new(
        db,
        file_path(script_path),
        FileRevision::zero(),
        Some(PACKAGE_BLOCK.to_string()),
        Some(pkg),
    );
    pkg.set_scripts(db).to(vec![script]);
    let scripts: Vec<File> = [
        ("ws/proj/set.R", "p <- \"y.R\"\n"),
        ("ws/proj/x.R", ""),
        ("ws/proj/y.R", ""),
    ]
    .iter()
    .map(|(path, contents)| {
        File::new(
            db,
            file_path(path),
            FileRevision::zero(),
            Some(contents.to_string()),
            None,
        )
    })
    .collect();
    let root = workspace_root(db, "ws/proj");
    root.set_packages(db).to(vec![pkg]);
    root.set_scripts(db).to(scripts);
    db.workspace_roots().set_roots(db).to(vec![root]);
    (pkg, members[0], script)
}

/// The paths `file` sources, as [`sourced_paths()`] lists them.
fn package_paths(db: &TestDb, file: File) -> Vec<String> {
    file.source_sites(db)
        .iter()
        .map(|site| {
            assert!(site.target().is_some());
            site.path().to_string()
        })
        .collect()
}

// A settings file that sources helpers globally still supplies exact values
// for the names it binds in its own frame.
#[test]
fn test_private_settings_keep_their_own_values() {
    let main = "local({\n  source(\"settings.R\", local = TRUE)\n  source(model_file, local = TRUE)\n  library(backend, character.only = TRUE)\n  source(\"plot.R\", local = private)\n  fit()\n})\n";
    assert_eq!(sourced_paths(main), ["settings.R", "linear.R", "plot.R"]);

    let mut db = TestDb::new();
    let file = setup(&mut db, main);
    let attaches: Vec<String> = file
        .semantic_index(&db)
        .semantic_calls()
        .iter()
        .filter_map(|call| match call.kind() {
            SemanticCallKind::Attach { package, .. } => Some(package.clone()),
            SemanticCallKind::Source { .. } => None,
        })
        .collect();
    assert_eq!(attaches, ["splines"]);

    let offset = main.rfind("fit()").unwrap();
    let definitions: Vec<String> = file
        .resolve_at(&db, TextSize::from(offset as u32))
        .into_iter()
        .map(|definition| {
            let origin = definition.file(&db);
            origin.path(&db).file_name().unwrap().to_string()
        })
        .collect();
    assert_eq!(definitions, ["linear.R"]);
}

// R reads `"leaf.R"` from the global environment. The walk places the
// imports of `mid.R` in the block without a separate definition for its
// global write, so only `p <- "old.R"` reaches the script's read.
#[test]
#[ignore = "the walk doesn't place the global writes of a file sourced into a block"]
fn test_global_write_of_a_privately_sourced_file_reaches_the_script() {
    let main = "p <- \"old.R\"; local(source(\"mid.R\", local = TRUE)); p";
    assert_eq!(reaching(main, "p"), ["leaf.R: p <- \"leaf.R\""]);
}

// In R, `mid_inner.R` binds `p <- "inner.R"` in its own frame, the block,
// then writes `leaf.R`'s `p` to the global environment, so the block reads
// `inner.R`. The report of `mid_inner.R` has only its final binding of `p`,
// the import from `leaf.R`, so the read reaches the block's earlier `p` and
// `leaf.R`'s, and misses `inner.R`.
#[test]
#[ignore = "the report of a sourced file doesn't say which of its bindings stay in its own frame"]
fn test_private_binding_of_a_sourced_file_before_its_global_write_reaches_the_block() {
    let main = "local({ p <- \"private.R\"; source(\"mid_inner.R\", local = TRUE); p })";
    assert_eq!(reaching(main, "p })"), ["mid_inner.R: p <- \"inner.R\""]);
}

// Both files set `p <- "inner.R"`, source `leaf.R` globally, then copy `p`
// to `q`. Only in the global frame does the copy see `"leaf.R"`. In a private
// frame it sees `"inner.R"`, so the exported constant needs a global frame.
#[test]
fn test_constant_read_after_a_global_write_requires_a_global_frame() {
    for mid in ["w/mid_q_block.R", "w/mid_q.R"] {
        assert_eq!(
            export_constant(mid, "q"),
            Some(path_constant("leaf.R", true))
        );
    }
    assert_eq!(
        sourced_paths("p <- \"inner.R\"; local(source(\"leaf.R\")); q <- p; source(q)"),
        ["leaf.R", "leaf.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"inner.R\"; source(\"leaf.R\"); q <- p; source(q)"),
        ["leaf.R", "leaf.R"]
    );
}

// Even inside `local()`, `source()` defaults to the global environment.
#[test]
fn test_global_importer_trusts_a_constant_requiring_a_global_frame() {
    for mid in ["mid_q_block.R", "mid_q.R"] {
        let main = format!("source(\"{mid}\"); source(q)");
        assert_eq!(sourced_paths(&main), [mid, "leaf.R"]);
        let main = format!("local(source(\"{mid}\")); source(q)");
        assert_eq!(sourced_paths(&main), [mid, "leaf.R"]);
    }
}

// R would read `"inner.R"` in either private frame. Oak has only the global
// result, so it imports the binding of `q` without an exact value.
#[test]
fn test_private_importer_withholds_a_constant_requiring_a_global_frame() {
    for mid in ["mid_q_block.R", "mid_q.R"] {
        let main = format!("local({{ source(\"{mid}\", local = TRUE); source(q) }})");
        assert_eq!(sourced_paths(&main), [mid]);
        let main = format!("f <- function() {{ source(\"{mid}\", local = TRUE); source(q) }}");
        assert_eq!(sourced_paths(&main), [mid]);
    }
}

// An alias inherits the global frame requirement. So does a join even if
// both arms give `"leaf.R"` globally, because `q <- p` can give `"inner.R"`
// in a private frame while `q <- "leaf.R"` cannot.
#[test]
fn test_aliases_and_joins_keep_the_global_frame_requirement() {
    assert_eq!(
        export_constant("w/mid_q_alias.R", "r"),
        Some(path_constant("leaf.R", true))
    );
    assert_eq!(
        export_constant("w/mid_q_join.R", "q"),
        Some(path_constant("leaf.R", true))
    );
    for (mid, name) in [("mid_q_alias.R", "r"), ("mid_q_join.R", "q")] {
        let main = format!("local({{ source(\"{mid}\", local = TRUE); source({name}) }})");
        assert_eq!(sourced_paths(&main), [mid]);
        let main = format!("source(\"{mid}\"); source({name})");
        assert_eq!(sourced_paths(&main), [mid, "leaf.R"]);
    }
}

// `q <- "x.R"` doesn't read the global write, so a private importer can use
// it.
#[test]
fn test_independent_overwrite_drops_the_global_frame_requirement() {
    assert_eq!(
        export_constant("w/mid_q_over.R", "q"),
        Some(path_constant("x.R", false))
    );
    let main = "local({ source(\"mid_q_over.R\", local = TRUE); source(q) })";
    assert_eq!(sourced_paths(main), ["mid_q_over.R", "x.R"]);
}

// Oak indexes both scripts in the global environment, so both can copy
// `q` to `r` but must keep its global frame requirement. When sourced
// privately, `reexport_local.R` also runs `mid_q_block.R` privately, so
// R copies `"inner.R"` instead.
#[test]
fn test_reexported_constant_keeps_the_global_frame_requirement() {
    for reexport in ["reexport.R", "reexport_local.R"] {
        assert_eq!(
            export_constant(&format!("w/{reexport}"), "r"),
            Some(path_constant("leaf.R", true))
        );
        let main = format!("local({{ source(\"{reexport}\", local = TRUE); source(r) }})");
        assert_eq!(sourced_paths(&main), [reexport]);
        let main = format!("source(\"{reexport}\"); source(r)");
        assert_eq!(sourced_paths(&main), [reexport, "leaf.R"]);
    }
}

// Only the block's `q` loses its exact value. The private import doesn't
// write to the script's `q`.
#[test]
fn test_withheld_constant_leaves_the_script_binding_alone() {
    let main = "q <- \"a.R\"; local(source(\"mid_q_block.R\", local = TRUE)); source(q)";
    assert_eq!(sourced_paths(main), ["mid_q_block.R", "a.R"]);
}

// `leaf_return.R` binds `return <- 1` in the global frame. When
// `mid_return_block.R` runs globally, the bare call `return(1)` in
// `evalq()` skips that scalar and calls base `return()`, so `q` stays
// `"x.R"`. In a private frame the script's own `return()` survives, so
// the block goes on and sets `q` to `"inner.R"`. A qualified
// `base::return()` and a skip that needs no frame of the script give
// `"x.R"` for every importer. `k` is `"a.R"` everywhere.
//
// Each row of `rows` gives the same answers in both frames: the exported
// `q` and `k`, then the paths a global and a private importer source
// after the script, from `source(q)` and `source(k)`. In each script of
// `frame_rows`, a global importer sources `x.R` from `source(q)`, `k`
// stays exact, and both importers source `a.R` from `source(k)`. A
// private importer of `q` there is a known gap (see
// `test_a_private_importer_after_a_frame_dependent_return_skip()`).
#[test]
fn test_a_return_reached_by_a_frame_dependent_skip_keeps_unrelated_constants() {
    type Row = (
        &'static str,
        Option<ExportFact<Value>>,
        Option<ExportFact<Value>>,
        &'static [&'static str],
        &'static [&'static str],
    );
    let rows: &[Row] = &[
        (
            "mid_return_block_base.R",
            Some(path_constant("x.R", false)),
            Some(path_constant("a.R", false)),
            &["x.R", "a.R"],
            &["x.R", "a.R"],
        ),
        (
            "mid_return_block_own.R",
            Some(path_constant("x.R", false)),
            Some(path_constant("a.R", false)),
            &["x.R", "a.R"],
            &["x.R", "a.R"],
        ),
        // A qualified call, a formal or a local scalar in the body of the
        // helper `f()`, whose result `q` takes, without the script's frame.
        (
            "mid_return_base.R",
            Some(path_constant("x.R", false)),
            Some(path_constant("a.R", false)),
            &["x.R", "a.R"],
            &["x.R", "a.R"],
        ),
        (
            "mid_return_own_formal.R",
            Some(path_constant("x.R", false)),
            Some(path_constant("a.R", false)),
            &["x.R", "a.R"],
            &["x.R", "a.R"],
        ),
        (
            "mid_return_own_local.R",
            Some(path_constant("x.R", false)),
            Some(path_constant("a.R", false)),
            &["x.R", "a.R"],
            &["x.R", "a.R"],
        ),
    ];
    let mut mismatches = Vec::new();
    for (mid, q, k, global, private) in rows {
        let actual = (
            export_constant(&format!("w/{mid}"), "q"),
            export_constant(&format!("w/{mid}"), "k"),
            sourced_paths(&format!("source(\"{mid}\"); source(q); source(k)")),
            sourced_paths(&format!(
                "local({{ source(\"{mid}\", local = TRUE); source(q); source(k) }})"
            )),
        );
        let sourced_after = |paths: &[&str]| -> Vec<String> {
            std::iter::once(mid.to_string())
                .chain(paths.iter().map(|path| path.to_string()))
                .collect()
        };
        let expected = (
            q.clone(),
            k.clone(),
            sourced_after(global),
            sourced_after(private),
        );
        if actual != expected {
            mismatches.push((mid, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());

    // The same choice in the body of the helper `f()`, whose result `q`
    // takes: `"x.R"` globally, `"inner.R"` privately. Skipping a formal or
    // a local scalar first still reaches the script's frame.
    let frame_rows = [
        "mid_return_block.R",
        "mid_return.R",
        "mid_return_formal.R",
        "mid_return_local.R",
    ];
    let mut frame_mismatches = Vec::new();
    for mid in frame_rows {
        let actual = (
            export_constant(&format!("w/{mid}"), "k"),
            sourced_paths(&format!("source(\"{mid}\"); source(q); source(k)")),
            sourced_paths(&format!(
                "local({{ source(\"{mid}\", local = TRUE); source(k) }})"
            )),
        );
        let expected = (
            Some(path_constant("a.R", false)),
            vec![mid.to_string(), String::from("x.R"), String::from("a.R")],
            vec![mid.to_string(), String::from("a.R")],
        );
        if actual != expected {
            frame_mismatches.push((mid, actual));
        }
    }
    assert_eq!(frame_mismatches, Vec::new());
}

// Known gap (D63): in a private frame each script sets `q` to `"inner.R"`,
// so R sources `inner.R` from `source(q)`. The skip that reaches base
// `return()` relies only on the script's frame being global, which Oak
// doesn't carry to the result. Oak exports `q = "x.R"` without the global
// frame requirement, and the private importer sources `x.R`.
#[test]
#[ignore = "known gap (D63): a private importer gets the global frame's `q` after a frame-dependent `return()` skip"]
fn test_a_private_importer_after_a_frame_dependent_return_skip() {
    let mids = [
        "mid_return_block.R",
        "mid_return.R",
        "mid_return_formal.R",
        "mid_return_local.R",
    ];
    let mut mismatches = Vec::new();
    for mid in mids {
        let actual = sourced_paths(&format!(
            "local({{ source(\"{mid}\", local = TRUE); source(q) }})"
        ));
        if actual != [mid, "inner.R"] {
            mismatches.push((mid, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

// `leaf_d.R` writes either `1` or `2` to the global `d`. When `mid_c.R`
// runs globally, `c <- d` gives `c` no single constant, but a bare call
// can skip it and reach `base::c()`. A private `d` could be a function.
// For example, `local({ d <- function(x) "b.R"; source("mid_c.R", local = TRUE) })`
// binds `c` to the block's function.
#[test]
fn test_private_importer_withholds_a_callee_kind_requiring_a_global_frame() {
    let mut db = TestDb::new();
    let files = setup_files(&mut db, "");
    let index = FILES
        .iter()
        .position(|(file, _)| *file == "w/mid_c.R")
        .unwrap();
    let mid = files[index];
    assert_eq!(mid.export_values(&db).get("c"), None);
    assert_eq!(
        mid.semantic_index(&db).export_callee("c"),
        ExportFact::new(CalleeKind::NonFunction, true)
    );

    assert_eq!(sourced_paths("source(\"mid_c.R\"); source(c(\"a.R\"))"), [
        "mid_c.R", "a.R"
    ]);
    assert_eq!(
        sourced_paths("local({ source(\"mid_c.R\", local = TRUE); source(c(\"a.R\")) })"),
        ["mid_c.R"]
    );
}

// When `mid_skip.R` runs globally, `source("leaf.R")` makes `p` a string,
// so the bare call `g()` in `h()` skips the formal bound to it and calls
// the outer `g()`, giving `"x.R"`. In a private frame `p` stays the
// function, and `h(p)` gives `"inner.R"`. The skip writes nothing, so the
// unrelated `k` stays exact for every importer. A private importer of `q`
// is a known gap (see `test_a_private_importer_after_skipping_a_formal()`).
#[test]
fn test_skipping_a_formal_keeps_unrelated_constants() {
    assert_eq!(
        export_constant("w/mid_skip.R", "k"),
        Some(path_constant("a.R", false))
    );
    assert_eq!(
        sourced_paths("source(\"mid_skip.R\"); source(q); source(k)"),
        ["mid_skip.R", "x.R", "a.R"]
    );
    assert_eq!(
        sourced_paths("local({ source(\"mid_skip.R\", local = TRUE); source(k) })"),
        ["mid_skip.R", "a.R"]
    );
}

// Known gap (D63): R sources `inner.R` from `source(q)`. The skip relies
// only on the script's frame being global, which Oak doesn't carry to the
// result. Oak exports `q = "x.R"` without the global frame requirement,
// and the private importer sources `x.R`.
#[test]
#[ignore = "known gap (D63): a private importer gets the global frame's `q` after skipping a formal"]
fn test_a_private_importer_after_skipping_a_formal() {
    assert_eq!(
        sourced_paths("local({ source(\"mid_skip.R\", local = TRUE); source(q) })"),
        ["mid_skip.R", "inner.R"]
    );
}

// As above, but the helper's effect escapes its frame: globally `h(p)`
// sources `x.R`, privately `inner.R`. The skip doesn't decide `k`, so `k`
// stays exact and both importers source `a.R` from `source(k)`. The
// private frame's writes are a known gap (see
// `test_a_frame_dependent_escaping_effect_reports_the_private_writes()`).
#[test]
fn test_skipping_a_formal_with_an_escaping_effect_keeps_unrelated_constants() {
    assert_eq!(
        export_constant("w/mid_skip_effect.R", "k"),
        Some(path_constant("a.R", false))
    );
    assert_eq!(sourced_paths("source(\"mid_skip_effect.R\"); source(k)"), [
        "mid_skip_effect.R",
        "a.R"
    ]);
    assert_eq!(
        sourced_paths("local({ source(\"mid_skip_effect.R\", local = TRUE); source(k) })"),
        ["mid_skip_effect.R", "a.R"]
    );
}

// Known gap (D63): in a private frame `h(p)` sources `inner.R`, which
// writes the global `inner`. Oak follows the global frame's `g()`, so the
// report of `mid_skip_effect.R` lists only `p` and `x` and marks its
// global writes complete. A report that names `inner` or marks the writes
// incomplete would be sound.
#[test]
#[ignore = "known gap (D63): the report misses the global writes of a frame-dependent escaping effect"]
fn test_a_frame_dependent_escaping_effect_reports_the_private_writes() {
    let (names, incomplete) = global_writes("w/mid_skip_effect.R");
    assert!(incomplete || names.contains(&String::from("inner")));
}

// Both versions export `q = "leaf.R"`. Replacing `q <- p` with a literal
// changes only the frame requirement, which must invalidate the private
// importer's cached result.
#[test]
fn test_qualification_change_invalidates_a_private_importer() {
    let main = "local({ source(\"mid_q_block.R\", local = TRUE); source(q) })";
    let mut db = TestDb::new();
    let files = setup_files(&mut db, main);
    let index = FILES
        .iter()
        .position(|(file, _)| *file == "w/mid_q_block.R")
        .unwrap();
    let (mid, main) = (files[index], files[files.len() - 1]);
    assert_eq!(package_paths(&db, main), ["mid_q_block.R"]);

    let text = FILES[index].1;
    let literal = text.replace("q <- p", "q <- \"leaf.R\"");
    mid.set_source_text_override(&mut db).to(Some(literal));
    assert_eq!(
        mid.export_values(&db).get("q"),
        Some(&path_constant("leaf.R", false))
    );
    assert_eq!(package_paths(&db, main), ["mid_q_block.R", "leaf.R"]);

    mid.set_source_text_override(&mut db)
        .to(Some(text.to_string()));
    assert_eq!(
        mid.export_values(&db).get("q"),
        Some(&path_constant("leaf.R", true))
    );
    assert_eq!(package_paths(&db, main), ["mid_q_block.R"]);
}

// With `inherits = TRUE`, R searches outward from the block and finds the
// script's `p`. Oak can identify `p` even through `nm` and reports it as a
// `<<-` target. It can't tell which frame receives the write, so neither
// read has an exact path.
#[test]
fn test_inheriting_assign_of_a_privately_sourced_file_escapes() {
    for mid in ["mid_inherits.R", "mid_inherits_nm.R"] {
        assert_eq!(write_kinds(&format!("w/{mid}"), "p"), WriteKinds::SUPER);
        let main = format!("p <- \"old.R\"; local(source(\"{mid}\", local = TRUE)); source(p)");
        assert_eq!(sourced_paths(&main), [mid]);
        let main =
            format!("p <- \"old.R\"; local({{ source(\"{mid}\", local = TRUE); source(p) }})");
        assert_eq!(sourced_paths(&main), [mid]);
    }
}

// A later private `p <- "inner.R"` binds `p` in the block, but the inheriting
// `assign()` has already searched outward and changed the script's `p`. R
// loads `other.R` whether the call names `p` literally or through `nm`,
// with an omitted environment or with `base::environment()`, and when
// `inherits` may be `TRUE`. Oak publishes no binding for the explicit
// environment, but still reports `p` as a `<<-` target.
#[test]
fn test_inheriting_assign_before_a_private_binding_escapes() {
    for mid in [
        "mid_inherits_later.R",
        "mid_inherits_env.R",
        "mid_inherits_env_nm.R",
        "mid_inherits_env_maybe.R",
    ] {
        assert!(
            write_kinds(&format!("w/{mid}"), "p").contains(WriteKinds::SUPER),
            "{mid}"
        );
        let main = format!("p <- \"old.R\"; local(source(\"{mid}\", local = TRUE)); source(p)");
        assert_eq!(sourced_paths(&main), [mid]);
    }
}

// `relay` re-exports base `assign()`, so Oak can't select the handler, but
// the call may still be that writer. Its name and starting frame are known,
// so `p` is still a `<<-` target.
#[test]
fn test_inheriting_assign_by_a_possible_writer_is_a_super_target() {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "relay",
        "importFrom(base, assign)\nexport(assign)",
        None,
        "",
    )]);
    let file = setup(
        &mut db,
        "library(relay)\nnm <- \"p\"\nassign(nm, \"other.R\", envir = base::environment(), inherits = TRUE)\np <- \"inner.R\"\n",
    );
    assert!(file
        .export_writes(&db)
        .kinds("p")
        .contains(WriteKinds::SUPER));
}

// With `inherits = FALSE`, `p` is bound in the block's frame only, so the
// script keeps `old.R`.
#[test]
fn test_assign_without_inherits_of_a_privately_sourced_file_stays_private() {
    assert_eq!(
        write_kinds("w/mid_inherits_false.R", "p"),
        WriteKinds::empty()
    );
    let main = "p <- \"old.R\"; local(source(\"mid_inherits_false.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(main), ["mid_inherits_false.R", "old.R"]);

    // The same holds with an explicit `base::environment()`.
    assert_eq!(
        write_kinds("w/mid_inherits_env_false.R", "p"),
        WriteKinds::empty()
    );
    let main =
        "p <- \"old.R\"; local(source(\"mid_inherits_env_false.R\", local = TRUE)); source(p)";
    assert_eq!(sourced_paths(main), ["mid_inherits_env_false.R", "old.R"]);
}
