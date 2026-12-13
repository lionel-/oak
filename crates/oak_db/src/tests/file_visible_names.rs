use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::test_path::file_path;
use crate::tests::test_db::library_root;
use crate::tests::test_db::make_package;
use crate::tests::test_db::set_library_roots;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::BindingKind;
use crate::DbInputs;
use crate::Definition;
use crate::File;
use crate::FileRevision;
use crate::ImportLayer;
use crate::Package;
use crate::VisibleBinding;
use crate::VisibleNames;

/// Split `source` at its `|` marker into the text and the cursor offset.
fn cursor(source: &str) -> (String, TextSize) {
    let offset = source.find('|').unwrap();
    (source.replacen('|', "", 1), TextSize::from(offset as u32))
}

fn make_file(db: &TestDb, path: &str, contents: &str) -> File {
    File::new(
        db,
        file_path(path),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

/// Visible names at the `|` marker of a standalone script.
fn names_at(db: &TestDb, source: &str) -> Vec<String> {
    let (text, offset) = cursor(source);
    let file = make_file(db, "a.R", &text);
    definition_names(db, &file.visible_names_at(db, offset))
}

/// Names whose first binding is a definition, in entry order.
fn definition_names(db: &TestDb, names: &VisibleNames) -> Vec<String> {
    names
        .entries
        .iter()
        .filter(|entry| matches!(entry.bindings[0], VisibleBinding::Definition { .. }))
        .map(|entry| entry.name.text(db).to_string())
        .collect()
}

/// Names bound by an export of `package`, in entry order.
fn package_export_names(db: &TestDb, names: &VisibleNames, package: Package) -> Vec<String> {
    names
        .entries
        .iter()
        .filter(|entry| {
            entry.bindings.iter().any(|binding| {
                matches!(
                    binding,
                    VisibleBinding::PackageExport { package: exporter, .. } if *exporter == package
                )
            })
        })
        .map(|entry| entry.name.text(db).to_string())
        .collect()
}

/// The kinds of `name`'s bindings, in lookup order.
fn binding_kinds(db: &TestDb, names: &VisibleNames, name: &str) -> Vec<BindingKind> {
    let entry = names
        .entries
        .iter()
        .find(|entry| entry.name.text(db) == name)
        .unwrap();
    entry.bindings.iter().map(VisibleBinding::kind).collect()
}

/// The first formal of each of `name`'s definitions, in lookup order.
fn first_formals(db: &TestDb, names: &VisibleNames, name: &str) -> Vec<String> {
    let entry = names
        .entries
        .iter()
        .find(|entry| entry.name.text(db) == name)
        .unwrap();
    entry
        .bindings
        .iter()
        .map(|binding| {
            let VisibleBinding::Definition { definition, .. } = binding else {
                panic!("Expected a definition");
            };
            let Some(function) = definition.function(db) else {
                panic!("Expected a function literal");
            };
            let Some(first) = function.signature(db).formals().first() else {
                panic!("Expected at least one formal");
            };
            first.name().to_string()
        })
        .collect()
}

fn has_package_layer(layers: &[ImportLayer]) -> bool {
    layers
        .iter()
        .any(|layer| matches!(layer, ImportLayer::Import(_) | ImportLayer::Package(_)))
}

/// Register library packages, each with its NAMESPACE text and one `R/` file.
/// Advertise a facts provider so each package is unsettled until [`settle()`].
fn install_library_packages(db: &mut TestDb, packages: &[(&str, &str, &str)]) -> Vec<Package> {
    let mut roots = Vec::new();
    let mut installed = Vec::new();
    for &(name, namespace, source) in packages {
        let namespace = Namespace::parse(namespace).unwrap();
        let path = format!("ws/{name}/R/{name}.R");
        let (package, _) = make_package(db, name, namespace, &[(&path, source)]);
        let root = library_root(db, &format!("libs/{name}"));
        root.set_packages(db).to(vec![package]);
        roots.push(root);
        installed.push(package);
    }
    set_library_roots(db, roots);
    db.package_jobs().set_facts_may_be_computed(db).to(true);
    installed
}

fn settle(db: &mut TestDb, package: Package) {
    let revision = package.description_revision(db);
    package.set_facts_revision(db).to(Some(revision));
}

#[test]
fn test_empty_file_sees_no_names() {
    let db = TestDb::new();
    let file = make_file(&db, "a.R", "");
    let names = file.visible_names_at(&db, TextSize::from(0));
    assert_eq!(names.entries, Vec::new());
    assert!(!names.incomplete);
}

#[test]
fn test_empty_top_level_line_sees_earlier_bindings_only() {
    let db = TestDb::new();
    assert_eq!(names_at(&db, "a <- 1\n|\nb <- 2\n"), vec!["a"]);
    assert_eq!(names_at(&db, "|\na <- 1\n"), Vec::<String>::new());
}

#[test]
fn test_cursor_inside_token() {
    let db = TestDb::new();
    assert_eq!(names_at(&db, "abc <- 1\nab|c\n"), vec!["abc"]);
    // The binding whose name the cursor is in hasn't happened yet.
    assert_eq!(names_at(&db, "ab|c <- 1\n"), Vec::<String>::new());
    assert_eq!(names_at(&db, "f <- function(param) pa|ram\n"), vec![
        "param", "f"
    ]);
}

#[test]
fn test_function_body_sees_its_scopes_bindings_anywhere() {
    // A lazy body sees its own and enclosing bindings regardless of position,
    // innermost scope first. Other functions' bodies stay out.
    let db = TestDb::new();
    let source = "\
a <- 1
f <- function(x) {
  y <- 1
  |
  z <- 2
}
g <- function(w) w
b <- 2
";
    assert_eq!(names_at(&db, source), vec![
        "x", "y", "z", "a", "f", "g", "b"
    ]);
}

#[test]
fn test_eager_local_body_sees_earlier_bindings_only() {
    let db = TestDb::new();
    let source = "\
a <- 1
local({
  x <- 1
  |
  y <- 2
})
b <- 2
";
    assert_eq!(names_at(&db, source), vec!["x", "a"]);
}

#[test]
fn test_unfinished_function_at_end_of_file() {
    let db = TestDb::new();
    assert_eq!(
        names_at(&db, "a <- 1\nf <- function(x) {\n  y <- 1\n  |"),
        vec!["x", "y", "a", "f"]
    );
    assert_eq!(names_at(&db, "a <- 1\nf <- function(x) |"), vec![
        "x", "a", "f"
    ]);
}

#[test]
fn test_end_of_unbraced_body_mid_file() {
    let db = TestDb::new();
    assert_eq!(names_at(&db, "f <- function(x) x|\ng <- 1\n"), vec![
        "x", "f", "g"
    ]);
}

#[test]
fn test_cursor_after_closing_brace() {
    let db = TestDb::new();
    assert_eq!(
        names_at(&db, "f <- function(x) { y <- x }|\ng <- 1\n"),
        vec!["f"]
    );
}

#[test]
fn test_sourced_file_names_after_source_call() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let helpers = make_file(&db, "w/helpers.R", "helper <- function() 1\n");
    let (text, after) = cursor("x <- 1\nsource(\"helpers.R\")\n|");
    let main = make_file(&db, "w/main.R", &text);
    root.set_scripts(&mut db).to(vec![helpers, main]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = main.visible_names_at(&db, after);
    assert_eq!(definition_names(&db, &names), vec!["x", "helper"]);
    let VisibleBinding::Definition {
        definition: helper,
        kind,
    } = names.entries[1].bindings[0]
    else {
        panic!("Expected a definition");
    };
    assert_eq!(helper.file(&db), helpers);
    assert_eq!(kind, BindingKind::Function);

    let before = TextSize::from(text.find("source").unwrap() as u32);
    let names = main.visible_names_at(&db, before);
    assert_eq!(definition_names(&db, &names), vec!["x"]);
}

#[test]
fn test_sourced_file_sees_sourcing_file_names_bound_before_the_call() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(&db, "w/main.R", "x <- 1\nsource(\"helpers.R\")\ny <- 2\n");
    let (text, offset) = cursor("h <- 1\n|");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert_eq!(definition_names(&db, &names), vec!["h", "x"]);
}

#[test]
fn test_sourced_file_sees_the_sourcing_files_binding_at_the_call() {
    // `f <- 0` runs after `helpers.R`, so completion uses the earlier
    // function's definition, kind and formals.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(
        &db,
        "w/main.R",
        "f <- function(a) a\nsource(\"helpers.R\")\nf <- 0\n",
    );
    let (text, offset) = cursor("h <- 1\n|");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert_eq!(definition_names(&db, &names), vec!["h", "f"]);
    assert_eq!(binding_kinds(&db, &names, "f"), vec![BindingKind::Function]);
    assert_eq!(first_formals(&db, &names, "f"), vec!["a"]);

    let VisibleBinding::Definition { definition, .. } = names.entries[1].bindings[0] else {
        panic!("Expected a definition");
    };
    assert_eq!(definition.file(&db), main);
    assert_eq!(
        definition.name_range(&db),
        Some(TextRange::new(TextSize::from(0), TextSize::from(1)))
    );
}

