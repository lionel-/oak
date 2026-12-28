//! Check the binding, callable and documentation topic at the same call.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::FunctionId;
use oak_db::OakDatabase;
use oak_db::SupplierOutcome;
use oak_ide::argument_values;
use oak_ide::callee_description;
use oak_ide::goto_definition;
use oak_ide::signature_label;
use oak_ide::static_hover;
use oak_ide::static_signature_help;
use oak_ide::BindingOwner;
use oak_index::semantic_index::UseKind;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::ResolvedName;
use oak_semantic::Resolver;
use oak_semantic::SemanticModel;
use oak_semantic::Type;
use salsa::Setter;
use tempfile::TempDir;

use super::support::default_package;
use super::support::install_described_library_packages;
use super::support::install_library_package;
use super::support::install_library_package_files;
use super::support::offset;
use super::support::offset_of;
use super::support::upsert;

fn check_readers(
    db: &OakDatabase,
    file: File,
    name: &str,
    ty: &str,
    sites: &[(File, &str)],
    signature: Option<&str>,
    owner: BindingOwner,
) {
    let start = offset_of(db, file, &format!("{name}("));
    let end = start + TextSize::of(name);
    let cursor = end - offset(1);
    let head = SemanticModel::new(db, file).type_at(cursor).unwrap();
    assert_eq!(head.display(db).to_string(), ty);
    let resolved = Resolver::new(db)
        .resolve_name(file, TextRange::new(start, end))
        .unwrap();
    let value = match resolved {
        ResolvedName::Bare { value, .. } | ResolvedName::Qualified { value, .. } => value,
    };
    assert_eq!(value, head);
    let targets: Vec<_> = goto_definition(db, file, cursor)
        .into_iter()
        .map(|target| (target.file, target.focus_range.start()))
        .collect();
    assert_eq!(
        targets,
        sites
            .iter()
            .map(|&(file, needle)| (file, offset_of(db, file, needle)))
            .collect::<Vec<_>>()
    );

    let hover = static_hover(db, file, cursor).unwrap();
    let help = static_signature_help(db, file, end + offset(1)).unwrap();
    assert_eq!(hover.topic.name, name.rsplit(':').next().unwrap());
    assert_eq!(Some(hover.topic), help.call.topic);
    assert_eq!(hover.parameters, help.parameters);
    assert_eq!(hover.documentation, help.documentation);
    // Compare resolution's formals with those from the head's function members in type order.
    let members = match head {
        Type::Union(union) => union.elements(db),
        _ => std::slice::from_ref(&head),
    };
    let functions: Vec<_> = members
        .iter()
        .filter_map(|member| match member {
            Type::Function(function) => Some(*function),
            _ => None,
        })
        .collect();
    let agreed = FunctionId::agreed_formals(db, &functions);
    let description = callee_description(db, file, help.call.callee_range).description;
    assert_eq!(
        description.as_ref().map(|description| &description.formals),
        agreed.as_ref()
    );
    let expected = agreed.map(|formals| {
        formals
            .iter()
            .map(|formal| {
                let label = match &formal.default {
                    Some(default) => format!("{} = {default}", formal.name),
                    None => formal.name.clone(),
                };
                (formal.name.clone(), label)
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(
        hover.parameters.map(|parameters| parameters
            .into_iter()
            .map(|parameter| (parameter.name, parameter.label))
            .collect::<Vec<_>>()),
        expected
    );
    let label = help.parameters.map(|parameters| {
        signature_label(
            &help.call.callee,
            parameters.iter().map(|parameter| parameter.label.as_str()),
        )
        .text
    });
    assert_eq!(label.as_deref(), signature);
    assert_eq!(description.is_some(), signature.is_some());
    if let Some(description) = description {
        let bindings: Vec<_> = description
            .definitions
            .iter()
            .map(|definition| {
                (
                    definition.file(db),
                    definition.name_range(db).unwrap().start(),
                )
            })
            .collect();
        assert_eq!(bindings, targets);
    }
    assert_eq!(help.documentation.owner(), &owner);
    let pages = help.documentation.page_target().map(|target| {
        target
            .packages()
            .iter()
            .map(|page| page.package().name(db).clone())
            .collect::<Vec<_>>()
    });
    let expected = match owner {
        BindingOwner::Packages(packages) => Some(packages),
        _ => None,
    };
    assert_eq!(pages, expected);
    // The only site override here is a declaration covering competing
    // real and imported sites. A declaration without a site is pinned below.
    let mut owners = Vec::new();
    for (target, _) in &targets {
        let Some(package) = target.package(db) else {
            assert_eq!(help.documentation.owner(), &BindingOwner::UserCode);
            return;
        };
        if !owners.contains(package.name(db)) {
            owners.push(package.name(db).clone());
        }
    }
    if owners.len() > 1 &&
        matches!(members, [Type::Function(function)] if function.declaration(db).is_some())
    {
        assert_eq!(pages, Some(owners[..1].to_vec()));
    } else if !owners.is_empty() {
        // Wrappers can supply fallback pages after the real owner.
        let pages = pages.unwrap();
        assert_eq!(pages[0], owners[0]);
        assert_eq!(
            pages
                .into_iter()
                .filter(|page| owners.contains(page))
                .collect::<Vec<_>>(),
            owners
        );
    }
}

fn packages(names: &[&str]) -> BindingOwner {
    BindingOwner::Packages(names.iter().map(|name| name.to_string()).collect())
}

#[test]
fn scalar_before_base_at_top_level_and_in_a_function() {
    let mut db = OakDatabase::new();
    let base = install_library_package(&mut db, "base", &["c"], "c.R", "c <- function(old) old");
    for code in ["c <- 1; c(2)", "run <- function() { c <- 1; c(2) }"] {
        let file = upsert(&mut db, "main.R", code);
        check_readers(
            &db,
            file,
            "c",
            "function(..., recursive = FALSE, use.names = TRUE)",
            &[(base, "c <-")],
            Some("c(..., recursive = FALSE, use.names = TRUE)"),
            packages(&["base"]),
        );
    }
}

#[test]
fn a_mixed_frame_and_its_outer_function_must_agree() {
    let mut db = OakDatabase::new();
    for (outer, signature) in [("x", Some("f(x)")), ("y", None)] {
        let code = format!("f <- function({outer}) NULL; run <- function() {{ if (flag) f <- function(x) x else f <- 1; f(2) }}");
        let file = upsert(&mut db, "main.R", &code);
        check_readers(
            &db,
            file,
            "f",
            &format!("function(x) | function({outer})"),
            &[
                (file, "f <- function(x) x"),
                (file, &format!("f <- function({outer}) NULL")),
            ],
            signature,
            BindingOwner::UserCode,
        );
        let report = Resolver::new(&db)
            .suppliers_at(file, offset_of(&db, file, "f(2)"))
            .unwrap();
        assert_eq!(report.paths.len(), 1);
        let steps: Vec<_> = report.paths[0]
            .suppliers
            .iter()
            .map(|supplier| supplier.outcome)
            .collect();
        assert_eq!(steps, [SupplierOutcome::Mixed, SupplierOutcome::EndsPath]);
    }
}

#[test]
fn aliases_keep_their_own_binding_and_topic() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(x = 1e3) x");
    for code in [
        "f <- function(x = 1e3) x; g <- f; g(2)",
        "library(pkg); g <- f; g(2)",
        "g <- pkg::f; g(2)",
    ] {
        let file = upsert(&mut db, "main.R", code);
        check_readers(
            &db,
            file,
            "g",
            "function(x = 1e3)",
            &[(file, "g <-")],
            Some("g(x = 1e3)"),
            BindingOwner::UserCode,
        );
    }
}

#[test]
fn scalar_before_an_attached_package_and_a_possible_competitor() {
    let mut db = OakDatabase::new();
    let dir = TempDir::new().unwrap();
    let files = install_described_library_packages(&mut db, dir.path(), &[
        ("pkg", "", "foo <- function(x) x"),
        ("mask", "", "foo <- function(y) y"),
    ]);
    let file = upsert(
        &mut db,
        "main.R",
        "library(pkg); run <- function() { foo <- 1; foo(2) }",
    );
    check_readers(
        &db,
        file,
        "foo",
        "function(x)",
        &[(files[0], "foo <-")],
        Some("foo(x)"),
        packages(&["pkg"]),
    );
    let file = upsert(
        &mut db,
        "main.R",
        "library(pkg); if (flag) library(mask); foo(2)",
    );
    check_readers(
        &db,
        file,
        "foo",
        "function(y) | function(x)",
        &[(files[1], "foo <-"), (files[0], "foo <-")],
        None,
        packages(&["mask", "pkg"]),
    );
}

#[test]
fn a_declared_reexport_uses_the_stub_for_formals_and_real_sites_for_pages() {
    let mut db = OakDatabase::new();
    let donor = install_library_package(
        &mut db,
        "donor",
        &["current_env"],
        "f.R",
        "current_env <- function(old) old",
    );
    let front = install_library_package(&mut db, "rlang", &["current_env"], "f.R", "other <- 1");
    let rlang = default_package(&db, "rlang").unwrap();
    rlang.set_namespace_override(&mut db).to(Some(
        Namespace::parse("export(current_env)\nimportFrom(donor, current_env)").unwrap(),
    ));
    let ty = "function() -> Environment(.(parent.frame()))";
    for conditional in [false, true] {
        let mut sites = vec![(donor, "current_env <-")];
        let mut own = Vec::new();
        let mut pages = packages(&["donor", "rlang"]);
        if conditional {
            front
                .set_source_text_override(&mut db)
                .to(Some("if (flag) current_env <- function(x) x".to_owned()));
            sites.insert(0, (front, "current_env <-"));
            own.push((front, "current_env <-"));
            pages = packages(&["rlang"]);
        }
        for name in ["current_env", "rlang::current_env", "rlang:::current_env"] {
            let file = upsert(&mut db, "main.R", &format!("library(rlang); {name}()"));
            let internal = name.contains(":::");
            check_readers(
                &db,
                file,
                name,
                ty,
                if internal { &own } else { &sites },
                Some(&format!("{name}()")),
                if internal {
                    packages(&["rlang"])
                } else {
                    pages.clone()
                },
            );
        }
    }
}

#[test]
fn a_mixed_reexport_can_agree_on_formals_and_list_both_owners() {
    let mut db = OakDatabase::new();
    let donor = install_library_package(&mut db, "donor", &["f"], "f.R", "f <- function(x) x");
    let wrapper = install_library_package(
        &mut db,
        "wrapper",
        &["f"],
        "f.R",
        "if (flag) f <- function(x) x",
    );
    let package = default_package(&db, "wrapper").unwrap();
    package.set_namespace_override(&mut db).to(Some(
        Namespace::parse("export(f)\nimportFrom(donor, f)").unwrap(),
    ));
    for name in ["f", "wrapper::f"] {
        let file = upsert(&mut db, "main.R", &format!("library(wrapper); {name}(2)"));
        check_readers(
            &db,
            file,
            name,
            "function(x) | function(x)",
            &[(wrapper, "f <-"), (donor, "f <-")],
            Some(&format!("{name}(x)")),
            packages(&["wrapper", "donor"]),
        );
    }
}

#[test]
fn a_single_alias_of_a_union_needs_agreement_including_defaults() {
    let mut db = OakDatabase::new();
    for (default, signature) in [
        ("1e3", Some("g(x = 1e3)")),
        ("1000", Some("g(x = 1e3)")),
        ("1001", None),
    ] {
        let code = format!(
            "f <- if (flag) function(x = 1e3) x else function(x = {default}) x; g <- f; g(2)"
        );
        let file = upsert(&mut db, "main.R", &code);
        check_readers(
            &db,
            file,
            "g",
            &format!("function(x = 1e3) | function(x = {default})"),
            &[(file, "g <-")],
            signature,
            BindingOwner::UserCode,
        );
    }
}

#[test]
fn only_a_single_function_can_show_an_incomplete_parameter_list() {
    let mut db = OakDatabase::new();
    for (rhs, ty, signature) in [
        ("function(x = ) x", "function", Some("f(x)")),
        (
            "if (flag) function(x = ) x else g()",
            "function | Unknown",
            Some("f(x)"),
        ),
        (
            "if (flag) function(x, 1, y) x else function(x) x",
            "function | function(x)",
            None,
        ),
        (
            "if (flag) function(x = , y) x else function(x) x",
            "function | function(x)",
            None,
        ),
        (
            "if (flag) function(x = 1, 2) x else function(x = 1.0) x",
            "function | function(x = 1.0)",
            None,
        ),
    ] {
        let file = upsert(&mut db, "main.R", &format!("f <- {rhs}; f(1)"));
        check_readers(
            &db,
            file,
            "f",
            ty,
            &[(file, "f <-")],
            signature,
            BindingOwner::UserCode,
        );
    }
}

#[test]
fn missing_base_has_a_signature_but_no_documentation_package() {
    let mut db = OakDatabase::new();
    for name in ["c", "base::c"] {
        let file = upsert(&mut db, "main.R", &format!("c <- 1; {name}(2)"));
        check_readers(
            &db,
            file,
            name,
            "function(..., recursive = FALSE, use.names = TRUE)",
            &[],
            Some(&format!("{name}(..., recursive = FALSE, use.names = TRUE)")),
            BindingOwner::Unknown,
        );
    }
}

#[test]
fn lookup_word_stubs_supply_signatures_without_a_base_library() {
    let mut db = OakDatabase::new();
    for (name, formals) in [
        (
            "do.call",
            "what, args, quote = FALSE, envir = parent.frame()",
        ),
        ("lapply", "X, FUN, ..."),
        (
            "get",
            r#"x, pos = -1L, envir = as.environment(pos), mode = "any", inherits = TRUE"#,
        ),
    ] {
        let file = upsert(&mut db, "main.R", &format!("{name}(x)"));
        check_readers(
            &db,
            file,
            name,
            &format!("function({formals})"),
            &[],
            Some(&format!("{name}({formals})")),
            BindingOwner::Unknown,
        );
    }
    let file = upsert(&mut db, "main.R", "g <- lapply; g(xs, print)");
    check_readers(
        &db,
        file,
        "g",
        "function(X, FUN, ...)",
        &[(file, "g <-")],
        Some("g(X, FUN, ...)"),
        BindingOwner::UserCode,
    );
}

#[test]
fn declared_lookups_reach_the_function_past_a_dataset() {
    let mut db = OakDatabase::new();
    let base = install_library_package(
        &mut db,
        "base",
        &["lapply", "assign"],
        "base.R",
        "lapply <- function(X, FUN, ...) NULL\nassign <- function(...) NULL",
    );
    install_library_package(&mut db, "front", &[], "front.R", "");
    let Some(front) = default_package(&db, "front") else {
        panic!("Missing front package")
    };
    front.set_lazy_data(&mut db, vec![String::from("assign")]);
    let file = upsert(
        &mut db,
        "main.R",
        "library(front); lapply(xs, assign); assign('x', 1)",
    );
    check_readers(
        &db,
        file,
        "lapply",
        "function(X, FUN, ...)",
        &[(base, "lapply <-")],
        Some("lapply(X, FUN, ...)"),
        packages(&["base"]),
    );
    let base_assign = (base, offset_of(&db, base, "assign <-"));
    // The argument reads the dataset `assign`. A dataset is not a function,
    // so `lapply()` also looks up the function `assign`, past the dataset,
    // and reaches base `assign()`.
    let argument = offset_of(&db, file, "assign)");
    let kinds: Vec<_> = file
        .scope_at(&db, argument)
        .use_sites(&db)
        .iter()
        .filter(|(_, site)| site.range().start() == argument)
        .map(|(_, site)| site.kind())
        .collect();
    assert_eq!(kinds, [UseKind::Value, UseKind::Function]);
    assert_eq!(goto_targets(&db, file, argument), [base_assign]);
    // The dataset's value is unknown, so it could be a function too, and
    // the answer keeps it beside base `assign()`.
    let range = TextRange::at(argument, TextSize::of("assign"));
    let Some(ResolvedName::Bare { value, .. }) = Resolver::new(&db).resolve_name(file, range)
    else {
        panic!("Missing resolution of the argument")
    };
    // Base `assign()` has the signature of its stub.
    let assign = "function(x, value, pos = -1, envir = as.environment(pos), \
                  inherits = FALSE, immediate = TRUE)";
    assert_eq!(
        value.display(&db).to_string(),
        format!("Unknown | {assign}")
    );
    let head = offset_of(&db, file, "assign(");
    assert_eq!(goto_targets(&db, file, head), [base_assign]);

    // A local number is not a function either, and base `assign()` is the
    // only function to reach.
    let file = upsert(&mut db, "main.R", "assign <- 5; lapply(xs, assign)");
    let argument = offset_of(&db, file, "assign)");
    assert_eq!(goto_targets(&db, file, argument), [base_assign]);
    let range = TextRange::at(argument, TextSize::of("assign"));
    let Some(ResolvedName::Bare { value, .. }) = Resolver::new(&db).resolve_name(file, range)
    else {
        panic!("Missing resolution of the argument")
    };
    assert_eq!(value.display(&db).to_string(), assign);
    let ty = SemanticModel::new(&db, file).type_at(argument);
    assert_eq!(
        ty.map(|ty| ty.display(&db).to_string()).as_deref(),
        Some("5")
    );
}

fn goto_targets(db: &OakDatabase, file: File, offset: TextSize) -> Vec<(File, TextSize)> {
    goto_definition(db, file, offset)
        .into_iter()
        .map(|target| (target.file, target.focus_range.start()))
        .collect()
}

#[test]
fn caller_overwrites_a_sourced_function_with_a_scalar() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "main.R", "source('h.R'); f <- 1");
    let child = upsert(&mut db, "h.R", "f <- function(x) x; run <- function() f(2)");
    check_readers(
        &db,
        child,
        "f",
        "function(x)",
        &[(child, "f <-")],
        Some("f(x)"),
        BindingOwner::UserCode,
    );
}

#[test]
fn possible_and_mixed_writes_in_front_of_a_package() {
    let mut db = OakDatabase::new();
    let pkg = install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL");
    for suffix in ["", " else f <- 1"] {
        for (arg, signature) in [("a", Some("f(a)")), ("b", None)] {
            let code = format!("library(pkg); if (flag) f <- function({arg}) NULL{suffix}; f(2)");
            let file = upsert(&mut db, "main.R", &code);
            check_readers(
                &db,
                file,
                "f",
                &format!("function({arg}) | function(a)"),
                &[(file, "f <- function"), (pkg, "f <-")],
                signature,
                BindingOwner::UserCode,
            );
        }
    }
}

#[test]
fn conditional_write_before_missing_or_installed_base() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "main.R", "if (flag) c <- function(x) x; c(2)");
    let mut sites = vec![(file, "c <-")];
    for installed in [false, true] {
        if installed {
            let base = install_library_package(
                &mut db,
                "base",
                &["c"],
                "base.R",
                "c <- function(old) old",
            );
            sites.push((base, "c <-"));
        }
        check_readers(
            &db,
            file,
            "c",
            "function(x) | function(..., recursive = FALSE, use.names = TRUE)",
            &sites,
            None,
            BindingOwner::UserCode,
        );
    }
}

