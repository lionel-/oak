//! Package argument completions, including callee resolution and cursor
//! positions accepted by `argument_values()`.

use oak_db::DbInputs;
use oak_db::OakDatabase;
use oak_db::RootKind;
use oak_db::SourceDb;
use oak_ide::argument_values;
use oak_ide::static_signature_help;
use oak_ide::ActiveFormal;
use oak_ide::ArgumentValues;
use oak_ide::Signature;
use oak_ide::ValueSyntax;
use oak_index::effects::Domain;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::support::default_package;
use crate::support::install_library_package;
use crate::support::install_library_package_files;
use crate::support::install_workspace_package;
use crate::support::offset_of;
use crate::support::upsert_at_cursor;

const BASE: &str = "\
library <- function(package, help) NULL
require <- function(package, lib.loc = NULL) NULL
requireNamespace <- function(package, ..., quietly = TRUE) NULL
loadNamespace <- function(package, lib.loc = NULL) NULL
";

fn db_with_libraries() -> OakDatabase {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "base",
        &["library", "require", "requireNamespace", "loadNamespace"],
        "base.R",
        BASE,
    );
    install_library_package(
        &mut db,
        "dplyr",
        &["mutate"],
        "mutate.R",
        "mutate <- function(x) x\n",
    );
    install_library_package(&mut db, "tidyr", &[], "tidyr.R", "");
    db
}

fn set_package_namespace(db: &mut OakDatabase, package: &str, text: &str) {
    let package = default_package(db, package).unwrap();
    let namespace = Namespace::parse(text).unwrap();
    package.set_namespace_override(db).to(Some(namespace));
}

fn values_at(db: &mut OakDatabase, code: &str) -> Option<ArgumentValues> {
    let (file, cursor) = upsert_at_cursor(db, code);
    argument_values(db, file, cursor)
}

fn packages(syntax: ValueSyntax, quoted: bool) -> Option<ArgumentValues> {
    Some(ArgumentValues {
        domain: Domain::Package { quoted },
        syntax,
        values: vec!["base".to_string(), "dplyr".to_string(), "tidyr".to_string()],
        incomplete: false,
    })
}

#[test]
fn a_scalar_and_an_alias_reach_the_declared_package_formal() {
    let mut db = db_with_libraries();
    for code in [
        "library <- 1; library(lib.loc = NULL, pac = dp<|>)",
        "load <- library; load(lib.loc = NULL, pac = dp<|>)",
        "load <- base::library; load(lib.loc = NULL, pac = dp<|>)",
    ] {
        let (file, cursor) = upsert_at_cursor(&mut db, code);
        let help = static_signature_help(&db, file, cursor).unwrap();
        let parameters = help.parameters.unwrap();
        let signature = Signature::from_names(parameters.iter().map(|parameter| &parameter.name));
        assert_eq!(parameters[0].name, "package");
        assert_eq!(
            help.call.active_formal(&signature),
            Some(ActiveFormal::Matched(0))
        );
        assert_eq!(
            argument_values(&db, file, cursor),
            packages(ValueSyntax::Name, true)
        );
    }
}

#[test]
fn test_attach_loaders_take_bare_names_and_strings() {
    let mut db = db_with_libraries();
    for code in [
        "library(<|>)",
        "library(dp<|>)",
        "library(<|>dp)",
        "require(dp<|>)",
        "library(package = dp<|>)",
        "library(package = <|>)",
        "library(lib.loc = NULL, dp<|>)",
        "library(dp<|>, character.only = FALSE)",
        // An empty value leaves `character.only` missing.
        "library(dp<|>, character.only = )",
        // R ignores the tag on `...`. Oak matches the call with empty
        // dots, so `character.only` is missing.
        "f <- function(...) library(dp<|>, character.only = ...)",
        "f <- function(...) library(dp<|>, character.only = `...`)",
    ] {
        assert_eq!(values_at(&mut db, code), packages(ValueSyntax::Name, true));
    }
    for code in ["library(\"dp<|>\")", "require('<|>')"] {
        assert_eq!(
            values_at(&mut db, code),
            packages(ValueSyntax::String, true)
        );
    }
}

