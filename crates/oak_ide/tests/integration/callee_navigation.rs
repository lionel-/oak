//! Check the type of the head, definition targets, references and rename
//! against the same occurrences. `at` selects one-byte names.

use std::sync::Arc;
use std::sync::Mutex;

use biome_rowan::TextRange;
use oak_db::lookup_counts;
use oak_db::package_fetch_demand;
use oak_db::reset_lookup_counts;
use oak_db::File;
use oak_db::Name;
use oak_db::NoSite;
use oak_db::OakDatabase;
use oak_db::SupplierOutcome;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::prepare_rename;
use oak_ide::rename;
use oak_ide::static_signature_help;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::Resolver;
use oak_semantic::SemanticModel;
use oak_semantic::Type;
use salsa::plumbing::AsId;
use salsa::Setter;

use super::support::add_workspace_package;
use super::support::default_package;
use super::support::edit_pairs;
use super::support::edited_text;
use super::support::install_library_package;
use super::support::install_library_package_files;
use super::support::offset;
use super::support::offset_of;
use super::support::pairs;
use super::support::place_in_workspace_scripts;
use super::support::upsert;

type Site = (File, TextRange);

fn at(db: &OakDatabase, file: File, needle: &str) -> Site {
    (file, TextRange::at(offset_of(db, file, needle), offset(1)))
}

fn head(db: &OakDatabase, (file, range): Site, expected: &str) {
    let ty = SemanticModel::new(db, file).type_at(range.start()).unwrap();
    assert_eq!(ty.display(db).to_string(), expected);
    for target in goto_definition(db, file, range.start()) {
        let start = target.focus_range.start();
        // A workspace search omits installed uses. Search from an
        // installed use itself to include its package.
        if !file
            .package(db)
            .is_some_and(|package| package.is_installed(db))
        {
            let references = find_references(db, target.file, start, true);
            assert!(pairs(&references).contains(&(file, range)));
        }
        // Installed sites can describe a different build than the shipped
        // declaration. An unknown head does not constrain its possible sites.
        if ty.contains(db, Type::Unknown) ||
            target
                .file
                .package(db)
                .is_some_and(|package| package.is_installed(db))
        {
            continue;
        }
        let binding = SemanticModel::new(db, target.file).type_at(start).unwrap();
        let members = match binding {
            Type::Union(union) => union.elements(db),
            _ => std::slice::from_ref(&binding),
        };
        assert!(members
            .iter()
            .any(|member| matches!(member, Type::Function(_)) && ty.contains(db, *member)));
    }
}

fn check(
    db: &OakDatabase,
    (file, range): Site,
    targets: &[Site],
    refs: &[Site],
    edits: Result<&[Site], &str>,
) {
    let start = range.start();
    let definitions: Vec<_> = goto_definition(db, file, start)
        .into_iter()
        .map(|target| (target.file, target.focus_range))
        .collect();
    assert_eq!(definitions, targets);
    assert_eq!(pairs(&find_references(db, file, start, true)), refs);
    let result = rename(db, file, start, "renamed");
    assert_eq!(
        result
            .map(|edits| edit_pairs(&edits))
            .map_err(|error| error.to_string())
            .as_deref()
            .map_err(String::as_str),
        edits
    );
}

/// Check a definition and a use in different files from both cursor
/// positions. References and edits list the cursor's file first.
fn check_both_ends(db: &OakDatabase, definition: Site, call: Site) {
    let targets = [definition];
    let sites = [definition, call];
    check(db, definition, &targets, &sites, Ok(&sites));
    let sites = [call, definition];
    check(db, call, &targets, &sites, Ok(&sites));
}

fn refuse(db: &OakDatabase, (file, range): Site, message: &str) {
    assert_eq!(
        prepare_rename(db, file, range.start())
            .unwrap_err()
            .to_string(),
        message
    );
    assert_eq!(
        rename(db, file, range.start(), "renamed")
            .unwrap_err()
            .to_string(),
        message
    );
}

const BASE_C: &str = "function(..., recursive = FALSE, use.names = TRUE)";
const INSTALLED: &str = "Can't rename: symbol is defined in an installed package.";
const NO_BASE_C: &str = "Can't rename: `c` may also be `base::c`, which can't be edited.";

#[test]
fn scalar_before_base_with_and_without_sources() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "main.R", "c <- 1; c(2)");
    let scalar = at(&db, file, "c <-");
    let call = at(&db, file, "c(2)");
    head(&db, call, BASE_C);
    check(&db, scalar, &[scalar], &[scalar], Ok(&[scalar]));
    check(&db, call, &[], &[], Err(NO_BASE_C));
    refuse(&db, call, NO_BASE_C);

    let base = install_library_package(&mut db, "base", &["c"], "c.R", "c <- function(x) x");
    let function = at(&db, base, "c <-");
    head(&db, call, BASE_C);
    check(&db, scalar, &[scalar], &[scalar], Ok(&[scalar]));
    check(&db, call, &[function], &[call], Err(INSTALLED));
    check(
        &db,
        function,
        &[function],
        &[function, call],
        Err(INSTALLED),
    );
    refuse(&db, call, INSTALLED);
}

#[test]
fn only_scalar_has_no_fallback_target() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "main.R", "x <- 1; x(2)");
    let scalar = at(&db, file, "x <-");
    let call = at(&db, file, "x(2)");
    head(&db, call, "Unknown");
    check(&db, scalar, &[scalar], &[scalar], Ok(&[scalar]));
    check(
        &db,
        call,
        &[],
        &[],
        Err("Can't rename: symbol has no binding in the workspace."),
    );
}

