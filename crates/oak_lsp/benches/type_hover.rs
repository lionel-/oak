//! Type hover on the bench thread, without diagnostics, help or the LSP loop.
//! `calls` measures one call head in a large script. `mixed` measures a
//! sweep over both sides of a `source()` call and inside lazy function bodies.
//! Cold and edit time only the hovers, not setup or the edit. Warm repeats
//! the same hovers without changing the revision. Run without R or the network:
//! `cargo bench --offline -p oak_lsp --features testing --bench type_hover`.

use std::hint::black_box;
use std::path::Path;

use aether_path::FilePath;
use biome_text_size::TextSize;
use criterion::measurement::WallTime;
use criterion::BatchSize;
use criterion::BenchmarkGroup;
use criterion::Criterion;
use criterion::SamplingMode;
use oak_db::OakDatabase;
use oak_lsp::harness::LspHarness;
use oak_lsp::tests::utils::default_package;
use oak_lsp::tests::utils::write_sources;
use oak_lsp::tests::utils::DescriptionWriter;
use oak_lsp::tests::utils::NamespaceWriter;
use oak_scan::DbScan;
use tempfile::TempDir;

fn main() -> anyhow::Result<()> {
    let mut criterion = Criterion::default().sample_size(10).configure_from_args();
    let mut group = criterion.benchmark_group("type_hover");
    group.sampling_mode(SamplingMode::Flat);

    let dir = TempDir::new()?;
    let library = dir.path().join("library");
    let packages = package_script(dir.path(), &library);
    bench(&mut group, "calls", &[packages], || package_db(&library));
    bench(
        &mut group,
        "mixed",
        &mixed_scripts(dir.path()),
        OakDatabase::new,
    );
    group.finish();
    criterion.final_summary();
    Ok(())
}

fn bench(
    group: &mut BenchmarkGroup<'_, WallTime>,
    name: &str,
    scripts: &[Script],
    database: impl Fn() -> OakDatabase,
) {
    let setup = || {
        let mut world = LspHarness::new(database());
        for script in scripts {
            script.open(&mut world, script.source.clone());
        }
        world
    };
    // Keep every hover at the same byte offset after renaming the first target.
    let main = &scripts[0];
    let edited = main.source.replacen("x0 <-", "z0 <-", 1);
    assert_ne!(edited, main.source);
    let edit = |world: &mut LspHarness| main.open(world, edited.clone());

    // Validate every position before measuring, including after invalidation.
    let check = |world: &LspHarness| {
        hover(world, scripts, |actual, expected| {
            assert_eq!(actual, Some(expected))
        });
    };
    let mut world = setup();
    check(&world);
    edit(&mut world);
    check(&world);
    drop(world);

    let run = |world: &LspHarness| {
        hover(world, scripts, |actual, _| {
            black_box(actual);
        });
    };
    group.bench_function(format!("{name}.cold"), |bencher| {
        bencher.iter_batched_ref(setup, |world| run(world), BatchSize::PerIteration);
    });
    group.bench_function(format!("{name}.edit"), |bencher| {
        bencher.iter_batched_ref(
            || {
                let mut world = setup();
                run(&world);
                edit(&mut world);
                world
            },
            |world| run(world),
            BatchSize::PerIteration,
        );
    });
    group.bench_function(format!("{name}.warm"), |bencher| {
        let world = setup();
        run(&world);
        bencher.iter(|| run(&world));
    });
}

fn hover(world: &LspHarness, scripts: &[Script], visit: impl Fn(Option<&str>, &str)) {
    for script in scripts {
        for &(offset, expected) in &script.hovers {
            let result = world
                .type_hover(&script.path, offset)
                .unwrap_or_else(|err| panic!("Type hover failed: {err:?}"));
            visit(result.as_deref(), expected);
        }
    }
}

struct Script {
    path: FilePath,
    source: String,
    hovers: Vec<(TextSize, &'static str)>,
}

impl Script {
    fn new(dir: &Path, name: &str) -> Self {
        Self {
            path: FilePath::from_path_buf(dir.join(name))
                .unwrap_or_else(|| panic!("Invalid script path for {name}")),
            source: String::new(),
            hovers: Vec::new(),
        }
    }

    fn open(&self, world: &mut LspHarness, source: String) {
        world
            .prepare_document(&self.path, source)
            .unwrap_or_else(|err| panic!("Failed to open script: {err:?}"));
    }