#[test]
fn test_namespace_loaders_take_only_strings() {
    let mut db = db_with_libraries();
    for code in [
        "requireNamespace(\"dp<|>\")",
        "loadNamespace(\"<|>\")",
        "requireNamespace(package = \"dp<|>\")",
    ] {
        assert_eq!(
            values_at(&mut db, code),
            packages(ValueSyntax::String, false)
        );
    }
    for code in ["requireNamespace(dp<|>)", "loadNamespace(<|>)"] {
        assert_eq!(values_at(&mut db, code), None);
    }
}

#[test]
fn test_evaluated_package_argument_takes_only_strings() {
    let mut db = db_with_libraries();
    for code in [
        "library(dp<|>, character.only = TRUE)",
        "require(dp<|>, character.only = flag)",
        // The fifth positional argument binds `character.only`.
        "library(dp<|>, NULL, NULL, NULL, TRUE)",
    ] {
        assert_eq!(values_at(&mut db, code), None);
    }
    for code in [
        "library(\"dp<|>\", character.only = TRUE)",
        "require(\"dp<|>\", character.only = flag)",
        "library(\"dp<|>\", NULL, NULL, NULL, TRUE)",
    ] {
        assert_eq!(
            values_at(&mut db, code),
            packages(ValueSyntax::String, true)
        );
    }
}

#[test]
fn test_other_positions_take_nothing() {
    let mut db = db_with_libraries();
    for code in [
        // The second positional argument is `help`, or `...`.
        "library(dplyr, <|>)",
        "library(dplyr, ti<|>)",
        "requireNamespace(\"dplyr\", \"<|>\")",
        // A named argument other than `package`.
        "library(help = <|>)",
        "loadNamespace(\"dplyr\", lib.loc = \"<|>\")",
        // A name that isn't exactly a formal: R matches it to `...` or by
        // partial name, not to `package` by position.
        "requireNamespace(lib.loc = \"/tmp/li<|>\", \"stats\")",
        "library(lib = \"/tmp/li<|>\", \"stats\")",
        // An abbreviation elsewhere can take `package`: R binds `pac` to
        // `package` and the cursor's string to `help`.
        "library(pac = \"stats\", \"l<|>m\")",
        "library(dp<|>, char = TRUE)",
        // The pipe supplies the first argument, so the string binds `help`.
        "\"stats\" |> library(\"l<|>m\")",
        "\"stats\" %>% library(\"l<|>m\")",
        // Past a lone name, in the argument's name, or in another expression.
        "library(dplyr <|>)",
        "library(pack<|> = dplyr)",
        "library(paste0(\"dp<|>\"))",
        "library(x + dp<|>)",
        // Outside the string's delimiters.
        "library(<|>\"dp\")",
        "library(\"dp\"<|>)",
        // Not a loader.
        "print(dp<|>)",
    ] {
        assert_eq!(values_at(&mut db, code), None);
    }
}