#[test]
fn test_sourcing_files_bindings_at_the_call_take_their_merged_kind() {
    // Either branch can reach the call, so both definitions get the merged
    // unknown kind. The later function does not contribute to that kind.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(
        &db,
        "w/main.R",
        "if (cond) f <- function(a) a else f <- 1\nsource(\"helpers.R\")\nf <- function(b) b\n",
    );
    let (text, offset) = cursor("|\n");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert_eq!(binding_kinds(&db, &names, "f"), vec![
        BindingKind::Unknown,
        BindingKind::Unknown
    ]);
    let entry = names
        .entries
        .iter()
        .find(|entry| entry.name.text(&db) == "f")
        .unwrap();
    let own_kinds: Vec<BindingKind> = entry
        .bindings
        .iter()
        .map(|binding| {
            let VisibleBinding::Definition { definition, .. } = binding else {
                panic!("Expected a definition");
            };
            definition.binding_kind(&db)
        })
        .collect();
    assert_eq!(own_kinds, vec![BindingKind::Unknown, BindingKind::Function]);
}

#[test]
fn test_sourcing_files_replacement_at_the_call_lists_the_replaced_binding() {
    // The replacement reaching the call stands for the function it modifies,
    // which gives the listed binding its kind and formals.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(
        &db,
        "w/main.R",
        "f <- function(a) a\nenvironment(f) <- e\nsource(\"helpers.R\")\n",
    );
    let (text, offset) = cursor("|\n");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert_eq!(binding_kinds(&db, &names, "f"), vec![BindingKind::Function]);
    assert_eq!(first_formals(&db, &names, "f"), vec!["a"]);
    let entry = names
        .entries
        .iter()
        .find(|entry| entry.name.text(&db) == "f")
        .unwrap();
    let VisibleBinding::Definition { definition, .. } = entry.bindings[0] else {
        panic!("Expected a definition");
    };
    assert_eq!(definition.file(&db), main);
    assert_eq!(
        definition.name_range(&db),
        Some(TextRange::new(TextSize::from(0), TextSize::from(1)))
    );
}