#[test]
fn parameters_aliases_unknown_and_exiting_initializers_keep_the_binding() {
    for (code, binding, callee, ty) in [
        ("function(f) f(1)", "f)", "f(1)", "Unknown"),
        (
            "f <- function(x) x; g <- f; g(1)",
            "g <-",
            "g(1)",
            "function(x)",
        ),
        ("f <- g(); f(2)", "f <-", "f(2)", "Unknown"),
        ("c <- stop(); c(2)", "c <-", "c(2)", "Unknown"),
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "main.R", code);
        let binding = at(&db, file, binding);
        let call = at(&db, file, callee);
        head(&db, call, ty);
        for cursor in [binding, call] {
            assert_eq!(
                prepare_rename(&db, file, cursor.1.start()).unwrap(),
                Some((cursor.1, callee[..1].to_owned()))
            );
            check(
                &db,
                cursor,
                &[binding],
                &[binding, call],
                Ok(&[binding, call]),
            );
        }
    }
}

#[test]
fn scalar_in_a_different_frame_is_not_a_reference_or_a_veto() {
    for scope in [
        "local({ f <- 1; f(2) })",
        "run <- function() { f <- 1; f(2) }",
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "main.R", &format!("f <- function(x) x; {scope}"));
        let outer = at(&db, file, "f <- function");
        let scalar = at(&db, file, "f <- 1");
        let call = at(&db, file, "f(2)");
        head(&db, call, "function(x)");
        check(&db, scalar, &[scalar], &[scalar], Ok(&[scalar]));
        for cursor in [outer, call] {
            check(&db, cursor, &[outer], &[outer, call], Ok(&[outer, call]));
        }
    }
}

#[test]
fn mixed_frame_keeps_only_the_functions_and_refuses_to_split_the_writes() {
    // The index does not say which write replaces which. Even disjoint
    // branches are conservatively refused within a single snapshot.
    for branch in [
        "if (flag) f <- function(x) x else",
        "f <- function(x) x; if (flag)",
    ] {
        let mut db = OakDatabase::new();
        let code = format!("f <- function(y) y\nlocal({{ {branch}\nf <- 1; f(2) }})");
        let file = upsert(&mut db, "main.R", &code);
        let outer = at(&db, file, "f <- function(y)");
        let inner = at(&db, file, "f <- function(x)");
        let scalar = at(&db, file, "f <- 1");
        let call = at(&db, file, "f(2)");
        let message = "Can't rename: `f` is reassigned to a non-function at main.R:3:1, so renaming would change which function `f()` calls.";
        head(&db, call, "function(x) | function(y)");
        check(&db, scalar, &[scalar], &[scalar], Ok(&[scalar]));
        for function in [inner, outer] {
            assert_eq!(
                prepare_rename(&db, file, function.1.start()).unwrap(),
                Some((function.1, "f".to_owned()))
            );
            check(&db, function, &[function], &[function, call], Err(message));
        }
        check(
            &db,
            call,
            &[inner, outer],
            &[outer, inner, call],
            Err(message),
        );
        refuse(&db, call, message);
        let report = Resolver::new(&db)
            .suppliers_at(file, call.1.start())
            .unwrap();
        assert_eq!(
            report.paths[0]
                .suppliers
                .iter()
                .map(|supplier| supplier.outcome)
                .collect::<Vec<_>>(),
            [SupplierOutcome::Mixed, SupplierOutcome::EndsPath]
        );
    }
}

#[test]
fn a_single_mixed_write_moves_both_members() {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "main.R",
        "f <- function(x) x; local({ f <- if (flag) function(y) y else 1; f(2) })",
    );
    let outer = at(&db, file, "f <- function");
    let inner = at(&db, file, "f <- if");
    let call = at(&db, file, "f(2)");
    head(&db, call, "function(y) | function(x)");
    let all = [outer, inner, call];
    check(&db, call, &[inner, outer], &all, Ok(&all));
    for function in [outer, inner] {
        check(&db, function, &[function], &[function, call], Ok(&all));
    }
}

#[test]
fn later_round_checks_the_linked_use_but_not_an_unrelated_call() {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "main.R",
        "c <- if (flag) function(x) x else 1; c(1); if (p) c <- 2; c",
    );
    let call = at(&db, file, "c(1)");
    let scalar = at(&db, file, "c <- 2");
    let function = at(&db, file, "c <- if");
    head(&db, call, &format!("function(x) | {BASE_C}"));
    refuse(&db, call, NO_BASE_C);
    for cursor in [scalar, function] {
        assert_eq!(
            rename(&db, file, cursor.1.start(), "other")
                .unwrap_err()
                .to_string(),
            NO_BASE_C
        );
    }
    let file = upsert(&mut db, "main.R", "c(1); c <- function(x) x; c(2)");
    let binding = at(&db, file, "c <-");
    let call = at(&db, file, "c(2)");
    head(&db, call, "function(x)");
    check(
        &db,
        binding,
        &[binding],
        &[binding, call],
        Ok(&[binding, call]),
    );
}

/// Without a call, the body's `source()` keeps the possible site without
/// inferring a type. The known call `load()` adds a view where `f <- 1` is
/// definite, so the bare call infers that definition once to skip it.
#[test]
fn untrusted_file_time_keeps_the_possible_site() {
    for (call_text, inferences) in [("; load()", 1), ("", 0)] {
        let (mut db, executions) = counting_db();
        let main = upsert(
            &mut db,
            "main.R",
            &format!("load <- function() source('h.R'); f <- 1{call_text}"),
        );
        let child = upsert(&mut db, "h.R", "f(2)");
        let write = at(&db, main, "f <-");
        let call = at(&db, child, "f(2)");
        check(&db, call, &[write], &[call, write], Ok(&[call, write]));
        check(&db, write, &[write], &[write, call], Ok(&[write, call]));
        assert_eq!(
            (call_text, executions(&db, "infer_definition_types")),
            (call_text, inferences)
        );
        assert_eq!(executions(&db, "infer_scope_types"), 0);
        head(&db, call, "Unknown");
    }
}