#[test]
fn unread_data_adds_unknown_but_keeps_the_export_signature() {
    let mut db = OakDatabase::new();
    let dplyr = install_library_package(
        &mut db,
        "dplyr",
        &["filter"],
        "f.R",
        "filter <- function(.data, ...) NULL",
    );
    let package = default_package(&db, "dplyr").unwrap();
    package.set_has_lazy_data_index(&mut db).to(true);
    let file = upsert(&mut db, "main.R", "library(dplyr); filter; filter(2)");
    let model = SemanticModel::new(&db, file);
    assert_eq!(
        model
            .type_at(offset_of(&db, file, "filter;"))
            .unwrap()
            .display(&db)
            .to_string(),
        "function(.data, ...) | Unknown"
    );
    let stats = install_library_package(
        &mut db,
        "stats",
        &["filter"],
        "filter.R",
        "filter <- function(x) x",
    );
    check_readers(
        &db,
        file,
        "filter",
        "function(.data, ...) | Unknown",
        &[(dplyr, "filter <-")],
        Some("filter(.data, ...)"),
        packages(&["dplyr"]),
    );
    let editing = "library(dplyr); filter(";
    let incomplete = upsert(&mut db, "editing.R", editing);
    let help = static_signature_help(&db, incomplete, TextSize::of(editing)).unwrap();
    let parameters = help.parameters.unwrap();
    assert_eq!(
        parameters
            .iter()
            .map(|parameter| parameter.label.as_str())
            .collect::<Vec<_>>(),
        [".data", "..."]
    );
    assert_eq!(help.documentation.owner(), &packages(&["dplyr"]));

    package.set_lazy_data(&mut db, vec![String::from("filter")]);
    check_readers(
        &db,
        file,
        "filter",
        "function(x)",
        &[(stats, "filter <-")],
        Some("filter(x)"),
        packages(&["stats"]),
    );
}