    /// Each needle starts at the hovered token in this block, not in an
    /// earlier copy of the same function.
    fn push(&mut self, block: &str, hovers: &[(&str, &'static str)]) {
        for &(needle, expected) in hovers {
            let start = block
                .rfind(needle)
                .unwrap_or_else(|| panic!("Missing {needle}"));
            self.hovers
                .push((TextSize::from((self.source.len() + start) as u32), expected));
        }
        self.source.push_str(block);
    }
}

const PACKAGES: usize = 10;
const FUNCTIONS: usize = 20;

fn package_script(dir: &Path, library: &Path) -> Script {
    let mut script = Script::new(dir, "main.R");
    for package in 0..PACKAGES {
        let name = format!("p{package}");
        let path = library.join(&name);
        DescriptionWriter::new()
            .package(&name)
            .version("1.0.0")
            .write_installed(&path);
        let mut namespace = NamespaceWriter::new();
        let mut source = String::new();
        for function in 0..FUNCTIONS {
            let head = format!("{name}f{function}");
            namespace = namespace.export(&head);
            source.push_str(&format!("{head} <- function(x) x\n"));
        }
        namespace.write(&path);
        write_sources(&path.join("R"), &[("functions.R", &source)]);
        script.source.push_str(&format!("library({name})\n"));
    }
    let mut assignments = String::new();
    for i in 0..3000 {
        let package = i % PACKAGES;
        let function = (i / PACKAGES) % FUNCTIONS;
        assignments.push_str(&format!(
            "x{i} <- paste0(c(\"a\", {i}), undefined{}(1), p{package}f{function}(2))\n",
            i % 100
        ));
    }
    script.push(&assignments, &[("p9f19(2)", "function(x)")]);
    script
}

fn package_db(library: &Path) -> OakDatabase {
    let mut db = OakDatabase::new();
    db.set_library_paths(&[library.to_path_buf()]);
    for package in 0..PACKAGES {
        let name = format!("p{package}");
        let installed = default_package(&db, &name).unwrap_or_else(|| panic!("Missing {name}"));
        db.set_package_sources(installed, &library.join(name).join("R"));
    }
    db
}

/// The cases come from `oak_semantic/tests/integration`. Hover the value of
/// each replacement assignment, not its root, which becomes `Unknown`.
fn mixed_scripts(dir: &Path) -> [Script; 2] {
    const BLOCKS: usize = 100;
    const C: &str = "function(..., recursive = FALSE, use.names = TRUE)";

    let mut main = Script::new(dir, "main.R");
    let mut defs = Script::new(dir, "defs.R");
    main.source.push_str("x0 <- 0L\n");
    for i in 0..BLOCKS {
        main.source.push_str(&format!("input{i} <- 1L\n"));
        defs.push(&format!("copy{i} <- input{i}\n"), &[("input", "1L")]);
    }
    main.source.push_str("source('defs.R')\n");
    for i in 0..BLOCKS {
        main.push(
            &format!(
                r#"input{i} <- "after"
copy{i}
state{i} <- "a"
set{i} <- function() state{i} <<- "b"
work{i} <- function(flag) {{
  captured <- state{i}
  values <- c(TRUE, 2L)
  widened <- c(0.5, "a")
  branch <- if (flag) "a" else "b"
  live <- if (flag) "yes" else {{ stop("exit"); "dead" }}
  growing <- 1
  for (j in 1:3) growing <- c(growing, 1)
  growing
  label <- (names(values) <- "n")
  element <- (values[1] <- 3L)
  obj <- NULL
  field <- (obj$a <- TRUE)
  env <- environment()
  local(env <- 3, env)
  updated <- env
  base::c(1L, "a")
  "c"(2)
  if (flag) c <- globalenv
  c()
}}
"#
            ),
            &[
                ("copy", "1L"),
                ("\"a\"\nset", "\"a\""),
                ("<<-", "\"b\""),
                ("work", "function(flag)"),
                ("captured", "\"a\" | \"b\""),
                ("values <-", "c(1L, 2L)"),
                ("widened", "character[2]"),
                ("branch", "\"a\" | \"b\""),
                ("live", "\"yes\""),
                ("(\"exit\")", "Never"),
                ("\"dead\"", "\"dead\""),
                ("growing\n", "double[?]"),
                ("label", "\"n\""),
                ("element", "3L"),
                ("field", "TRUE"),
                ("env)", "environment"),
                ("updated", "3"),
                ("base::c", C),
                ("\"c\"(2)", C),
                // The head shows both candidates even on revisions that
                // couldn't infer the result of a call to a union.
                ("c()", "(function() -> Environment(.(globalenv()))) | function(..., recursive = FALSE, use.names = TRUE)"),
            ],
        );
    }
    [main, defs]
}