#[test]
fn lazy_caller_overwrites_the_sourced_function_in_the_shared_frame() {
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", "source('h.R')\nf <- 1");
    let child = upsert(&mut db, "h.R", "f <- function(x) x; run <- function() f(2)");
    let scalar = at(&db, main, "f <-");
    let function = at(&db, child, "f <-");
    let call = at(&db, child, "f(2)");
    let message = "Can't rename: `f` is reassigned to a non-function at main.R:2:1, so renaming would change which function `f()` calls.";
    head(&db, call, "function(x)");
    check(&db, scalar, &[scalar], &[scalar], Ok(&[scalar]));
    for cursor in [function, call] {
        check(&db, cursor, &[function], &[function, call], Err(message));
    }
    refuse(&db, call, message);
}

#[test]
fn named_donor_without_a_site_beside_an_editable_write() {
    for installed in [false, true] {
        let mut db = OakDatabase::new();
        if installed {
            install_library_package(&mut db, "donor", &["f"], "a.R", "");
        }
        let package =
            add_workspace_package(&mut db, "wrapper", "export(f)\nimportFrom(donor, f)", &[(
                "a.R",
                "if (p) f <- function(x) x",
            )])[0];
        let file = upsert(&mut db, "main.R", "library(wrapper); f(1)");
        let function = at(&db, package, "f <-");
        let call = at(&db, file, "f(1)");
        let message = "Can't rename: `f` may also be `donor::f`, which can't be edited.";
        head(&db, call, "function(x) | Unknown");
        refuse(&db, call, message);
        check(&db, function, &[function], &[function, call], Err(message));
        check(&db, call, &[function], &[call, function], Err(message));
    }
}

#[test]
fn workspace_alternatives_can_all_be_edited() {
    let mut db = OakDatabase::new();
    let donor = add_workspace_package(&mut db, "donor", "export(f)", &[(
        "a.R",
        "f <- function(y) y",
    )])[0];
    let wrapper =
        add_workspace_package(&mut db, "wrapper", "export(f)\nimportFrom(donor, f)", &[(
            "a.R",
            "if (p) f <- function(x) x",
        )])[0];
    let file = upsert(&mut db, "main.R", "library(wrapper); f(1)");
    let first = at(&db, wrapper, "f <-");
    let second = at(&db, donor, "f <-");
    let call = at(&db, file, "f(1)");
    head(&db, call, "function(x) | function(y)");
    assert_eq!(
        prepare_rename(&db, file, call.1.start()).unwrap(),
        Some((call.1, "f".to_owned()))
    );
    check(
        &db,
        call,
        &[first, second],
        &[call, second, first],
        Ok(&[call, second, first]),
    );
}

#[test]
fn possible_attach_without_a_site_in_this_file_or_its_caller() {
    for caller in [false, true] {
        let mut db = OakDatabase::new();
        install_library_package(&mut db, "mask", &["f"], "a.R", "");
        let body = "run <- function() { if (p) f <- function(x) x; f(1) }";
        let file = if caller {
            upsert(
                &mut db,
                "main.R",
                "source('h.R'); if (flag) library(mask); run()",
            );
            upsert(&mut db, "h.R", body)
        } else {
            upsert(
                &mut db,
                "main.R",
                &format!("if (flag) library(mask); {body}"),
            )
        };
        let function = at(&db, file, "f <-");
        let call = at(&db, file, "f(1)");
        let message = "Can't rename: `f` may also be `mask::f`, which can't be edited.";
        head(&db, call, "function(x) | Unknown");
        refuse(&db, call, message);
        check(&db, function, &[function], &[function, call], Err(message));
        check(&db, call, &[function], &[function, call], Err(message));
    }
}

#[test]
fn a_possible_attach_with_an_installed_definition_refuses_rename() {
    let mut db = OakDatabase::new();
    let mask = install_library_package(&mut db, "mask", &["f"], "a.R", "f <- function(y) y");
    let file = upsert(
        &mut db,
        "main.R",
        "if (flag) library(mask); run <- function() { if (p) f <- function(x) x; f(1) }",
    );
    let function = at(&db, file, "f <-");
    let installed = at(&db, mask, "f <-");
    let call = at(&db, file, "f(1)");
    head(&db, call, "function(x) | Unknown");
    refuse(&db, call, INSTALLED);
    check(
        &db,
        function,
        &[function],
        &[function, call],
        Err(INSTALLED),
    );
    check(
        &db,
        call,
        &[function, installed],
        &[function, call],
        Err(INSTALLED),
    );
}

#[test]
fn a_qualified_installed_use_neither_links_definitions_nor_gets_edited() {
    let mut db = OakDatabase::new();
    let home = add_workspace_package(&mut db, "home", "export(f)", &[(
        "a.R",
        "if (p) f <- function(x) x else f <- function(y) y",
    )])[0];
    let other = install_library_package(
        &mut db,
        "other",
        &["g"],
        "b.R",
        "g <- function() home::f(1)",
    );
    upsert(&mut db, "main.R", "library(other)");
    assert!(oak_db::all_used_files(&db).contains(&other));
    let function = at(&db, home, "f <- function(x)");
    check(&db, function, &[function], &[function], Ok(&[function]));
}