#[test]
fn unindexed_base_contributes_unknown_to_an_alias_call() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "base", &[], &[]);
    let file = upsert(
        &mut db,
        "main.R",
        "if (flag) t <- library else t <- 1; t(dp)",
    );
    check_readers(
        &db,
        file,
        "t",
        r#"function(package, help, pos = 2, lib.loc = NULL, character.only = FALSE, logical.return = FALSE, warn.conflicts, quietly = FALSE, verbose = getOption("verbose"), mask.ok, exclude, include.only, attach.required = missing(include.only)) | Unknown"#,
        &[(file, "t <- library")],
        Some(
            r#"t(package, help, pos = 2, lib.loc = NULL, character.only = FALSE, logical.return = FALSE, warn.conflicts, quietly = FALSE, verbose = getOption("verbose"), mask.ok, exclude, include.only, attach.required = missing(include.only))"#,
        ),
        BindingOwner::UserCode,
    );
    assert_eq!(
        argument_values(&db, file, offset_of(&db, file, "dp)") + offset(2))
            .unwrap()
            .values,
        ["base"]
    );
}

#[test]
fn declaration_without_a_real_site_has_package_origin() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "rlang", &["current_env"], &[]);
    for name in ["current_env", "rlang::current_env"] {
        let file = upsert(&mut db, "main.R", &format!("library(rlang); {name}()"));
        check_readers(
            &db,
            file,
            name,
            "function() -> Environment(.(parent.frame()))",
            &[],
            Some(&format!("{name}()")),
            packages(&["rlang"]),
        );
        let start = offset_of(&db, file, name);
        let description = callee_description(&db, file, TextRange::at(start, TextSize::of(name)))
            .description
            .unwrap();
        assert_eq!(description.package, default_package(&db, "rlang"));
        assert!(description.definitions.is_empty());
    }
}