#[test]
fn test_sourcing_files_replacement_at_the_call_lists_the_latest_origin_first() {
    // The write modifies either function. The later one, from the `else`
    // arm, comes first, as for competing plain bindings.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(
        &db,
        "w/main.R",
        "if (flag) f <- function(a) a else f <- function(b) b\nenvironment(f) <- e\nsource(\"helpers.R\")\n",
    );
    let (text, offset) = cursor("|\n");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert_eq!(first_formals(&db, &names, "f"), vec!["b", "a"]);
    assert_eq!(binding_kinds(&db, &names, "f"), vec![
        BindingKind::Function,
        BindingKind::Function
    ]);
}

#[test]
fn test_sourcing_files_replacement_without_origin_is_not_listed() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(&db, "w/main.R", "y$a <- 1\nsource(\"helpers.R\")\n");
    let (text, offset) = cursor("|\n");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert!(!names
        .entries
        .iter()
        .any(|entry| entry.name.text(&db) == "y"));
}

#[test]
fn test_sourcing_files_replacement_of_an_import_lists_the_imported_binding() {
    // The write's root reads the `source()` import, which forwards to
    // `donor.R`'s `f`. That definition takes `donor.R`'s kind, as when the
    // import itself reaches the call.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(
        &db,
        "w/main.R",
        "source(\"donor.R\")\nenvironment(f) <- e\nsource(\"helpers.R\")\n",
    );
    let donor = make_file(&db, "w/donor.R", "f <- function(a) a\n");
    let (text, offset) = cursor("|\n");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, donor, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert_eq!(first_formals(&db, &names, "f"), vec!["a"]);
    assert_eq!(binding_kinds(&db, &names, "f"), vec![BindingKind::Function]);
    let entry = names
        .entries
        .iter()
        .find(|entry| entry.name.text(&db) == "f")
        .unwrap();
    let VisibleBinding::Definition { definition, .. } = entry.bindings[0] else {
        panic!("Expected a definition");
    };
    assert_eq!(definition.file(&db), donor);
}

#[test]
fn test_sourcing_files_import_reaching_twice_lists_its_latest_position() {
    // The call may see `a.R`'s `f`, then `b.R`'s, then `a.R`'s again. The
    // latest possible write is `a.R`'s, so it comes first.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(
        &db,
        "w/main.R",
        "source(\"a.R\")\nif (flag) source(\"b.R\")\nif (other) source(\"a.R\")\nsource(\"helpers.R\")\n",
    );
    let a = make_file(&db, "w/a.R", "f <- function(a) a\n");
    let b = make_file(&db, "w/b.R", "f <- function(b) b\n");
    let (text, offset) = cursor("|\n");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, a, b, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert_eq!(first_formals(&db, &names, "f"), vec!["a", "b"]);
}

#[test]
fn test_sourcing_files_replacement_reaching_an_import_twice_lists_its_latest_position() {
    // The write's root may read `a.R`'s `f`, then `b.R`'s, then `a.R`'s
    // again. The latest possible write is `a.R`'s, so it comes first.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(
        &db,
        "w/main.R",
        "source(\"a.R\")\nif (flag) source(\"b.R\")\nif (other) source(\"a.R\")\nenvironment(f) <- e\nsource(\"helpers.R\")\n",
    );
    let a = make_file(&db, "w/a.R", "f <- function(a) a\n");
    let b = make_file(&db, "w/b.R", "f <- function(b) b\n");
    let (text, offset) = cursor("|\n");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, a, b, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert_eq!(first_formals(&db, &names, "f"), vec!["a", "b"]);
}