#[test]
fn escaped_string_call_head_is_in_the_candidate_files() {
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", "f <- function() 1; source('h.R')");
    let helper = upsert(&mut db, "h.R", r#""\x66"()"#);
    let function = at(&db, main, "f <-");
    let call = (helper, TextRange::new(offset(0), offset(6)));
    head(&db, call, "function()");
    check(
        &db,
        function,
        &[function],
        &[function, call],
        Ok(&[function, call]),
    );
}

#[test]
fn one_walk_including_the_cursor_and_no_library_inference() {
    for rename_request in [false, true] {
        let (mut db, executions) = counting_db();
        let file = add_workspace_package(&mut db, "home", "export(f)", &[(
            "a.R",
            "f <- function(x) x; f(1); f(2); f(3)",
        )])[0];
        let library = install_library_package(
            &mut db,
            "other",
            &["g"],
            "b.R",
            "g <- function() { if (p) f <- function(y) y; f(4) }",
        );
        library
            .package(&db)
            .unwrap()
            .set_namespace_override(&mut db)
            .to(Some(Namespace::parse("importFrom(home, f)").unwrap()));
        upsert(&mut db, "main.R", "library(other)");
        let local = file_definition(&db, file);
        let installed = file_definition(&db, library);
        assert!(oak_db::all_used_files(&db).contains(&library));
        let call = offset_of(&db, file, "f(2)");
        let expected = ["f <-", "f(1)", "f(2)", "f(3)"].map(|needle| at(&db, file, needle));
        reset_lookup_counts();
        if rename_request {
            assert_eq!(
                edit_pairs(&rename(&db, file, call, "new").unwrap()),
                expected
            );
        } else {
            assert_eq!(pairs(&find_references(&db, file, call, true)), expected);
        }
        assert_eq!(lookup_counts().step_evaluations, 1);
        assert_eq!(executions(&db, "infer_scope_types"), 0);
        assert_eq!(executions(&db, "infer_definition_types"), 1);
        assert_eq!(
            executions(&db, &format!("infer_definition_types({local:?})")),
            1
        );
        assert_eq!(
            executions(&db, &format!("infer_definition_types({installed:?})")),
            0
        );
    }
}

#[test]
fn one_walk_supplies_help_and_only_interactive_lookup_infers() {
    let (mut db, executions) = counting_db();
    install_library_package_files(&mut db, "hint", &[], &[]);
    let file = upsert(
        &mut db,
        "main.R",
        "requireNamespace <- 1; requireNamespace('hint')",
    );
    place_in_workspace_scripts(&mut db, vec![file]);
    let head = offset_of(&db, file, "requireNamespace(");
    assert!(file.name_may_be_in_scope(&db, head));
    assert_eq!(package_fetch_demand(&db), &[]);
    assert_eq!(executions(&db, "infer_definition_types"), 0);
    assert_eq!(executions(&db, "infer_scope_types"), 0);

    reset_lookup_counts();
    let help = static_signature_help(&db, file, offset_of(&db, file, "'hint'")).unwrap();
    assert_eq!(help.parameters.unwrap()[0].name, "package");
    // The local scalar and the missing-base declaration. The page and
    // parameters use the same two steps, with no second head lookup.
    assert_eq!(lookup_counts().step_evaluations, 2);
    assert_eq!(executions(&db, "infer_definition_types"), 1);
    assert_eq!(executions(&db, "infer_scope_types"), 0);
    assert_eq!(executions(&db, "callee_type"), 0);
}

fn file_definition(db: &OakDatabase, file: File) -> salsa::Id {
    file.definition_at(db, offset_of(db, file, "f <-"))
        .unwrap()
        .as_id()
}

fn counting_db() -> (OakDatabase, impl Fn(&OakDatabase, &str) -> usize) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let db = OakDatabase::with_event_callback({
        let events = Arc::clone(&events);
        move |event| {
            if let salsa::EventKind::WillExecute { database_key } = event.kind {
                events.lock().unwrap().push(database_key);
            }
        }
    });
    let executions = move |db: &OakDatabase, query: &str| {
        salsa::attach(db, || {
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|key| format!("{key:?}").contains(query))
                .count()
        })
    };
    (db, executions)
}

#[test]
fn repeated_source_calls_share_the_callers_writes() {
    let mut db = OakDatabase::new();
    let main = upsert(
        &mut db,
        "main.R",
        "f <- function(x) x\nsource('h.R')\nf <- 1\nsource('h.R')",
    );
    let child = upsert(&mut db, "h.R", "f(2)");
    let function = at(&db, main, "f <- function");
    let call = at(&db, child, "f(2)");
    head(&db, call, "function(x)");
    let message = "Can't rename: `f` is reassigned to a non-function at main.R:3:1, so renaming would change which function `f()` calls.";
    check(&db, function, &[function], &[function, call], Err(message));
    check(&db, call, &[function], &[call, function], Err(message));
    refuse(&db, call, message);
}

#[test]
fn loader_sibling_does_not_hide_an_overwrite_in_a_sourcing_frame() {
    let mut db = OakDatabase::new();
    let app = upsert(&mut db, "app.R", "shinyApp(ui, server)");
    let a = upsert(
        &mut db,
        "R/a.R",
        "f <- function(x) x; run <- function() f(2)",
    );
    let b = upsert(&mut db, "R/b.R", "f <- function(y) y");
    let main = upsert(&mut db, "main.R", "source('R/a.R'); f <- 1");
    let other = upsert(&mut db, "other.R", "source('R/a.R')");
    place_in_workspace_scripts(&mut db, vec![app, a, b, main, other]);
    let call = at(&db, a, "f(2)");
    head(&db, call, "function(y) | function(x)");
    let own = at(&db, a, "f <-");
    let sibling = at(&db, b, "f <-");
    let message = "Can't rename: `f` is reassigned to a non-function at main.R:1:18, so renaming would change which function `f()` calls.";
    check(&db, own, &[own], &[own, call], Err(message));
    refuse(&db, call, message);
    check(
        &db,
        call,
        &[sibling, own],
        &[own, call, sibling],
        Err(message),
    );
}

#[test]
fn earlier_caller_scalar_cannot_overwrite_a_sourced_function() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "main.R", "f <- 1; source('h.R')");
    let child = upsert(&mut db, "h.R", "if (p) f <- function(x) x; f(1)");
    let function = at(&db, child, "f <-");
    let call = at(&db, child, "f(1)");
    head(&db, call, "function(x)");
    for cursor in [function, call] {
        check(
            &db,
            cursor,
            &[function],
            &[function, call],
            Ok(&[function, call]),
        );
    }
}