/// Compare completion at the same argument position in a native pipe and
/// an ordinary call, including calls that are still being typed.
#[test]
fn test_native_pipes_take_values_like_ordinary_calls() {
    let mut db = db_with_libraries();
    let names = [
        (
            r#""stats" |> library(dp<|>, help = _)"#,
            r#"library(dp<|>, help = "stats")"#,
        ),
        (
            r#""stats" |> library(<|>, help = _)"#,
            r#"library(<|>, help = "stats")"#,
        ),
        // A nonempty `package` argument leaves `help` for the pipe input.
        // An empty one still matches `package` at the cursor, even though
        // the input can fill that formal by position.
        (
            r#""stats" |> library(package = dp<|>)"#,
            r#"library("stats", package = dp<|>)"#,
        ),
        (
            r#""stats" |> library(package = <|>)"#,
            r#"library("stats", package = <|>)"#,
        ),
        (
            r#""stats" |> library(pac = dp<|>)"#,
            r#"library("stats", pac = dp<|>)"#,
        ),
        (
            "NULL |> library(dp<|>, lib = _)",
            "library(dp<|>, lib = NULL)",
        ),
        (
            "FALSE |> library(dp<|>, character.only = _)",
            "library(dp<|>, character.only = FALSE)",
        ),
        (
            "x |> f() |> library(dp<|>, help = _)",
            "library(dp<|>, help = f(x))",
        ),
        (
            r#""stats" |> base::library(package = dp<|>)"#,
            r#"base::library("stats", package = dp<|>)"#,
        ),
        (
            r#"load <- library; "stats" |> load(package = dp<|>)"#,
            r#"load <- library; load("stats", package = dp<|>)"#,
        ),
        (
            "f <- function(...) ... |> library(package = dp<|>)",
            "f <- function(...) library(..., package = dp<|>)",
        ),
        (
            "f <- function(...) ... |> library(dp<|>, character.only = _)",
            "f <- function(...) library(dp<|>, character.only = ...)",
        ),
        (
            r#""stats" |> library(package = dp<|>"#,
            r#"library("stats", package = dp<|>"#,
        ),
    ];
    let quoted_strings = [
        (
            r#"TRUE |> library("dp<|>", character.only = _)"#,
            r#"library("dp<|>", character.only = TRUE)"#,
        ),
        (
            r#""stats" |> library(package = "dp<|>")"#,
            r#"library("stats", package = "dp<|>")"#,
        ),
        // The input repeats a name after the cursor's argument
        (
            r#""stats" |> library(package = "dp<|>", package = _)"#,
            r#"library(package = "dp<|>", package = "stats")"#,
        ),
    ];
    let strings = [
        (
            r#"NULL |> loadNamespace("dp<|>", lib.loc = _)"#,
            r#"loadNamespace("dp<|>", lib.loc = NULL)"#,
        ),
        (
            r#"TRUE |> requireNamespace("dp<|>", quietly = _)"#,
            r#"requireNamespace("dp<|>", quietly = TRUE)"#,
        ),
        (
            r#""stats" |> requireNamespace(package = "dp<|>")"#,
            r#"requireNamespace("stats", package = "dp<|>")"#,
        ),
    ];
    let nothing = [
        // The input is the package, so the cursor is in `help` or `...`
        (r#""stats" |> library(<|>)"#, r#"library("stats", <|>)"#),
        (r#""stats" |> library(dp<|>)"#, r#"library("stats", dp<|>)"#),
        (
            r#""stats" |> library("l<|>m")"#,
            r#"library("stats", "l<|>m")"#,
        ),
        (
            r#""stats" |> requireNamespace("l<|>m")"#,
            r#"requireNamespace("stats", "l<|>m")"#,
        ),
        (
            r#""stats" |> library(dp<|>, package = _)"#,
            r#"library(dp<|>, package = "stats")"#,
        ),
        // A splice counts as one argument
        (
            "f <- function(...) ... |> library(dp<|>)",
            "f <- function(...) library(..., dp<|>)",
        ),
        // The name may refer to a variable rather than a package.
        (
            "TRUE |> library(dp<|>, character.only = _)",
            "library(dp<|>, character.only = TRUE)",
        ),
        (
            "flag |> library(dp<|>, character.only = _)",
            "library(dp<|>, character.only = flag)",
        ),
        (
            "NULL |> loadNamespace(dp<|>, lib.loc = _)",
            "loadNamespace(dp<|>, lib.loc = NULL)",
        ),
        // R rejects the call
        (
            r#""stats" |> library(package = dp<|>, package = _)"#,
            r#"library(package = dp<|>, package = "stats")"#,
        ),
        (
            r#""stats" |> library(package = _, package = "dp<|>")"#,
            r#"library(package = "stats", package = "dp<|>")"#,
        ),
        // Not base's `library()`
        (
            "library <- function(package) NULL; x |> library(package = dp<|>)",
            "library <- function(package) NULL; library(x, package = dp<|>)",
        ),
    ];

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (rows, answer) in [
        (names.as_slice(), packages(ValueSyntax::Name, true)),
        (
            quoted_strings.as_slice(),
            packages(ValueSyntax::String, true),
        ),
        (strings.as_slice(), packages(ValueSyntax::String, false)),
        (nothing.as_slice(), None),
    ] {
        for (piped, ordinary) in rows {
            for code in [piped, ordinary] {
                actual.push((code, values_at(&mut db, code)));
                expected.push((code, answer.clone()));
            }
        }
    }
    assert_eq!(actual, expected);

    db.default_environment().update_pending(&mut db, true);
    let answer = values_at(&mut db, names[0].0);
    assert!(answer.as_ref().unwrap().incomplete);
    assert_eq!(answer, values_at(&mut db, names[0].1));
}

#[test]
fn test_pipe_inputs_and_unplaced_inputs_take_no_values() {
    let mut db = db_with_libraries();
    install_library_package(
        &mut db,
        "magrittr",
        &["%>%"],
        "pipe.R",
        "`%>%` <- function(lhs, rhs) NULL\n",
    );
    for code in [
        // The placeholder isn't a value to complete
        r#""stats" |> library(package = _<|>)"#,
        r#""stats" |> library(package = <|>_)"#,
        // The input is outside the parentheses of the call
        r#""dp<|>" |> library()"#,
        "dp<|> |> library()",
        // Oak can't place the input
        r#""stats" |> library(package = dp<|>, _)"#,
        r#""stats" |> library(package = dp<|>, help = f(_))"#,
        r#""stats" |> library(package = "dp<|>", lib.loc = _, help = _)"#,
        r#""stats" |> library(_<|>)"#,
        // `%>%`
        r#""stats" %>% library(dp<|>)"#,
        r#""stats" %>% library(package = dp<|>)"#,
        r#""stats" %>% library(package = "dp<|>")"#,
        // Signature help uses the lookup of `%>%`, but these values don't.
        r#"library(magrittr); "stats" %>% library(dp<|>, .)"#,
        r#"library(magrittr); "stats" %>% library(package = dp<|>)"#,
    ] {
        assert_eq!((code, values_at(&mut db, code)), (code, None));
    }
}

/// R matches an abbreviated name to its formal before binding positional
/// arguments, so the cursor's argument is still `package`.
#[test]
fn test_partial_argument_names_match_as_r_matches_them() {
    let mut db = db_with_libraries();
    for code in [
        "library(pack = \"dp<|>\")",
        "library(\"dp<|>\", lib = \"/tmp/lib\")",
        "library(\"dp<|>\", char = TRUE)",
    ] {
        assert_eq!(
            values_at(&mut db, code),
            packages(ValueSyntax::String, true)
        );
    }
}

#[test]
fn test_completion_keeps_its_call_site_matching_for_incomplete_calls() {
    let mut db = db_with_libraries();
    for code in [
        "library(\"dp<|>\", ...)",
        "library(package = \"dp<|>\", package = )",
        "library(\"dp<|>\", ,",
    ] {
        assert_eq!(
            values_at(&mut db, code),
            packages(ValueSyntax::String, true)
        );
    }
}

#[test]
fn test_user_defined_loader_takes_nothing() {
    let mut db = db_with_libraries();
    for code in [
        "library <- function(package) NULL\nlibrary(dp<|>)",
        "if (cond) library <- function(package) NULL\nlibrary(dp<|>)",
        "f <- function(requireNamespace) requireNamespace(\"dp<|>\")",
    ] {
        assert_eq!(values_at(&mut db, code), None);
    }
}

#[test]
fn test_qualified_callee_resolves_its_package() {
    let mut db = db_with_libraries();
    assert_eq!(
        values_at(&mut db, "base::library(dp<|>)"),
        packages(ValueSyntax::Name, true)
    );
    assert_eq!(
        values_at(&mut db, "base::loadNamespace(\"<|>\")"),
        packages(ValueSyntax::String, false)
    );
    // `dplyr` has no registry entry for `library()`.
    assert_eq!(values_at(&mut db, "dplyr::library(dp<|>)"), None);
}

#[test]
fn test_qualified_reexport_uses_its_source_registry_entry() {
    let mut db = db_with_libraries();
    install_library_package(&mut db, "reexp", &[], "reexp.R", "");
    set_package_namespace(
        &mut db,
        "reexp",
        "export(library)\nimportFrom(base, library)\n",
    );

    let answer = values_at(&mut db, "reexp::library(dp<|>)").unwrap();
    assert_eq!(answer.domain, Domain::Package { quoted: true });
    assert_eq!(answer.values, vec!["base", "dplyr", "reexp", "tidyr"]);
}

#[test]
fn test_attached_package_shadowing_loader_takes_nothing() {
    let mut db = db_with_libraries();
    install_library_package(
        &mut db,
        "shadowr",
        &["library"],
        "library.R",
        "library <- function(package) NULL\n",
    );
    assert_eq!(
        values_at(&mut db, "base::library(shadowr)\nlibrary(dp<|>)"),
        None
    );
}

#[test]
fn test_attached_pattern_package_does_not_hide_base_loader() {
    // The pattern adds Unknown, not another function.
    let mut db = db_with_libraries();
    install_library_package_files(&mut db, "pkg", &[], &[]);
    set_package_namespace(&mut db, "pkg", "exportPattern(\"^[^.]\")\n");

    let (file, cursor) = upsert_at_cursor(&mut db, "library(pkg)\nlibrary(<|>)");
    let answer = argument_values(&db, file, cursor).unwrap();
    assert_eq!(answer.values, vec!["base", "dplyr", "pkg", "tidyr"]);
    assert_eq!(
        static_signature_help(&db, file, cursor)
            .unwrap()
            .parameters
            .unwrap()[0]
            .name,
        "package"
    );
}

#[test]
fn test_imported_pattern_package_does_not_hide_base_loader() {
    let mut db = db_with_libraries();
    install_library_package_files(&mut db, "patpkg", &[], &[]);
    set_package_namespace(&mut db, "patpkg", "exportPattern(\"^[^.]\")\n");
    let file = install_workspace_package(
        &mut db,
        "mypkg",
        &[],
        "a.R",
        "f <- function() requireNamespace(\"dp\")\n",
    );
    set_package_namespace(&mut db, "mypkg", "import(patpkg)\n");

    let cursor = offset_of(&db, file, "\")");
    let answer = argument_values(&db, file, cursor).unwrap();
    assert_eq!(answer.values, vec![
        "base", "dplyr", "mypkg", "patpkg", "tidyr"
    ]);
    assert_eq!(
        static_signature_help(&db, file, cursor)
            .unwrap()
            .parameters
            .unwrap()[0]
            .name,
        "package"
    );
}

#[test]
fn test_qualified_callee_without_its_package_uses_its_registry_entry() {
    let mut db = OakDatabase::new();
    install_workspace_package(&mut db, "mypkg", &[], "mypkg.R", "");

    let answer = values_at(&mut db, "base::library(<|>)").unwrap();
    assert_eq!(answer.values, vec!["mypkg"]);
    let answer = values_at(&mut db, "base::requireNamespace(\"<|>\")").unwrap();
    assert_eq!(answer.values, vec!["mypkg"]);
    // Neither the environment nor the registry knows `unknown`.
    assert_eq!(values_at(&mut db, "unknown::library(<|>)"), None);
}

#[test]
fn test_workspace_packages_are_listed_once_across_roots() {
    // Workspace packages take precedence over installed copies of the same
    // name. Two library copies and a workspace copy still yield one candidate.
    let mut db = db_with_libraries();
    install_library_package(&mut db, "dplyr", &[], "other.R", "");
    install_workspace_package(&mut db, "dplyr", &[], "local.R", "");
    let (file, cursor) = upsert_at_cursor(&mut db, "library(<|>)");
    let dplyr = file.package_by_name(&db, "dplyr").unwrap();
    assert_eq!(
        db.root_by_package(dplyr).unwrap().kind(&db),
        RootKind::Workspace
    );

    let answer = argument_values(&db, file, cursor).unwrap();
    assert_eq!(answer.values, vec!["base", "dplyr", "tidyr"]);
}

#[test]
fn test_pending_environment_makes_answer_incomplete() {
    let mut db = db_with_libraries();
    let environment = db.default_environment();
    environment.update_pending(&mut db, true);

    let answer = values_at(&mut db, "library(<|>)").unwrap();
    assert!(answer.incomplete);
}

#[test]
fn test_loader_without_base_resolves_to_base_registry() {
    // With no supplier evidence for `library()`, domain lookup uses `base`'s
    // registry entry.
    let mut db = OakDatabase::new();
    install_workspace_package(&mut db, "mypkg", &[], "mypkg.R", "");

    assert_eq!(
        values_at(&mut db, "library(<|>)"),
        Some(ArgumentValues {
            domain: Domain::Package { quoted: true },
            syntax: ValueSyntax::Name,
            values: vec!["mypkg".to_string()],
            incomplete: false,
        })
    );
}

#[test]
fn test_unclosed_call_and_raw_string_take_values() {
    let mut db = db_with_libraries();
    assert_eq!(
        values_at(&mut db, "library(dp<|>"),
        packages(ValueSyntax::Name, true)
    );
    assert_eq!(
        values_at(&mut db, "requireNamespace(r\"(dp<|>)\")"),
        packages(ValueSyntax::String, false)
    );
}

#[test]
fn unidentified_environment_keeps_the_package_domain() {
    let mut db = db_with_libraries();
    for code in ["with(df, library(dpl<|>))", "evalq(library(dpl<|>), e)"] {
        assert_eq!(values_at(&mut db, code), packages(ValueSyntax::Name, true));
    }
}