#[test]
fn test_sourcing_files_bindings_list_the_latest_call_first() {
    // The first and last calls see `donor.R`'s `f`, the middle one sees
    // `main.R`'s. The last call's binding comes first, so completion offers
    // `donor.R`'s signature.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = make_file(
        &db,
        "w/main.R",
        "source(\"donor.R\")\nsource(\"helpers.R\")\nf <- function(b) b\nsource(\"helpers.R\")\nsource(\"donor.R\")\nsource(\"helpers.R\")\n",
    );
    let donor = make_file(&db, "w/donor.R", "f <- function(a) a\n");
    let (text, offset) = cursor("|\n");
    let helpers = make_file(&db, "w/helpers.R", &text);
    root.set_scripts(&mut db).to(vec![main, donor, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = helpers.visible_names_at(&db, offset);
    assert_eq!(first_formals(&db, &names, "f"), vec!["a", "b"]);
    // `main.R`'s `f` merges with the `source()` imports at the other calls.
    assert_eq!(binding_kinds(&db, &names, "f"), vec![
        BindingKind::Function,
        BindingKind::Unknown
    ]);
}

#[test]
fn test_function_body_call_lists_the_eager_calls_bindings_too() {
    // Lookup walks the eager call, which sees `f <- function(a) a`, and the
    // function-body call, which may see the whole file. Completion lists what
    // both find.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main_text = "f <- function(a) a\nsource(\"helpers.R\")\ng <- function() source(\"helpers.R\")\nf <- 42\n";
    let main = make_file(&db, "w/main.R", main_text);
    let helpers_text = "f\n";
    let helpers = make_file(&db, "w/helpers.R", helpers_text);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let first_f = TextRange::new(TextSize::from(0), TextSize::from(1));
    let second_f = TextRange::at(
        TextSize::from(main_text.rfind('f').unwrap() as u32),
        1.into(),
    );
    let ranges = |definitions: Vec<Definition>| -> Vec<Option<TextRange>> {
        definitions
            .into_iter()
            .map(|definition| definition.name_range(&db))
            .collect()
    };

    let goto = helpers.resolve_at(&db, TextSize::from(0));
    assert_eq!(ranges(goto), vec![Some(first_f), Some(second_f)]);

    let names = helpers.visible_names_at(&db, TextSize::from(helpers_text.len() as u32));
    let entry = names
        .entries
        .iter()
        .find(|entry| entry.name.text(&db) == "f")
        .unwrap();
    let listed: Vec<Definition> = entry
        .bindings
        .iter()
        .map(|binding| {
            let VisibleBinding::Definition { definition, .. } = binding else {
                panic!("Expected a definition");
            };
            *definition
        })
        .collect();
    assert_eq!(ranges(listed), vec![Some(first_f), Some(second_f)]);
    assert_eq!(binding_kinds(&db, &names, "f"), vec![
        BindingKind::Function,
        BindingKind::Unknown
    ]);
}

#[test]
fn test_top_level_redefinition_lists_latest_first() {
    let db = TestDb::new();
    let at = |source: &str| {
        let (text, offset) = cursor(source);
        let file = make_file(&db, "a.R", &text);
        file.visible_names_at(&db, offset)
    };

    let names = at("x <- 1\nx <- function(y) y\n|");
    assert_eq!(binding_kinds(&db, &names, "x"), vec![
        BindingKind::Function,
        BindingKind::Unknown
    ]);

    let names = at("x <- function(y) y\nx <- 1\n|");
    assert_eq!(binding_kinds(&db, &names, "x"), vec![
        BindingKind::Unknown,
        BindingKind::Function
    ]);

    let names = at("f <- function(a) 1\nf <- function(b) 2\n|");
    assert_eq!(first_formals(&db, &names, "f"), vec!["b", "a"]);

    // A later binding hasn't run at an eager position.
    let names = at("f <- function(a) 1\nf <- function(b) 2\n|\nf <- function(c) 3\n");
    assert_eq!(first_formals(&db, &names, "f"), vec!["b", "a"]);
}

#[test]
fn test_redefinition_in_function_body_lists_run_bindings_first() {
    let db = TestDb::new();
    let at = |source: &str| {
        let (text, offset) = cursor(source);
        let file = make_file(&db, "a.R", &text);
        file.visible_names_at(&db, offset)
    };

    // The cursor's body has run up to the cursor, so its bindings before the
    // cursor come first, then its later ones, then the enclosing scope's.
    let names = at("\
f <- function(top) 1
g <- function() {
  f <- function(a) 1
  f <- function(b) 2
  |
  f <- function(c) 3
  f <- function(d) 4
}
");
    assert_eq!(first_formals(&db, &names, "f"), vec![
        "b", "a", "d", "c", "top"
    ]);

    let names = at("\
g <- function() {
  x <- 1
  x|
  x <- function(b) 2
}
");
    assert_eq!(binding_kinds(&db, &names, "x"), vec![
        BindingKind::Unknown,
        BindingKind::Function
    ]);

    // An enclosing body may have run to its end, so its latest binding comes
    // first wherever it is.
    let names = at("\
g <- function() {
  f <- function(a) 1
  h <- function() {
    |
  }
  f <- function(b) 2
}
");
    assert_eq!(first_formals(&db, &names, "f"), vec!["b", "a"]);

    let names = at("\
local({
  f <- function(a) 1
  f <- function(b) 2
  |
  f <- function(c) 3
})
");
    assert_eq!(first_formals(&db, &names, "f"), vec!["b", "a"]);
}

#[test]
fn test_redefinition_through_file_exports_lists_latest_first() {
    // Both arms of `if`/`else` stay bound after the file runs, so `a.R`
    // exports both, with the later one first.
    let mut db = TestDb::new();
    let (text, in_body) = cursor("g <- function() {\n  |\n}\n");
    let (package, files) = make_package(&mut db, "pkg", Namespace::default(), &[
        (
            "ws/pkg/R/a.R",
            "if (cond) f <- function(a) 1 else f <- function(b) 2\n",
        ),
        ("ws/pkg/R/b.R", &text),
    ]);
    let root = workspace_root(&db, "ws/pkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = files[1].visible_names_at(&db, in_body);
    assert_eq!(first_formals(&db, &names, "f"), vec!["b", "a"]);
}

#[test]
fn test_sourced_bindings_take_the_sourced_files_merged_kind() {
    // Each definition reached through `source()` takes `helpers.R`'s kind for
    // the name, merged across both arms, not its own.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let helpers = make_file(
        &db,
        "w/helpers.R",
        "if (cond) h <- 1 else h <- function() 1\nfun <- function() 1\n",
    );
    let (text, after) = cursor("source(\"helpers.R\")\n|");
    let main = make_file(&db, "w/main.R", &text);
    root.set_scripts(&mut db).to(vec![helpers, main]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = main.visible_names_at(&db, after);
    assert_eq!(binding_kinds(&db, &names, "h"), vec![
        BindingKind::Unknown,
        BindingKind::Unknown
    ]);
    assert_eq!(binding_kinds(&db, &names, "fun"), vec![
        BindingKind::Function
    ]);

    let entry = names
        .entries
        .iter()
        .find(|entry| entry.name.text(&db) == "h")
        .unwrap();
    let VisibleBinding::Definition { definition, .. } = entry.bindings[0] else {
        panic!("Expected a definition");
    };
    assert_eq!(definition.file(&db), helpers);
    assert_eq!(definition.binding_kind(&db), BindingKind::Function);
}

#[test]
fn test_package_file_names_follow_collation_lookup_order() {
    // A function body runs after the whole collation has loaded, so a later
    // sibling ranks above this file's own top level, and an earlier one below.
    // At the top level only earlier siblings have loaded.
    let mut db = TestDb::new();
    let (text, in_body) = cursor("own <- 1\nf <- function() {\n  |\n}\n");
    let (package, files) = make_package(&mut db, "pkg", Namespace::default(), &[
        ("ws/pkg/R/a.R", "first <- 1\n"),
        ("ws/pkg/R/b.R", &text),
        ("ws/pkg/R/c.R", "last <- 1\n"),
    ]);
    let root = workspace_root(&db, "ws/pkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    let b = files[1];

    let names = b.visible_names_at(&db, in_body);
    assert_eq!(definition_names(&db, &names), vec![
        "last", "own", "f", "first"
    ]);

    let top_level = TextSize::from(text.find("f <-").unwrap() as u32);
    let names = b.visible_names_at(&db, top_level);
    assert_eq!(definition_names(&db, &names), vec!["own", "first"]);
}

#[test]
fn test_attached_packages_count_before_they_contribute_names() {
    let mut db = TestDb::new();
    let packages = install_library_packages(&mut db, &[
        // No NAMESPACE exports and no indexed sources yet.
        ("pending", "", ""),
        (
            "pkgb",
            "export(bfun)\n",
            "bfun <- function() 1\ninternal <- 2\n",
        ),
    ]);
    let (pending, pkgb) = (packages[0], packages[1]);

    let (text, offset) = cursor("library(pending)\nlibrary(pkgb)\n|");
    let file = make_file(&db, "a.R", &text);

    // Before the attaches, neither package is read.
    assert!(!file.visible_names_at(&db, TextSize::from(0)).incomplete);

    let names = file.visible_names_at(&db, offset);
    assert!(names.incomplete);
    assert_eq!(
        package_export_names(&db, &names, pending),
        Vec::<String>::new()
    );
    assert_eq!(package_export_names(&db, &names, pkgb), vec!["bfun"]);

    // `pending` contributes no names but still makes the answer incomplete.
    settle(&mut db, pkgb);
    assert!(file.visible_names_at(&db, offset).incomplete);
    settle(&mut db, pending);
    assert!(!file.visible_names_at(&db, offset).incomplete);
}

#[test]
fn test_attached_workspace_package_ignores_settlement() {
    // A workspace package's files are already scanned, so nothing about it is
    // pending, even though its names are visible.
    let mut db = TestDb::new();
    db.package_jobs()
        .set_facts_may_be_computed(&mut db)
        .to(true);
    let namespace = Namespace::parse("export(wfun)\n").unwrap();
    let (package, _) = make_package(&mut db, "wpkg", namespace, &[(
        "ws/wpkg/R/a.R",
        "wfun <- function() 1\n",
    )]);
    let root = workspace_root(&db, "ws/wpkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let (text, offset) = cursor("library(wpkg)\n|");
    let file = make_file(&db, "a.R", &text);
    let names = file.visible_names_at(&db, offset);

    assert_eq!(package_export_names(&db, &names, package), vec!["wfun"]);
    assert_eq!(package.facts_revision(&db), None);
    assert!(!names.incomplete);
}

#[test]
fn test_local_binding_kind_differs_from_top_level_namesake() {
    let db = TestDb::new();
    let at = |source: &str| {
        let (text, offset) = cursor(source);
        let file = make_file(&db, "a.R", &text);
        file.visible_names_at(&db, offset)
    };

    let names = at("inner <- function() 1\nouter <- function() {\n  inner <- 1\n  |\n}\n");
    assert_eq!(binding_kinds(&db, &names, "inner"), vec![
        BindingKind::Unknown,
        BindingKind::Function
    ]);

    let names = at("inner <- 1\nouter <- function() {\n  inner <- function() 1\n  |\n}\n");
    assert_eq!(binding_kinds(&db, &names, "inner"), vec![
        BindingKind::Function,
        BindingKind::Unknown
    ]);
}

#[test]
fn test_local_function_kind() {
    let db = TestDb::new();
    let (text, offset) = cursor("outer <- function(x) {\n  helper <- function() 1\n  |\n}\n");
    let file = make_file(&db, "a.R", &text);
    let names = file.visible_names_at(&db, offset);
    assert_eq!(binding_kinds(&db, &names, "helper"), vec![
        BindingKind::Function
    ]);
    assert_eq!(binding_kinds(&db, &names, "x"), vec![BindingKind::Unknown]);
}

#[test]
fn test_package_export_kind() {
    let mut db = TestDb::new();
    let packages = install_library_packages(&mut db, &[(
        "pkg",
        "export(fun, value)\n",
        "fun <- function() 1\nvalue <- 2\n",
    )]);
    let pkg = packages[0];

    let (text, offset) = cursor("library(pkg)\n|");
    let file = make_file(&db, "a.R", &text);
    let names = file.visible_names_at(&db, offset);
    assert_eq!(names.entries[0].bindings, vec![
        VisibleBinding::PackageExport {
            package: pkg,
            kind: BindingKind::Function,
        }
    ]);
    assert_eq!(binding_kinds(&db, &names, "value"), vec![
        BindingKind::Unknown
    ]);
}

#[test]
fn test_unsettled_reexport_source_makes_answer_incomplete() {
    // `foo`'s kind comes from `source`, so `source`'s pending sources can
    // change the answer although it's never attached.
    let mut db = TestDb::new();
    let packages = install_library_packages(&mut db, &[
        ("source", "export(foo)\n", ""),
        ("reexport", "importFrom(source, foo)\nexport(foo)\n", ""),
    ]);
    let (source, reexport) = (packages[0], packages[1]);
    settle(&mut db, reexport);

    let (text, offset) = cursor("library(reexport)\n|");
    let file = make_file(&db, "a.R", &text);
    let names = file.visible_names_at(&db, offset);
    assert!(names.incomplete);
    assert_eq!(package_export_names(&db, &names, reexport), vec!["foo"]);

    settle(&mut db, source);
    assert!(!file.visible_names_at(&db, offset).incomplete);
}

#[test]
fn test_attached_package_lazy_data_is_visible() {
    let mut db = TestDb::new();
    let packages = install_library_packages(&mut db, &[("pkg", "", "")]);
    let pkg = packages[0];
    pkg.set_lazy_data(&mut db, vec!["dataset".to_string()]);

    let (text, offset) = cursor("library(pkg)\n|");
    let file = make_file(&db, "a.R", &text);
    let names = file.visible_names_at(&db, offset);
    assert_eq!(package_export_names(&db, &names, pkg), vec!["dataset"]);
}

#[test]
fn test_namespace_import_lazy_data_is_not_visible() {
    // R's imports environment holds `dep`'s exports but not its lazy data,
    // which `dep::dataset` or an attach would reach.
    let mut db = TestDb::new();
    let packages = install_library_packages(&mut db, &[(
        "dep",
        "export(fun)\n",
        "fun <- function() 1\n",
    )]);
    let dep = packages[0];
    dep.set_lazy_data(&mut db, vec!["dataset".to_string(), "fun".to_string()]);

    let namespace = Namespace::parse("import(dep)\n").unwrap();
    let (text, offset) = cursor("f <- function() {\n  |\n}\n");
    let (package, files) = make_package(&mut db, "pkg", namespace, &[("ws/pkg/R/a.R", &text)]);
    let root = workspace_root(&db, "ws/pkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = files[0].visible_names_at(&db, offset);
    assert_eq!(package_export_names(&db, &names, dep), vec!["fun"]);
    assert!(names.incomplete);

    settle(&mut db, dep);
    assert!(!files[0].visible_names_at(&db, offset).incomplete);
}

#[test]
fn test_imports_at_agrees_on_the_cursor_scope() {
    // A library attached after the function is visible from its body only, so
    // both queries must place each cursor in the same scope.
    let mut db = TestDb::new();
    install_library_packages(&mut db, &[("pkg", "", "")]);

    let cases = [
        ("f <- function(x) x|\nlibrary(pkg)\n", true),
        ("f <- function(x) |\nlibrary(pkg)\n", true),
        ("library(pkg)\nf <- function(x) {\n  |", true),
        ("f <- function(x) { x }|\nlibrary(pkg)\n", false),
        ("f <- function(x) x\n|\nlibrary(pkg)\n", false),
    ];
    for (source, in_function) in cases {
        let (text, offset) = cursor(source);
        let file = make_file(&db, "a.R", &text);

        let names = file.visible_names_at(&db, offset);
        let layers = file.imports_at(&db, offset);
        // `pkg` is unsettled, so the answer is incomplete exactly when the
        // layers attach it.
        assert_eq!(names.incomplete, has_package_layer(&layers));
        assert_eq!(
            definition_names(&db, &names).contains(&"x".to_string()),
            in_function
        );
    }
}

/// Each named entry's `export_blocked` flag, in the given order.
fn export_blocked(db: &TestDb, names: &VisibleNames, wanted: &[&str]) -> Vec<bool> {
    wanted
        .iter()
        .map(|name| {
            names
                .entries
                .iter()
                .find(|entry| entry.name.text(db) == name)
                .unwrap()
                .export_blocked
        })
        .collect()
}

#[test]
fn test_pattern_package_without_sources_blocks_later_exports_it_matches() {
    // `pat` is attached last, so it ranks before `exp`. Its pattern matches
    // `filter` but not `other`.
    let mut db = TestDb::new();
    let packages = install_library_packages(&mut db, &[
        (
            "exp",
            "export(filter, other)\n",
            "filter <- function() 1\nother <- function() 2\n",
        ),
        ("pat", "export(own)\nexportPattern(\"^f\")\n", ""),
    ]);
    let pat = packages[1];
    pat.set_source_files(&mut db, Vec::new());

    let (text, offset) = cursor("library(exp)\nlibrary(pat)\n|\n");
    let file = make_file(&db, "a.R", &text);
    let names = file.visible_names_at(&db, offset);
    assert_eq!(
        export_blocked(&db, &names, &["filter", "other", "own"]),
        vec![true, false, false]
    );

    // A pattern package ranking after the export doesn't block it.
    let (text, offset) = cursor("library(pat)\nlibrary(exp)\n|\n");
    let file = make_file(&db, "b.R", &text);
    let names = file.visible_names_at(&db, offset);
    assert_eq!(export_blocked(&db, &names, &["filter", "other"]), vec![
        false, false
    ]);
}

#[test]
fn test_pattern_package_with_known_names_does_not_block() {
    let mut db = TestDb::new();
    let packages = install_library_packages(&mut db, &[
        (
            "exp",
            "export(filter, other)\n",
            "filter <- function() 1\nother <- function() 2\n",
        ),
        ("pat", "export(own)\nexportPattern(\"^f\")\n", ""),
    ]);
    let pat = packages[1];
    pat.set_source_files(&mut db, Vec::new());
    pat.set_export_names(
        &mut db,
        Some(vec![String::from("fun"), String::from("own")]),
    );

    let (text, offset) = cursor("library(exp)\nlibrary(pat)\n|\n");
    let file = make_file(&db, "a.R", &text);
    let names = file.visible_names_at(&db, offset);
    assert_eq!(package_export_names(&db, &names, pat), vec!["fun", "own"]);
    assert_eq!(binding_kinds(&db, &names, "fun"), vec![
        BindingKind::Unknown
    ]);
    assert_eq!(
        export_blocked(&db, &names, &["filter", "other", "own"]),
        vec![false, false, false]
    );

    // Unknown names, as after a failed read, keep the blocker.
    pat.set_export_names(&mut db, None);
    let names = file.visible_names_at(&db, offset);
    assert_eq!(package_export_names(&db, &names, pat), vec!["own"]);
    assert_eq!(
        export_blocked(&db, &names, &["filter", "other", "own"]),
        vec![true, false, false]
    );
}

#[test]
fn test_base_with_known_names_lists_them() {
    let mut db = TestDb::new();
    let packages = install_library_packages(&mut db, &[("base", "", "")]);
    let base = packages[0];
    base.set_source_files(&mut db, Vec::new());

    let (text, offset) = cursor("|\n");
    let file = make_file(&db, "a.R", &text);
    let names = file.visible_names_at(&db, offset);
    assert_eq!(
        package_export_names(&db, &names, base),
        Vec::<String>::new()
    );

    base.set_export_names(&mut db, Some(vec![String::from("mean")]));
    let names = file.visible_names_at(&db, offset);
    assert_eq!(package_export_names(&db, &names, base), vec!["mean"]);
}

#[test]
fn test_pattern_package_with_sources_does_not_block() {
    let mut db = TestDb::new();
    install_library_packages(&mut db, &[
        ("exp", "export(filter)\n", "filter <- function() 1\n"),
        ("pat", "exportPattern(\"^f\")\n", "fun <- function() 1\n"),
    ]);

    let (text, offset) = cursor("library(exp)\nlibrary(pat)\n|\n");
    let file = make_file(&db, "a.R", &text);
    let names = file.visible_names_at(&db, offset);
    assert_eq!(export_blocked(&db, &names, &["filter", "fun"]), vec![
        false, false
    ]);
}

#[test]
fn test_import_from_unknown_package_blocks_later_exports() {
    // `importFrom(missing, filter)` binds `filter` ahead of `base`'s export,
    // although the database can't list that binding.
    let mut db = TestDb::new();
    install_library_packages(&mut db, &[(
        "base",
        "",
        "filter <- function() 1\nother <- function() 2\n",
    )]);

    let namespace = Namespace::parse("importFrom(missing, filter)\n").unwrap();
    let (text, offset) = cursor("f <- function() {\n  |\n}\n");
    let (package, files) = make_package(&mut db, "pkg", namespace, &[("ws/pkg/R/a.R", &text)]);
    let root = workspace_root(&db, "ws/pkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = files[0].visible_names_at(&db, offset);
    assert_eq!(export_blocked(&db, &names, &["filter", "other"]), vec![
        true, false
    ]);
}

#[test]
fn test_sourced_replacement_lists_the_replaced_binding() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let helpers = make_file(
        &db,
        "w/helpers.R",
        "foo <- function(a, b) a + b\nenvironment(foo) <- e\n",
    );
    let (text, after) = cursor("source(\"helpers.R\")\n|");
    let script = make_file(&db, "w/script.R", &text);
    root.set_scripts(&mut db).to(vec![helpers, script]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = script.visible_names_at(&db, after);
    assert_eq!(first_formals(&db, &names, "foo"), vec!["a"]);
    let entry = names
        .entries
        .iter()
        .find(|entry| entry.name.text(&db) == "foo")
        .unwrap();
    let VisibleBinding::Definition { definition, .. } = entry.bindings[0] else {
        panic!("Expected a definition");
    };
    assert_eq!(definition.file(&db), helpers);
    assert_eq!(
        definition.name_range(&db),
        Some(TextRange::new(TextSize::from(0), TextSize::from(3)))
    );
}

#[test]
fn test_local_replacement_lists_the_replaced_binding() {
    let db = TestDb::new();
    let (text, after) = cursor("foo <- function(a) 1\nfoo$x <- 2\n|");
    let file = make_file(&db, "a.R", &text);

    let names = file.visible_names_at(&db, after);
    assert_eq!(definition_names(&db, &names), vec!["foo"]);
    assert_eq!(first_formals(&db, &names, "foo"), vec!["a"]);
}

#[test]
fn test_sibling_replacement_lists_the_replaced_binding() {
    let mut db = TestDb::new();
    let (text, top_level) = cursor("|\n");
    let (package, files) = make_package(&mut db, "pkg", Namespace::default(), &[
        ("ws/pkg/R/a.R", "foo <- function(a) 1\n"),
        ("ws/pkg/R/b.R", "foo$x <- 2\n"),
        ("ws/pkg/R/c.R", &text),
    ]);
    let root = workspace_root(&db, "ws/pkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let names = files[2].visible_names_at(&db, top_level);
    assert_eq!(first_formals(&db, &names, "foo"), vec!["a"]);
}