#[test]
fn earlier_sourced_scalar_cannot_overwrite_a_callers_function() {
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", "source('h.R'); f <- function(x) x");
    let child = upsert(&mut db, "h.R", "f <- 1; run <- function() f(2)");
    let function = at(&db, main, "f <-");
    let call = at(&db, child, "f(2)");
    head(&db, call, "function(x)");
    check(
        &db,
        function,
        &[function],
        &[function, call],
        Ok(&[function, call]),
    );
    check(
        &db,
        call,
        &[function],
        &[call, function],
        Ok(&[call, function]),
    );
}

#[test]
fn masking_location_is_relative_with_a_utf16_column() {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "tests/utils.R",
        "f <- function(x) x\n'🌲'; if (p) f <- 1; f(2)",
    );
    place_in_workspace_scripts(&mut db, vec![file]);
    let call = at(&db, file, "f(2)");
    head(&db, call, "function(x)");
    refuse(&db, call, "Can't rename: `f` is reassigned to a non-function at tests/utils.R:2:14, so renaming would change which function `f()` calls.");
}

#[test]
fn only_the_supplied_cursor_can_seed_a_search() {
    let mut db = OakDatabase::new();
    let first = upsert(&mut db, "a.R", "f <- function(x) x; f(1)");
    let second = upsert(&mut db, "b.R", "f <- function(y) y; f(2)");
    let name = Name::new(&db, "f");
    let resolver = Resolver::new(&db);
    let cursor = resolver.resolve_at(first, offset_of(&db, first, "f(1)"));
    let other = resolver.resolve_at(second, offset_of(&db, second, "f(2)"));

    for (seed, steps) in [(Some(&cursor), 0), (Some(&other), 1), (None, 1)] {
        reset_lookup_counts();
        let uses = resolver.resolve_uses_of(first, name, seed);
        assert_eq!(uses.len(), 1);
        assert_eq!(&uses[0].resolution, cursor.resolution());
        assert_eq!(lookup_counts().step_evaluations, steps);
    }
}

#[test]
fn rebinding_in_one_scope_bounds_snapshot_comparisons() {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "main.R",
        &"f <- function(x) x; f; f(1); f; f(2)\n".repeat(100),
    );
    let name = Name::new(&db, "f");
    reset_lookup_counts();
    let uses = Resolver::new(&db).resolve_uses_of(file, name, None);
    assert_eq!(uses.len(), 400);
    assert_eq!(lookup_counts().snapshot_comparisons, 398);
}

#[test]
fn installed_namespace_sourcing_a_workspace_script() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "main.R", "library(other); f <- function(x) x");
    let path = file.path(&db).as_path().unwrap();
    let source = format!("source('{path}'); g <- function() f(2)");
    let other = install_library_package(&mut db, "other", &["g"], "b.R", &source);
    let call = at(&db, other, "f(2)");
    let function = at(&db, file, "f <-");
    assert!(oak_db::all_used_files(&db).contains(&other));
    head(&db, call, "function(x)");
    assert_eq!(pairs(&find_references(&db, other, call.1.start(), true)), [
        call, function
    ]);
    check(&db, function, &[function], &[function], Ok(&[function]));
    // Selecting the definition from the installed call still edits only
    // workspace sites.
    check(&db, call, &[function], &[call, function], Ok(&[function]));
}

#[test]
fn stop_before_inferring_a_library_when_an_installed_target_joins() {
    let (mut db, executions) = counting_db();
    let other = install_library_package(
        &mut db,
        "other",
        &["f"],
        "b.R",
        "f <- function(y) y; g <- function() f(2)",
    );
    let main = upsert(
        &mut db,
        "main.R",
        "library(other); if (p) f <- function(x) x; f(1)",
    );
    let installed = file_definition(&db, other);
    let function = at(&db, main, "f <-");
    assert_eq!(
        rename(&db, main, function.1.start(), "new")
            .unwrap_err()
            .to_string(),
        INSTALLED
    );
    assert_eq!(
        executions(&db, &format!("infer_definition_types({installed:?})")),
        0
    );
}

#[test]
fn a_function_used_as_an_alias_value_does_not_own_the_alias_call() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "main.R", "f <- function(x) x; g <- f; g(1)");
    let function = at(&db, file, "f <-");
    let read = at(&db, file, "f;");
    head(&db, at(&db, file, "g(1)"), "function(x)");
    check(
        &db,
        function,
        &[function],
        &[function, read],
        Ok(&[function, read]),
    );
}

#[test]
fn a_declared_reexport_navigates_and_refuses_rename_at_its_real_sites() {
    let mut db = OakDatabase::new();
    let donor = install_library_package(
        &mut db,
        "donor",
        &["current_env"],
        "donor.R",
        "current_env <- function(old) old",
    );
    install_library_package_files(&mut db, "rlang", &[], &[]);
    let front = default_package(&db, "rlang").unwrap();
    let namespace =
        Namespace::parse("export(current_env)\nimportFrom(donor, current_env)").unwrap();
    front.set_namespace_override(&mut db).to(Some(namespace));
    let file = upsert(&mut db, "main.R", "library(rlang); current_env()");
    let range = TextRange::at(offset_of(&db, file, "current_env"), offset(11));
    let call = (file, range);
    let site = (donor, TextRange::at(offset(0), offset(11)));
    check(&db, call, &[site], &[call], Err(INSTALLED));
    refuse(&db, call, INSTALLED);
    assert_eq!(pairs(&find_references(&db, donor, offset(0), true)), [
        site, call
    ]);
}