#[test]
fn alias_definition_and_value_read_have_the_same_formals_as_the_call() {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "main.R",
        "f <- function(x = 1) x; g <- f; lapply(xs, g); g(2)",
    );
    check_readers(
        &db,
        file,
        "g",
        "function(x = 1)",
        &[(file, "g <-")],
        Some("g(x = 1)"),
        BindingOwner::UserCode,
    );
    let call = static_hover(&db, file, offset_of(&db, file, "g(2)")).unwrap();
    for needle in ["g <-", "g);"] {
        let hover = static_hover(&db, file, offset_of(&db, file, needle)).unwrap();
        assert_eq!(hover.topic, call.topic);
        assert_eq!(hover.parameters, call.parameters);
        assert_eq!(hover.documentation, call.documentation);
    }
}

/// `attachNamespace()` puts the dataset over the export. In the R probe
/// the dataset was itself `function(x) "data"`, so the bare call returned
/// "data". Oak knows only dataset names and skips them as non-functions
/// at a call. Both agree that `::` still reaches the exported function.
#[test]
fn known_difference_from_r_callable_dataset_masks_its_packages_export() {
    let mut db = OakDatabase::new();
    let source = install_library_package(
        &mut db,
        "datacallprobe",
        &["filter"],
        "filter.R",
        r#"filter <- function(y) "export""#,
    );
    let package = default_package(&db, "datacallprobe").unwrap();
    package.set_lazy_data(&mut db, vec![String::from("filter")]);
    let file = upsert(
        &mut db,
        "main.R",
        "library(datacallprobe); filter; filter(1)",
    );
    let cursor = offset_of(&db, file, "filter;");
    assert_eq!(
        SemanticModel::new(&db, file).type_at(cursor),
        Some(Type::Unknown)
    );
    assert!(goto_definition(&db, file, cursor).is_empty());
    check_readers(
        &db,
        file,
        "filter",
        "Unknown",
        &[],
        None,
        BindingOwner::Unknown,
    );
    let file = upsert(&mut db, "main.R", "datacallprobe::filter(1)");
    check_readers(
        &db,
        file,
        "datacallprobe::filter",
        "function(y)",
        &[(source, "filter <-")],
        Some("datacallprobe::filter(y)"),
        packages(&["datacallprobe"]),
    );
}