#[test]
fn a_base_declaration_without_sources_refuses_rename() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "base", &[], &[]);
    let base = default_package(&db, "base").unwrap();
    let file = upsert(&mut db, "main.R", "if (p) c <- function(x) x; c(2)");
    let function = at(&db, file, "c <-");
    let call = at(&db, file, "c(2)");
    head(&db, call, &format!("function(x) | {BASE_C}"));
    let answer = Resolver::new(&db).resolve_at(file, call.1.start());
    assert_eq!(
        answer.resolution().without_site,
        Some(NoSite::Required(base))
    );
    refuse(&db, call, NO_BASE_C);
    check(
        &db,
        function,
        &[function],
        &[function, call],
        Err(NO_BASE_C),
    );
    check(&db, call, &[function], &[function, call], Err(NO_BASE_C));
}

#[test]
fn a_disjoint_installed_call_with_sources_does_not_veto_rename() {
    let mut db = OakDatabase::new();
    let library = install_library_package(&mut db, "other", &["f"], "b.R", "f <- function(y) y");
    let file = upsert(
        &mut db,
        "main.R",
        "library(other); f(1); f <- function(x) x; f(2)",
    );
    let earlier = at(&db, file, "f(1)");
    let function = at(&db, file, "f <-");
    let call = at(&db, file, "f(2)");
    head(&db, earlier, "function(y)");
    check(
        &db,
        earlier,
        &[at(&db, library, "f <-")],
        &[earlier],
        Err(INSTALLED),
    );
    head(&db, call, "function(x)");
    check(
        &db,
        function,
        &[function],
        &[function, call],
        Ok(&[function, call]),
    );
}

#[test]
fn a_string_head_skips_a_scalar() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "main.R", r#"c <- 1; "c"(2)"#);
    let scalar = at(&db, file, "c <-");
    let call = (file, TextRange::new(offset(8), offset(11)));
    head(&db, call, BASE_C);
    check(&db, scalar, &[scalar], &[scalar], Ok(&[scalar]));
    check(&db, call, &[], &[], Err(NO_BASE_C));
}

#[test]
fn replacement_root_links_the_scalar_but_the_call_skips_it() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "main.R", "c <- 1; c(2); names(c) <- 'a'; c");
    let scalar = at(&db, file, "c <-");
    let call = at(&db, file, "c(2)");
    let replacement = at(&db, file, "c)");
    let read = at(&db, file, "c");
    head(&db, call, BASE_C);
    check(&db, call, &[], &[], Err(NO_BASE_C));
    let sites = [scalar, replacement, read];
    for cursor in sites {
        check(&db, cursor, &[scalar], &sites, Ok(&sites));
    }
}

#[test]
fn unrelated_callers_do_not_share_a_mask() {
    let mut db = OakDatabase::new();
    let first = upsert(&mut db, "a.R", "f <- function(x) x; source('h.R')");
    upsert(&mut db, "b.R", "f <- 1; source('h.R')");
    let child = upsert(&mut db, "h.R", "f(2)");
    let call = at(&db, child, "f(2)");
    let function = at(&db, first, "f <-");
    head(&db, call, "function(x)");
    check(
        &db,
        call,
        &[function],
        &[call, function],
        Ok(&[call, function]),
    );
}

#[test]
fn a_directory_sibling_can_be_masked_at_a_later_call() {
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", "sourceDir('R')\nf <- 1\nsource('R/h.R')");
    let sibling = upsert(&mut db, "R/a.R", "f <- function() 'a'");
    let child = upsert(&mut db, "R/h.R", "f()");
    place_in_workspace_scripts(&mut db, vec![main, sibling, child]);
    let function = at(&db, sibling, "f <-");
    let call = at(&db, child, "f()");
    let message = "Can't rename: `f` is reassigned to a non-function at main.R:2:1, so renaming would change which function `f()` calls.";
    check(&db, function, &[function], &[function, call], Err(message));
    check(&db, call, &[function], &[call, function], Err(message));
    refuse(&db, call, message);
    head(&db, call, "Unknown");
}

#[test]
fn a_conditional_own_function_can_be_masked_at_a_later_call() {
    let mut db = OakDatabase::new();
    upsert(
        &mut db,
        "main.R",
        "p <- TRUE\nsource('h.R')\nf <- 1\np <- FALSE\nsource('h.R')",
    );
    let child = upsert(&mut db, "h.R", "if (p) f <- function() 'h'; f()");
    let function = at(&db, child, "f <-");
    let call = at(&db, child, "f()");
    let message = "Can't rename: `f` is reassigned to a non-function at main.R:3:1, so renaming would change which function `f()` calls.";
    head(&db, call, "function()");
    for cursor in [function, call] {
        check(&db, cursor, &[function], &[function, call], Err(message));
    }
    refuse(&db, call, message);
}

#[test]
fn the_first_of_three_calls_can_supply_the_hidden_function() {
    let mut db = OakDatabase::new();
    let main = upsert(
        &mut db,
        "main.R",
        "sourceDir('R')\nf <- 1\nsource('R/h.R')\nf <- 2\nsource('R/h.R')",
    );
    let sibling = upsert(&mut db, "R/a.R", "f <- function() 'a'");
    let child = upsert(&mut db, "R/h.R", "f()");
    place_in_workspace_scripts(&mut db, vec![main, sibling, child]);
    let call = at(&db, child, "f()");
    refuse(&db, call, "Can't rename: `f` is reassigned to a non-function at main.R:2:1, so renaming would change which function `f()` calls.");
}

#[test]
fn a_scalar_before_a_directory_sibling_does_not_mask_it() {
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", "f <- 1\nsource('R/h.R')\nsourceDir('R')");
    let sibling = upsert(&mut db, "R/a.R", "f <- function() 'a'");
    let child = upsert(&mut db, "R/h.R", "f()");
    place_in_workspace_scripts(&mut db, vec![main, sibling, child]);
    let function = at(&db, sibling, "f <-");
    let call = at(&db, child, "f()");
    check(
        &db,
        call,
        &[function],
        &[call, function],
        Ok(&[call, function]),
    );
}

#[test]
fn an_older_scalar_does_not_mask_a_conditional_function_at_the_first_call() {
    let mut db = OakDatabase::new();
    let main = upsert(
        &mut db,
        "main.R",
        "f <- 1\nsource('h.R')\nf <- function(y) y\nsource('h.R')",
    );
    let child = upsert(&mut db, "h.R", "if (p) f <- function(x) x; f(1)");
    let first = at(&db, child, "f <-");
    let second = at(&db, main, "f <- function");
    let call = at(&db, child, "f(1)");
    let sites = [first, call, second];
    check(&db, call, &[first, second], &sites, Ok(&sites));
}

#[test]
fn a_deferred_scalar_can_mask_the_childs_conditional_function() {
    let mut db = OakDatabase::new();
    let main = upsert(
        &mut db,
        "main.R",
        "break_f <- function() f <<- 1; source('h.R'); break_f(); run()",
    );
    let child = upsert(
        &mut db,
        "h.R",
        "if (p) f <- function(x) x; run <- function() f(2)",
    );
    place_in_workspace_scripts(&mut db, vec![main, child]);
    let function = at(&db, child, "f <-");
    let call = at(&db, child, "f(2)");
    head(&db, call, "function(x)");
    for cursor in [function, call] {
        check(&db, cursor, &[function], &[function, call], Err("Can't rename: `f` is reassigned to a non-function at main.R:1:23, so renaming would change which function `f()` calls."));
    }
}

#[test]
fn a_pre_call_scalar_cannot_mask_the_childs_conditional_function() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "main.R", "f <- 1; source('h.R')");
    let child = upsert(
        &mut db,
        "h.R",
        "if (p) f <- function(x) x; run <- function() f(2)",
    );
    let function = at(&db, child, "f <-");
    let call = at(&db, child, "f(2)");
    // The scalar precedes the call, so it cannot hide the function.
    head(&db, call, "function(x)");
    let sites = [function, call];
    for cursor in sites {
        check(&db, cursor, &[function], &sites, Ok(&sites));
    }
}

#[test]
fn simple_escape_in_a_string_head_without_the_literal_name() {
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", "`a b` <- function() 1; source('h.R')");
    let child = upsert(&mut db, "h.R", r#""a\ b"()"#);
    let function = (main, TextRange::new(offset(0), offset(5)));
    let call = (child, TextRange::new(offset(0), offset(6)));
    let targets: Vec<_> = goto_definition(&db, child, call.1.start())
        .into_iter()
        .map(|target| (target.file, target.focus_range))
        .collect();
    assert_eq!(targets, [function]);
    // The index records the decoded name, but the cross-file search must
    // find `h.R` without the literal text `a b`.
    check_both_ends(&db, function, call);
}

#[test]
fn every_spelling_of_a_string_head_is_renamed_from_both_ends() {
    for (definition, head) in [
        ("`a b`", r#""a\ b""#),
        ("`a b`", r#""\x61\x20\x62""#),
        ("`a b`", r#"'\141 b'"#),
        ("`a b`", r#""\u0061\u{20}\U00000062""#),
        ("`a\"b`", r#""a\"b""#),
        ("`a\nb`", r#""a\nb""#),
        ("`a\nb`", "\"a\r\nb\""),
        ("`a\nb`", "\"a\\\r\nb\""),
        ("`\u{e9}`", r#""\xc3\xa9""#),
        ("`\u{1F600}`", r#""\uD83D\uDE00""#),
    ] {
        let mut db = OakDatabase::new();
        let source = format!("{definition} <- function() 42\r\nsource('h.R')\r\n");
        let main = upsert(&mut db, "main.R", &source);
        let child = upsert(&mut db, "h.R", &format!("1\r\n{head}()\r\n"));
        let name = |start: usize, text: &str| {
            TextRange::at(offset(start as u32), offset(text.len() as u32))
        };
        let sites = [(main, name(0, definition)), (child, name(3, head))];
        check_both_ends(&db, sites[0], sites[1]);
        for cursor in sites {
            let edits = rename(&db, cursor.0, cursor.1.start(), "g").unwrap();
            assert_eq!(
                edited_text(&db, main, &edits),
                "g <- function() 42\r\nsource('h.R')\r\n"
            );
            assert_eq!(edited_text(&db, child, &edits), "1\r\ng()\r\n");
        }
    }
}

#[test]
fn an_escaped_spelling_is_not_evidence_of_a_use() {
    let mut db = OakDatabase::new();
    let main = upsert(
        &mut db,
        "main.R",
        "`a b` <- function() 42; source('h.R'); source('data.R'); source('other.R')",
    );
    let child = upsert(&mut db, "h.R", r#""a\ b"(); print("a\ b")"#);
    // `print()` reads its string as a value.
    let data = upsert(&mut db, "data.R", r#"x <- "a\ b"; print("\x61 b")"#);
    let other = upsert(&mut db, "other.R", r#"`a b` <- function() 1; "a\ b"()"#);
    let site = |file, start, end| (file, TextRange::new(offset(start), offset(end)));

    let sites = [site(main, 0, 5), site(child, 0, 6)];
    check_both_ends(&db, sites[0], sites[1]);
    for cursor in sites {
        let edits = rename(&db, cursor.0, cursor.1.start(), "g").unwrap();
        assert_eq!(edited_text(&db, child, &edits), r#"g(); print("a\ b")"#);
        assert!(!edits
            .iter()
            .any(|edit| edit.file == data || edit.file == other));
    }
    let sites = [site(other, 0, 5), site(other, 23, 29)];
    for cursor in sites {
        check(&db, cursor, &sites[..1], &sites, Ok(&sites));
    }
}

#[test]
fn a_string_binding_stays_quoted_when_its_escaped_call_is_renamed() {
    let mut db = OakDatabase::new();
    let main = upsert(
        &mut db,
        "main.R",
        "assign(\"a b\", function() 42); source('h.R')",
    );
    let child = upsert(&mut db, "h.R", r#""a\ b"()"#);
    let sites = [
        (main, TextRange::new(offset(7), offset(12))),
        (child, TextRange::new(offset(0), offset(6))),
    ];
    check_both_ends(&db, sites[0], sites[1]);
    for cursor in sites {
        let edits = rename(&db, cursor.0, cursor.1.start(), "g").unwrap();
        assert_eq!(
            edited_text(&db, main, &edits),
            "assign(\"g\", function() 42); source('h.R')"
        );
        assert_eq!(edited_text(&db, child, &edits), "g()");
    }

    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "main.R", "assign(\"a b\", 42); `a b`");
    let edits = rename(&db, file, offset(7), "g").unwrap();
    assert_eq!(edited_text(&db, file, &edits), "assign(\"g\", 42); g");
}

// Count index executions during rename group expansion. A candidate file
// with no use of `rare` adds no lookup steps. Calling `rename()` would
// also check every workspace file for analysis limits in this fixture.
#[test]
fn ordinary_escapes_do_not_admit_a_file_to_the_search() {
    let work = |source: &str| {
        let (mut db, executions) = counting_db();
        let main = add_workspace_package(&mut db, "home", "", &[("a.R", "rare <- 1; rare")])[0];
        for index in 0..5 {
            let files = [("b.R", source)];
            add_workspace_package(&mut db, &format!("other{index}"), "", &files);
        }
        reset_lookup_counts();
        let model = SemanticModel::new(&db, main);
        let cursor = model.rename_cursor_at(offset(0)).unwrap().unwrap();
        cursor.expand().unwrap();
        (
            executions(&db, "semantic_index"),
            lookup_counts().step_evaluations,
        )
    };
    let ordinary = r#"other <- \(x) paste(x, "\n", "\\d+", "\u00e9")"#;
    assert_eq!(work(ordinary), (1, 1));
    // `\x72` decodes to the `r` in `rare`, so all five files qualify
    // even though none uses `rare`.
    assert_eq!(work(r#"other <- "\x72""#), (6, 1));
}

#[test]
fn an_escaped_function_name_argument_is_renamed_and_stays_quoted() {
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", "`a b` <- function(x) x; source('h.R')");
    let child = upsert(&mut db, "h.R", r#"lapply(1, "a\ b")"#);
    let sites = [
        (main, TextRange::new(offset(0), offset(5))),
        (child, TextRange::new(offset(10), offset(16))),
    ];
    check_both_ends(&db, sites[0], sites[1]);
    for cursor in sites {
        let edits = rename(&db, cursor.0, cursor.1.start(), "g").unwrap();
        assert_eq!(
            edited_text(&db, main, &edits),
            "g <- function(x) x; source('h.R')"
        );
        assert_eq!(edited_text(&db, child, &edits), r#"lapply(1, "g")"#);
    }
}

#[test]
fn only_workspace_uses_link_alternative_definitions_for_rename() {
    for installed in [false, true] {
        let mut db = OakDatabase::new();
        let home = add_workspace_package(&mut db, "home", "export(f)", &[(
            "a.R",
            "if (p) { f <- function(x) x; f(1) } else { f <- function(y) y; f(2) }",
        )])[0];
        let first = at(&db, home, "f <- function(x)");
        let left = at(&db, home, "f(1)");
        let second = at(&db, home, "f <- function(y)");
        let right = at(&db, home, "f(2)");
        let edits =
            |db: &OakDatabase| edit_pairs(&rename(db, home, first.1.start(), "new").unwrap());
        assert_eq!(edits(&db), [first, left]);

        let source = "g <- function() f(3)";
        let namespace = "importFrom(home, f)";
        let other = if installed {
            let file = install_library_package(&mut db, "other", &["g"], "b.R", source);
            let package = file.package(&db).unwrap();
            package
                .set_namespace_override(&mut db)
                .to(Some(Namespace::parse(namespace).unwrap()));
            file
        } else {
            add_workspace_package(&mut db, "other", namespace, &[("b.R", source)])[0]
        };
        upsert(&mut db, "main.R", "library(other)");
        assert!(oak_db::all_used_files(&db).contains(&other));
        let call = at(&db, other, "f(3)");
        let targets: Vec<_> = goto_definition(&db, other, call.1.start())
            .into_iter()
            .map(|target| (target.file, target.focus_range))
            .collect();
        assert_eq!(targets, [first, second]);
        if installed {
            assert_eq!(edits(&db), [first, left]);
        } else {
            assert_eq!(edits(&db), [first, left, second, right, call]);
        }
    }
}

#[test]
fn a_later_workspace_use_can_link_an_installed_definition() {
    let mut db = OakDatabase::new();
    let other = install_library_package(&mut db, "other", &["f"], "b.R", "f <- function(y) y");
    let main = upsert(
        &mut db,
        "main.R",
        "library(other); f <- if (p) function(x) x else 1; f(1); if (q) f <- 2; f",
    );
    let function = at(&db, main, "f <- if");
    let scalar = at(&db, main, "f <- 2");
    // The final value use links the scalar to the first write. Only then
    // can the earlier call bring the installed function into the closure.
    let read = at(&db, main, "f");
    let call = at(&db, main, "f(1)");
    let installed = at(&db, other, "f <-");
    assert_eq!(
        prepare_rename(&db, main, scalar.1.start()).unwrap(),
        Some((scalar.1, "f".to_owned()))
    );
    check(&db, scalar, &[scalar], &[scalar, read], Err(INSTALLED));
    check(
        &db,
        read,
        &[function, scalar],
        &[function, call, scalar, read],
        Err(INSTALLED),
    );
    check(
        &db,
        call,
        &[function, installed],
        &[function, call, read],
        Err(INSTALLED),
    );
}
