//
// diagnostics.rs
//
// Copyright (C) 2022-2024 Posit Software, PBC. All rights reserved.
//
//

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

use aether_lsp_utils::proto::to_proto;
use aether_lsp_utils::proto::PositionEncoding;
use anyhow::bail;
use anyhow::Result;
use camino::Utf8Path;
use oak_core::identifier::sym_quote_invalid;
use oak_db::implied_attach_names;
use oak_db::workspace_analysis_limit;
use oak_db::EnvironmentFailureKind;
use oak_db::File;
use oak_db::LibraryReadiness;
use oak_db::Package;
use oak_db::RootKind;
use oak_diagnostics::check_file;
use oak_diagnostics::CheckSettings;
use oak_diagnostics::Severity as OakSeverity;
use stdext::*;
use tower_lsp_server::ls_types::Diagnostic;
use tower_lsp_server::ls_types::DiagnosticRelatedInformation;
use tower_lsp_server::ls_types::DiagnosticSeverity;
use tower_lsp_server::ls_types::Location;
use tower_lsp_server::ls_types::NumberOrString;
use tower_lsp_server::ls_types::Uri;
use tree_sitter::Node;
use tree_sitter::Point;
use tree_sitter::Range;

use crate::coordinates::lsp_range_from_tree_sitter_range;
use crate::db::FileLegacyExt;
use crate::db::LegacyDb;
use crate::declarations::top_level_declare;
use crate::diagnostics_syntax::missing_namespace_rhs_diagnostics;
use crate::diagnostics_syntax::syntax_diagnostics;
use crate::indexer;
use crate::traits::node::NodeExt;
use crate::treesitter::node_has_error_or_missing;
use crate::treesitter::BinaryOperatorType;
use crate::treesitter::NodeType;
use crate::treesitter::NodeTypeExt;
use crate::treesitter::UnaryOperatorType;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagnosticsConfig {
    pub enable: bool,

    /// Whether to publish diagnostics whose `DiagnosticKind::is_experimental()`
    /// is `true`.
    pub experimental: bool,
}

#[derive(Clone)]
pub struct DiagnosticContext<'a> {
    pub(crate) db: &'a dyn LegacyDb,
    pub(crate) file: File,
    pub(crate) encoding: PositionEncoding,
    pub(crate) uri: &'a Uri,

    /// The symbols currently defined and available in the session.
    pub session_symbols: HashSet<String>,

    /// The symbols used within the document, as a 'stack' of symbols,
    /// mapping symbol names to the locations where they were defined.
    pub document_symbols: Vec<HashMap<String, Range>>,

    /// The symbols defined in the workspace.
    pub workspace_symbols: HashSet<String>,

    /// The symbols exported by packages loaded via `library()` calls in this
    /// document. Currently global.
    pub library_symbols: BTreeMap<Point, HashSet<String>>,

    unknown_names: UnknownNames,

    // Whether or not we're inside of a formula.
    pub in_formula: bool,

    // Whether or not we're inside of a call-like node's arguments
    pub in_call_like_arguments: bool,
}

#[derive(Clone, Copy)]
enum UnknownNames {
    /// No unknown-name check: no session scopes have arrived and
    /// [`File::unknown_names_complete()`] returned `false`, so the facts can't
    /// rule out a binding.
    Disabled,
    /// Names come from the session scopes, the workspace index, document
    /// symbols and `library()` exports.
    Session,
    /// No session scopes have arrived, either because R is busy before the
    /// console's first refresh or because the host has no R session, and the
    /// whole-file check passed. Resolve names at each use site against Oak's
    /// package facts.
    Facts,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            enable: true,
            experimental: false,
        }
    }
}

impl<'a> DiagnosticContext<'a> {
    pub(crate) fn contents(&self) -> &'a str {
        self.file.source_text(self.db).as_str()
    }

    /// Use the diagnosed file's environment for `library()` and `pkg::`,
    /// not the environment of the package that owns the file.
    pub(crate) fn package_by_name(&self, name: &str) -> Option<Package> {
        self.file.package_by_name(self.db, name)
    }

    pub(crate) fn new(
        db: &'a dyn LegacyDb,
        file: File,
        encoding: PositionEncoding,
        uri: &'a Uri,
    ) -> Self {
        Self {
            file,
            encoding,
            db,
            uri,
            document_symbols: Vec::new(),
            session_symbols: HashSet::new(),
            workspace_symbols: HashSet::new(),
            library_symbols: BTreeMap::new(),
            unknown_names: UnknownNames::Disabled,
            in_formula: false,
            in_call_like_arguments: false,
        }
    }

    pub fn add_defined_variable(&mut self, name: &str, location: Range) {
        let symbols = self.document_symbols.last_mut().unwrap();
        symbols.insert(name.to_string(), location);
    }

    pub fn has_definition(&self, name: &str, start_position: Point) -> bool {
        // Check document symbols
        for symbols in &self.document_symbols {
            if symbols.contains_key(name) {
                return true;
            }
        }

        // Check workspace symbols
        if self.workspace_symbols.contains(name) {
            return true;
        }

        // Check all symbols exported by `library()` calls before the given position
        for (library_position, exports) in self.library_symbols.iter() {
            if *library_position > start_position {
                break;
            }
            if exports.contains(name) {
                return true;
            }
        }

        // Finally, check session symbols
        self.session_symbols.contains(name)
    }
}

/// Whether [`generate_diagnostics()`] runs the checks in `oak_diagnostics`
/// for `file`. If it skips them, skip their quick fixes too.
///
/// Individual checks can still withhold reports, for example when a workspace
/// file hits an analysis limit.
pub fn includes_oak_diagnostics(db: &dyn LegacyDb, file: File, config: &DiagnosticsConfig) -> bool {
    allows_diagnostics(db, file, config) && has_libraries(&file.library_readiness(db))
}

/// Diagnose `file`. Related information locations point to `uri`.
///
/// `session_scopes` lists names in the global environment and each environment
/// on the search path, in that order. All names count as defined symbols,
/// regardless of their environment. An empty list means no session has pushed
/// scopes, and unknown names are checked against package facts instead.
///
/// `restart` and `source` come from the host running the language server.
/// `restart` completes "take effect after you ..." in the environment failure
/// diagnostic, naming the action that reruns R startup for the default
/// environment, such as "restart R". `source` is the label editors show next to
/// the environment and `oak_diagnostics` reports.
///
/// Set `console_input` for console prompts to skip the check for abbreviated
/// argument names (see [`CheckSettings::console_input`]).
pub fn generate_diagnostics(
    db: &dyn LegacyDb,
    file: File,
    uri: &Uri,
    config: &DiagnosticsConfig,
    restart: &str,
    source: &str,
    encoding: PositionEncoding,
    session_scopes: &[Vec<String>],
    testthat: bool,
    console_input: bool,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    if !allows_diagnostics(db, file, config) {
        return diagnostics;
    }

    let mut context = DiagnosticContext::new(db, file, encoding, uri);

    let readiness = file.library_readiness(db);
    if file.reports_environment_failure(db) {
        diagnostics.extend(environment_failure_diagnostic(
            db, &readiness, restart, source,
        ));
    }

    // Collect syntax related diagnostics for `ERROR` and `MISSING` nodes
    let root = file.tree_sitter(db).root_node();
    match syntax_diagnostics(root, &context) {
        Ok(mut syntax_diagnostics) => diagnostics.append(&mut syntax_diagnostics),
        Err(err) => log::error!("Error while generating syntax diagnostics: {err:?}"),
    }

    // Without resolved libraries, semantic checks can falsely report missing
    // packages and exports in `pkg::` expressions and `library()` calls.
    // After a successful resolution, a failed rerun preserves the libraries,
    // so semantic checks continue. Only those checks need the symbol context
    // built below.
    //
    // `pkg::` without a right-hand side parses without an error node, so the
    // syntax pass misses it and the semantic walk reports it instead. Without
    // that walk, report it here.
    if !has_libraries(&readiness) {
        match missing_namespace_rhs_diagnostics(root, &context) {
            Ok(mut namespace_diagnostics) => diagnostics.append(&mut namespace_diagnostics),
            Err(err) => log::error!("Error while generating namespace diagnostics: {err:?}"),
        }
        return diagnostics;
    }

    // Add a 'root' context for the document.
    context.document_symbols.push(HashMap::new());

    // A host with an R session pushes its scopes, and those name what the
    // session can actually see. Until a host pushes, or for a host without a
    // session, Oak's package facts stand in.
    if session_scopes.is_empty() {
        let complete = file.unknown_names_complete(db, |site, _package, message| {
            // Without an attach site, the package comes from the default
            // search path or a loader, and its `NAMESPACE` is an installed
            // file the user doesn't open and can't fix. The top of this
            // document is where the unknown-name check went quiet, as for
            // environment startup failures.
            let range =
                site.and_then(|site| to_proto::range(site, file.line_index(db), encoding).ok());
            diagnostics.push(Diagnostic {
                range: range.unwrap_or_default(),
                severity: Some(DiagnosticSeverity::ERROR),
                source: Some(source.to_owned()),
                message: message.to_owned(),
                ..Default::default()
            });
        });
        if complete {
            context.unknown_names = UnknownNames::Facts;
        }
    } else {
        context.unknown_names = UnknownNames::Session;
        context
            .workspace_symbols
            .extend(indexer::workspace_symbol_names(db).iter().cloned());
        add_session_package_symbols(&mut context, testthat);
    }

    // Add per-environment session symbols
    for scope in session_scopes {
        for name in scope.iter() {
            context
                .session_symbols
                .insert(sym_quote_invalid(name.as_str()));
        }
    }
    context.session_symbols.insert(String::from("_"));

    // Collect semantic related diagnostics
    match semantic_diagnostics(root, &mut context) {
        Ok(mut semantic_diagnostics) => diagnostics.append(&mut semantic_diagnostics),
        Err(err) => log::error!("Error while generating semantic diagnostics: {err:?}"),
    }

    // Collect the reports of `oak_diagnostics`
    let settings = CheckSettings {
        experimental: config.experimental,
        console_input,
    };
    match oak_diagnostics(&context, &settings, source) {
        Ok(mut oak_diagnostics) => diagnostics.append(&mut oak_diagnostics),
        Err(err) => log::error!("Error while generating oak diagnostics: {err:?}"),
    }

    diagnostics
}

fn allows_diagnostics(db: &dyn LegacyDb, file: File, config: &DiagnosticsConfig) -> bool {
    if !config.enable {
        return false;
    }

    // Library files are foreign code the user can't fix (installed packages,
    // fetched CRAN/base sources), so diagnostics don't apply (even though
    // symbol navigation works).
    if file
        .root(db)
        .is_some_and(|root| root.kind(db) == RootKind::Library)
    {
        return false;
    }

    // Check that diagnostics are not disabled in top-level declarations for
    // this document
    let tree = file.tree_sitter(db);
    let contents = file.source_text(db).as_str();
    top_level_declare(tree, contents).diagnostics
}

fn has_libraries(readiness: &LibraryReadiness) -> bool {
    readiness.libraries.is_some()
}

fn add_session_package_symbols(context: &mut DiagnosticContext, testthat: bool) {
    let db = context.db;
    let file = context.file;
    if let Some(package) = file.package(db) {
        let namespace = package.namespace(db);

        // Add symbols from `importFrom()` directives
        for import in &namespace.imports {
            context.workspace_symbols.insert(import.name.clone());
        }

        // A nested environment changes what the file can attach, not what
        // the package imports through `NAMESPACE`.
        for package_import in &namespace.package_imports {
            if let Some(pkg) = package.dependency(db, package_import) {
                for export in &pkg.namespace(db).exports {
                    context.workspace_symbols.insert(export.clone());
                }
            }
        }
    }

    // Simple workaround to include testthat exports in test files. I think the
    // general principle would be that (a) files in `tests/testthat/` include
    // `testthat.R` as a preamble (note that people modify that file e.g. to add
    // more `library()` calls), and (b) all helper files are included in a
    // test-specific workspace (which is effectively the case currently as we
    // don't special-case how workspace inclusion works for packages). We might
    // want to provide a mechanism for test packages to declare this sort of
    // test files setup.
    //
    // Resolve `testthat` as the file's loader supplies it, so a test file in a
    // nested `tests/` environment agrees with the loader's import layers and
    // fetch demand.
    if testthat {
        if let Some(pkg) = file.loader_package_by_name(db, "testthat") {
            for export in &pkg.namespace(db).exports {
                context.workspace_symbols.insert(export.clone());
            }
        }
    }

    // Unconditional attaches in earlier cells' eager scopes are available
    // from the start of this cell. `File::attached_packages()` excludes
    // guarded attaches such as `if (flag) library(p)`. Later cells don't count.
    for cell in file.earlier_notebook_cells(db) {
        for package in cell.attached_packages(db) {
            attach_package(package.text(db).as_str(), Point::new(0, 0), context);
        }
    }
}

/// Report the environment's last startup failure at the start of the file.
/// When `readiness.libraries` is `None`, report an information diagnostic.
/// When it is `Some`, report a warning because semantic checks continue with
/// the retained libraries. Return `None` if no failure is recorded or the
/// failure is [`EnvironmentFailureKind::RDisabled`].
///
/// Blank lines separate the summary, error, and retry instructions so a
/// multiline error, such as an exit status followed by R's `stderr`, stays
/// distinct from the instructions.
///
/// For workspace environments, check `.Rprofile` and `.Renviron` on disk when
/// generating the diagnostic, so the hint reflects files created or deleted
/// since the failed run.
fn environment_failure_diagnostic(
    db: &dyn LegacyDb,
    readiness: &LibraryReadiness,
    restart: &str,
    source: &str,
) -> Option<Diagnostic> {
    let failure = readiness.failure?;

    // The host turned R off by choice and explains that itself. Semantic
    // checks stay held back while `readiness.libraries` is `None`, so the file
    // gets syntax diagnostics only, without a notice.
    if failure.kind == EnvironmentFailureKind::RDisabled {
        return None;
    }

    let (severity, consequence) = match readiness.libraries {
        None => (DiagnosticSeverity::INFORMATION, "only syntax is checked"),
        Some(_) => (
            DiagnosticSeverity::WARNING,
            "libraries come from the last successful startup",
        ),
    };

    let (location, mut startup_files, mut fixes) = match readiness.environment.dir(db) {
        // `FilePath` displays as a URL, so show the bare path when there is one.
        Some(dir) => match dir.as_path() {
            Some(path) => (
                format!("in {path}"),
                existing_startup_files(path),
                workspace_environment_fixes(restart),
            ),
            None => (
                format!("in {dir}"),
                Vec::new(),
                workspace_environment_fixes(restart),
            ),
        },
        // Changes to `.Rprofile` and `.Renviron` only rerun workspace
        // environments. Retrying the default's R startup requires the host's
        // restart. A host that supplies the default's paths replaces this
        // failure with its first push.
        None => (
            String::from("for the default environment (files outside workspace folders)"),
            Vec::new(),
            default_environment_fixes(restart),
        ),
    };

    let hint = match failure.kind {
        // Without an R executable, no startup file ran, and installing R takes
        // effect only after a restart.
        EnvironmentFailureKind::NoRExecutable => {
            startup_files.clear();
            fixes = default_environment_fixes(restart);
            None
        },
        // `failure.message` already states the limit, so the hint doesn't repeat it.
        EnvironmentFailureKind::TimedOut => Some(TIMED_OUT_HINT),
        // `RDisabled` returned early above.
        EnvironmentFailureKind::Startup | EnvironmentFailureKind::RDisabled => None,
    };

    let mut message = format!("R startup failed {location}, so {consequence}.");
    if !startup_files.is_empty() {
        message.push_str(&format!(" See {}.", startup_files.join(" and ")));
    }
    message.push_str("\n\n");
    message.push_str(&failure.message);
    message.push_str("\n\n");
    if let Some(hint) = hint {
        message.push_str(hint);
        message.push(' ');
    }
    message.push_str(&fixes);

    // The default range is empty at the start of the file.
    Some(Diagnostic {
        severity: Some(severity),
        source: Some(source.to_string()),
        message,
        ..Default::default()
    })
}

fn existing_startup_files(dir: &Utf8Path) -> Vec<String> {
    [".Rprofile", ".Renviron"]
        .into_iter()
        .map(|name| dir.join(name))
        .filter(|path| path.is_file())
        .map(|path| path.to_string())
        .collect()
}

/// `restart` is the `restart` argument of [`generate_diagnostics()`].
pub fn workspace_environment_fixes(restart: &str) -> String {
    format!(
        "Edits to .Rprofile or .Renviron in this directory are picked up automatically. \
         Other fixes, such as installing R or renv, or editing ~/.Rprofile, take effect \
         after you {restart}."
    )
}

/// `restart` is the `restart` argument of [`generate_diagnostics()`].
pub(crate) fn default_environment_fixes(restart: &str) -> String {
    format!("Fixes, such as installing R or editing ~/.Rprofile, take effect after you {restart}.")
}

pub(crate) const TIMED_OUT_HINT: &str =
    "A startup file that waits, for example on a prompt or the network, is a common cause of timeouts.";

/// Convert the file's `oak_diagnostics` reports into LSP diagnostics.
fn oak_diagnostics(
    context: &DiagnosticContext,
    settings: &CheckSettings,
    source: &str,
) -> anyhow::Result<Vec<Diagnostic>> {
    let mut diagnostics = Vec::new();

    for diagnostic in check_file(context.db, context.file, settings) {
        let range = to_proto::range(
            diagnostic.range(),
            context.file.line_index(context.db),
            context.encoding,
        )?;

        let related_information = if diagnostic.annotations().is_empty() {
            None
        } else {
            Some(
                diagnostic
                    .annotations()
                    .iter()
                    .map(|annotation| {
                        let range = to_proto::range(
                            annotation.range,
                            context.file.line_index(context.db),
                            context.encoding,
                        )?;
                        Ok(DiagnosticRelatedInformation {
                            location: Location {
                                uri: context.uri.clone(),
                                range,
                            },
                            message: annotation.message.clone(),
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?,
            )
        };

        diagnostics.push(Diagnostic {
            range,
            severity: Some(oak_severity_to_lsp(diagnostic.kind().severity())),
            code: Some(NumberOrString::String(
                diagnostic.kind().as_str().to_string(),
            )),
            source: Some(source.to_string()),
            message: diagnostic.message().to_string(),
            related_information,
            ..Default::default()
        });
    }

    Ok(diagnostics)
}

fn oak_severity_to_lsp(severity: OakSeverity) -> DiagnosticSeverity {
    match severity {
        OakSeverity::Error => DiagnosticSeverity::ERROR,
        OakSeverity::Warning => DiagnosticSeverity::WARNING,
        OakSeverity::Info => DiagnosticSeverity::INFORMATION,
        OakSeverity::Hint => DiagnosticSeverity::HINT,
    }
}

fn semantic_diagnostics(
    root: Node,
    context: &mut DiagnosticContext,
) -> anyhow::Result<Vec<Diagnostic>> {
    let mut diagnostics = Vec::new();

    // For semantic diagnostics, we only compute diagnostics for a top level
    // expression if that entire expression's subtree parsed successfully (i.e. if
    // `node.has_error()` returns `false` for that subtree).
    //
    // If a subtree failed to parse successfully, syntax diagnostics will
    // be reported for that subtree instead.
    //
    // This scheme allows us to emit some semantic diagnostics even when
    // we see syntax errors in other parts of the file.
    let mut cursor = root.walk();

    for child in root.children(&mut cursor) {
        if node_has_error_or_missing(&child) {
            continue;
        }

        recurse(child, context, &mut diagnostics)?;
    }

    Ok(diagnostics)
}

fn recurse(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    match node.node_type() {
        NodeType::FunctionDefinition => recurse_function(node, context, diagnostics),
        NodeType::ForStatement => recurse_for(node, context, diagnostics),
        NodeType::WhileStatement => recurse_while(node, context, diagnostics),
        NodeType::RepeatStatement => recurse_repeat(node, context, diagnostics),
        NodeType::IfStatement => recurse_if(node, context, diagnostics),
        NodeType::BracedExpression => recurse_braced_expression(node, context, diagnostics),
        NodeType::ParenthesizedExpression => {
            recurse_parenthesized_expression(node, context, diagnostics)
        },
        NodeType::Subset | NodeType::Subset2 => {
            recurse_subset_or_subset2(node, context, diagnostics)
        },
        NodeType::Call => recurse_call(node, context, diagnostics),
        NodeType::UnaryOperator(UnaryOperatorType::Tilde) => {
            recurse_formula(node, context, diagnostics)
        },
        NodeType::UnaryOperator(_) => recurse_default(node, context, diagnostics),
        NodeType::BinaryOperator(op) => match op {
            BinaryOperatorType::Tilde => recurse_formula(node, context, diagnostics),
            BinaryOperatorType::LeftAssignment => {
                recurse_left_assignment(node, context, diagnostics)
            },
            BinaryOperatorType::EqualsAssignment => {
                recurse_equals_assignment(node, context, diagnostics)
            },
            BinaryOperatorType::RightAssignment => {
                recurse_right_assignment(node, context, diagnostics)
            },
            BinaryOperatorType::LeftSuperAssignment => {
                recurse_left_super_assignment(node, context, diagnostics)
            },
            BinaryOperatorType::RightSuperAssignment => {
                recurse_right_super_assignment(node, context, diagnostics)
            },
            _ => recurse_default(node, context, diagnostics),
        },
        NodeType::NamespaceOperator(_) => recurse_namespace(node, context, diagnostics),
        NodeType::Error => bail!("`Error` nodes should have been skipped entirely."),
        _ => recurse_default(node, context, diagnostics),
    }
}

fn recurse_function(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // TODO: How should we handle default values for formal arguments to a function?
    // Note that the following is valid R code:
    //
    //    (function(a = b) { b <- 42; a })()
    //
    // So, to accurately diagnose the usage of a formal parameter,
    // we need to see what's in scope at the time when the parameter
    // is first used in the body of the function. (Then, add all the
    // wrinkles related to non-standard evaluation.)

    // Add a new symbols context for this scope.
    let mut context = context.clone();
    context.document_symbols.push(HashMap::new());
    let context = &mut context;

    // Recurse through the arguments, adding their symbols to the `context`
    let parameters = unwrap!(node.child_by_field_name("parameters"), None => {
        bail!("Missing `parameters` field in a `function_definition` node");
    });

    recurse_parameters(parameters, context, diagnostics)?;

    // Recurse through the body, if one exists
    if let Some(body) = node.child_by_field_name("body") {
        recurse(body, context, diagnostics)?;
    }

    Ok(())
}

fn recurse_for(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // First, scan the 'sequence' node.
    let sequence = unwrap!(node.child_by_field_name("sequence"), None => {
        bail!("Missing `sequence` field in a `for` node");
    });

    recurse(sequence, context, diagnostics)?;

    // Now, check for an identifier, and put that in scope.
    let variable = unwrap!(node.child_by_field_name("variable"), None => {
        bail!("Missing `variable` field in a `for` node");
    });

    if variable.is_identifier() {
        let name = variable.node_as_str(context.contents())?;
        let range = variable.range();
        context.add_defined_variable(name, range);
    }

    // Now, scan the body, if it exists
    if let Some(body) = node.child_by_field_name("body") {
        recurse(body, context, diagnostics)?;
    }

    ().ok()
}

fn recurse_if(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // First scan the `condition`.
    let condition = unwrap!(node.child_by_field_name("condition"), None => {
        bail!("Missing `condition` field in an `if` node.");
    });

    recurse(condition, context, diagnostics)?;

    // Now, scan the `consequence`.
    let consequence = unwrap!(node.child_by_field_name("consequence"), None => {
        bail!("Missing `consequence` field in an `if` node.");
    });

    recurse(consequence, context, diagnostics)?;

    // And finally the optional `alternative`
    if let Some(alternative) = node.child_by_field_name("alternative") {
        recurse(alternative, context, diagnostics)?;
    }

    ().ok()
}

fn recurse_while(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // First scan the `condition`.
    let condition = unwrap!(node.child_by_field_name("condition"), None => {
        bail!("Missing `condition` field in a `while` node.");
    });

    recurse(condition, context, diagnostics)?;

    // Now, scan the `body`, if it exists.
    if let Some(body) = node.child_by_field_name("body") {
        recurse(body, context, diagnostics)?;
    }

    ().ok()
}

fn recurse_repeat(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // Only thing to scan is the `body`, if it exists
    if let Some(body) = node.child_by_field_name("body") {
        recurse(body, context, diagnostics)?;
    }

    ().ok()
}

fn recurse_formula(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // TODO: Are there any sensible diagnostics we can do in a formula?
    // Beyond just checking for syntax errors, or things of that form?
    let mut context = context.clone();
    context.in_formula = true;
    let context = &mut context;

    if let Some(lhs) = node.child_by_field_name("lhs") {
        recurse(lhs, context, diagnostics)?;
    }
    if let Some(rhs) = node.child_by_field_name("rhs") {
        recurse(rhs, context, diagnostics)?;
    }

    ().ok()
}

fn recurse_left_super_assignment(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    let identifier = node.child_by_field_name("lhs");
    let expression = node.child_by_field_name("rhs");
    recurse_super_assignment(identifier, expression, context, diagnostics)
}

fn recurse_right_super_assignment(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    let identifier = node.child_by_field_name("rhs");
    let expression = node.child_by_field_name("lhs");
    recurse_super_assignment(identifier, expression, context, diagnostics)
}

fn recurse_super_assignment(
    identifier: Option<Node>,
    expression: Option<Node>,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // TODO: Check for a target within a parent scope.
    // We could probably add some more advanced diagnostics here, but for
    // now we want to make sure that the `identifier` isn't hit with a "symbol
    // not in scope" diagnostic, so we add it to the `document_symbols` map.
    recurse_assignment(identifier, expression, context, diagnostics)
}

fn recurse_left_assignment(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    let identifier = node.child_by_field_name("lhs");
    let expression = node.child_by_field_name("rhs");
    recurse_assignment(identifier, expression, context, diagnostics)
}

fn recurse_equals_assignment(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    let identifier = node.child_by_field_name("lhs");
    let expression = node.child_by_field_name("rhs");
    recurse_assignment(identifier, expression, context, diagnostics)
}

fn recurse_right_assignment(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    let identifier = node.child_by_field_name("rhs");
    let expression = node.child_by_field_name("lhs");
    recurse_assignment(identifier, expression, context, diagnostics)
}

fn recurse_assignment(
    identifier: Option<Node>,
    expression: Option<Node>,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    if let Some(identifier) = identifier {
        // Check for newly-defined variable
        handle_assignment_variable(&identifier, context)?;

        // Check for dotty assignment
        handle_assignment_dotty(&identifier, context)?;
    }

    // Recurse into expression for assignment.
    if let Some(expression) = expression {
        recurse(expression, context, diagnostics)?;
    }

    ().ok()
}

fn handle_assignment_variable(
    identifier: &Node,
    context: &mut DiagnosticContext,
) -> anyhow::Result<()> {
    if !identifier.is_identifier_or_string() {
        return Ok(());
    }

    let name = identifier.node_as_str(context.contents())?;
    let range = identifier.range();
    context.add_defined_variable(name, range);

    Ok(())
}

/// Support for dotty assignment
///
/// Comes in a few forms
/// - `.[x, y] <- list(1, 2)`
/// - `.[one, .., five] <- list(1, 2, 3, 4, 5)`
/// - `.[foo = y] <- list(x = 1, y = 2, z = 3)`
/// - `.[x, .[y, .[z]]] <- list(1, list(2, list(3)))`
///
/// https://cran.r-project.org/web/packages/dotty/index.html
fn handle_assignment_dotty(
    identifier: &Node,
    context: &mut DiagnosticContext,
) -> anyhow::Result<()> {
    if !identifier.is_subset() {
        // Not a subset call of the form `.[]`
        return Ok(());
    };

    let Some(dot) = identifier.child_by_field_name("function") else {
        return Ok(());
    };
    if !dot.is_identifier() {
        return Ok(());
    };

    let dot = dot.node_as_str(context.contents())?;
    if dot != "." {
        return Ok(());
    };

    // Make sure we're not being invoked within a magrittr pipe, since
    // '.' has special semantics in that scope.
    if node_is_within_magrittr_pipe(identifier, context)? {
        return Ok(());
    }

    // Iterate over each argument, and look for identifiers.
    let Some(arguments) = identifier.child_by_field_name("arguments") else {
        return Ok(());
    };

    let mut cursor = arguments.walk();

    for child in arguments.children_by_field_name("argument", &mut cursor) {
        // i.e. `.[foo = x] <- lst`
        // If we find a name, we are done. The above example means "extract x from lst as foo",
        // so we don't want to define a variable for `x` there.
        if let Some(name) = child.child_by_field_name("name") {
            let range = name.range();
            let name = name.node_as_str(context.contents())?;
            context.add_defined_variable(name, range);
            continue;
        };

        let Some(value) = child.child_by_field_name("value") else {
            continue;
        };

        // i.e. `.[x, y]` where `value` is just a name that dotty assigns to
        if value.is_identifier() {
            let range = value.range();
            let name = value.node_as_str(context.contents())?;
            context.add_defined_variable(name, range);
            continue;
        }

        // i.e. `.[x, .[y]]` where unpacking is recursive
        if value.is_subset() {
            handle_assignment_dotty(&value, context)?;
            continue;
        }
    }

    Ok(())
}

fn node_is_within_magrittr_pipe(node: &Node, context: &DiagnosticContext) -> anyhow::Result<bool> {
    // Start search with the parent so we don't return `true` if we are already on the `%>%`
    let Some(node) = node.parent() else {
        return Ok(false);
    };

    match node_find_magrittr_pipe(&node, context)? {
        Some(_) => Ok(true),
        None => Ok(false),
    }
}

fn node_find_magrittr_pipe<'tree>(
    node: &Node<'tree>,
    context: &DiagnosticContext,
) -> anyhow::Result<Option<Node<'tree>>> {
    if node.is_magrittr_pipe_operator(context.contents())? {
        // Found one!
        return Ok(Some(*node));
    }

    if node.is_braced_expression() {
        // Stop recursion if we hit a brace
        return Ok(None);
    }

    let Some(node) = node.parent() else {
        // Stop recursion if no parent
        return Ok(None);
    };

    node_find_magrittr_pipe(&node, context)
}

fn recurse_namespace(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // This is really a syntax issue, but the RHS is optional in the grammar,
    // so `dplyr::` is technically allowed and we have to check for this in
    // the semantic path instead.
    crate::diagnostics_syntax::diagnose_missing_namespace_operator(node, context, diagnostics)?;

    let lhs = unwrap!(node.child_by_field_name("lhs"), None => {
        return ().ok();
    });

    // Treat workspace packages as available even when they aren't installed.
    // This applies to `pkg::` references anywhere, not just inside the package.
    let package = lhs.node_as_str(context.contents())?;
    if context.package_by_name(package).is_none() {
        let range = lhs.range();
        let range = lsp_range_from_tree_sitter_range(
            range,
            context.file.line_index(context.db),
            context.encoding,
        )?;
        let message = format!("Package '{}' is not installed.", package);
        let diagnostic = Diagnostic::new_simple(range, message);
        diagnostics.push(diagnostic);
    }

    // Check for a symbol in this namespace.
    let rhs = unwrap!(node.child_by_field_name("rhs"), None => {
        return ().ok();
    });

    if !rhs.is_identifier_or_string() {
        return ().ok();
    }

    // TODO: Check if this variable is defined in the requested namespace.
    ().ok()
}

fn recurse_parameters(
    node: Node,
    context: &mut DiagnosticContext,
    _diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // TODO: Should we do anything with default values? i.e. `function(x = 4)`?
    // They are marked with a field name of `"default"`.
    let mut cursor = node.walk();

    for child in node.children_by_field_name("parameter", &mut cursor) {
        let name = unwrap!(child.child_by_field_name("name"), None => {
            bail!("Missing a `name` field in a `parameter` node.");
        });

        let symbol = name.node_as_str(context.contents())?;
        let location = name.range();

        context.add_defined_variable(symbol, location);
    }

    ().ok()
}

fn recurse_braced_expression(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // Recurse into body statements.
    let mut cursor = node.walk();

    for child in node.children_by_field_name("body", &mut cursor) {
        recurse(child, context, diagnostics)?;
    }

    ().ok()
}

fn recurse_parenthesized_expression(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    let Some(body) = node.child_by_field_name("body") else {
        // Would be unexpected, grammar requires exactly 1 `body`
        return Ok(());
    };
    recurse(body, context, diagnostics)
}

/// Default recursion for arguments of a call-like node
///
/// This applies for function calls, subset, and subset2, all of which are guaranteed
/// to have the same tree-sitter node structure (i.e., with an `arguments` child).
fn recurse_call_like_arguments_default(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> anyhow::Result<()> {
    // TODO: Can we better handle NSE in things like `quote()` and
    // `dplyr::mutate()` so we don't have to turn off certain diagnostics when
    // we are inside a call's arguments?

    // We used to clone `context` here to prevent assignments from applying to
    // the caller. We now purposely preserve the caller's context with its
    // `document_symbols`. We explicitly want to index symbols assigned in the
    // call arguments to avoid false positive lints about missing symbols, see
    // https://github.com/posit-dev/positron/issues/3048.
    //
    // Because of the way we traverse the syntax tree, this makes the assumption
    // that execution order is deterministic from left to right. This is not
    // necessarily correct since arguments are lazily evaluated, and whether
    // this is true depends on the function's implementation. For now we assume
    // every function behaves like `list()`, which is our default model of
    // strict evaluation.
    with_in_call_like_arguments(context, |context| {
        let Some(arguments) = node.child_by_field_name("arguments") else {
            return Ok(());
        };

        // Iterate over and recurse into `arguments`
        let mut cursor = arguments.walk();
        let children = arguments.children_by_field_name("argument", &mut cursor);

        for child in children {
            // Recurse into `value`s
            if let Some(value) = child.child_by_field_name("value") {
                recurse(value, context, diagnostics)?;
            }
        }

        Ok(())
    })
}

fn with_in_call_like_arguments<F>(context: &mut DiagnosticContext, f: F) -> anyhow::Result<()>
where
    F: FnOnce(&mut DiagnosticContext) -> anyhow::Result<()>,
{
    // Save `in_call_like_arguments` to restore it on exit. Necessary to handle nested calls
    // and maintain the state to `true` until we've left the outermost call.
    let in_call_like_arguments = context.in_call_like_arguments;
    context.in_call_like_arguments = true;

    let result = f(context);

    // Reset on exit
    context.in_call_like_arguments = in_call_like_arguments;
    result
}

fn recurse_call(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // Run diagnostics on the call itself
    dispatch(node, context, diagnostics);

    // Recurse into the callee
    let Some(callee) = node.child_by_field_name("function") else {
        return Ok(());
    };
    recurse(callee, context, diagnostics)?;

    // dispatch based on the function
    //
    // TODO: Handle certain 'scope-generating' function calls, e.g.
    // things like 'local({ ... })'.
    let fun = callee.node_as_str(context.contents())?;

    match fun {
        "library" | "require" if matches!(context.unknown_names, UnknownNames::Session) => {
            // Track symbols exported by `library()` or `require()` calls
            if let Err(err) = handle_package_attach_call(node, context) {
                log::warn!("Can't handle attach call: {err:?}");
            }
        },
        _ => {},
    };

    // Continue with default recursion to handle any other arguments
    recurse_call_like_arguments_default(node, context, diagnostics)?;

    ().ok()
}

fn handle_package_attach_call(node: Node, context: &mut DiagnosticContext) -> anyhow::Result<()> {
    // Find the first argument (package name). Positionally for now, no attempt
    // at argument matching whatsoever.
    let Some(package_node) = node.arguments_values().flatten().next() else {
        return Err(anyhow::anyhow!("Can't unpack attached package argument"));
    };

    // Just bail if `character.only` is passed, even if it's actually `FALSE`.
    // We'll do better when we have a more capable argument inspection
    // infrastructure.
    if node
        .arguments_names_as_string(context.contents())
        .flatten()
        .any(|n| n == "character.only")
    {
        return Ok(());
    }

    let package_name = package_node.get_identifier_or_string_text(context.contents())?;
    attach_package(package_name, node.end_position(), context);

    Ok(())
}

/// Record the exports that `library(package_name)` makes available from
/// `attach_pos` onwards, including packages it attaches in turn.
fn attach_package(package_name: &str, attach_pos: Point, context: &mut DiagnosticContext) {
    insert_package_exports(package_name, attach_pos, context);

    // Also attach the direct `Depends` and meta-package members, if any
    let depends = context
        .package_by_name(package_name)
        .and_then(|package| package.depends(context.db).as_deref())
        .unwrap_or_default();
    for package_name in implied_attach_names(package_name, depends) {
        insert_package_exports(package_name, attach_pos, context);
    }
}

fn insert_package_exports(package_name: &str, attach_pos: Point, context: &mut DiagnosticContext) {
    let Some(package) = context.package_by_name(package_name) else {
        // Package is not installed. This is linted via another path.
        return;
    };

    // Start from explicit `NAMESPACE` exports
    let mut exports = package.namespace(context.db).exports.clone().into_vec();

    // Add all documented symbols. This should cover documented datasets to avoid some
    // false positives in favor of allowing some false negatives. This is admittedly a
    // bit of a stopgap!
    if let Some(index) = package.index(context.db) {
        exports.extend(index.names().iter().cloned());
    }

    // No need to worry about sorting or deduplicating, the `HashSet` takes care of this
    context
        .library_symbols
        .entry(attach_pos)
        .or_default()
        .extend(exports);
}

fn recurse_subset_or_subset2(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // Run diagnostics on the call itself
    dispatch(node, context, diagnostics);

    // Recurse into the callee
    let Some(callee) = node.child_by_field_name("function") else {
        return Ok(());
    };
    recurse(callee, context, diagnostics)?;

    recurse_call_like_arguments_default(node, context, diagnostics)
}

fn recurse_default(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    // Apply diagnostic functions to node.
    dispatch(node, context, diagnostics);
    recurse_children(node, context, diagnostics)
}

fn recurse_children(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<()> {
    let mut cursor = node.walk();

    for child in node.children(&mut cursor) {
        recurse(child, context, diagnostics)?;
    }

    Ok(())
}

fn dispatch(node: Node, context: &mut DiagnosticContext, diagnostics: &mut Vec<Diagnostic>) {
    let result: Result<bool> = local! {
        check_invalid_na_comparison(node, context, diagnostics)?;
        check_symbol_in_scope(node, context, diagnostics)?;
        check_unexpected_assignment_in_if_conditional(node, context, diagnostics)?;
        true.ok()
    };

    if let Err(error) = result {
        log::error!("{error}");
    }
}

// TODO: Move this to `recurse_binary_equal()` and get it out of `dispatch()`
fn check_invalid_na_comparison(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<bool> {
    let n = node.child_count();
    if n == 0 {
        return false.ok();
    }

    if node.node_type() != NodeType::BinaryOperator(BinaryOperatorType::Equal) {
        return false.ok();
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let contents = child.node_as_str(context.contents())?;

        if matches!(contents, "NA" | "NaN" | "NULL") {
            let message = match contents {
                "NA" => "Consider using `is.na()` to check `NA` values.",
                "NaN" => "Consider using `is.nan()` to check `NaN` values.",
                "NULL" => "Consider using `is.null()` to check `NULL` values.",
                _ => continue,
            };
            let range = child.range();
            let range = lsp_range_from_tree_sitter_range(
                range,
                context.file.line_index(context.db),
                context.encoding,
            )?;
            let mut diagnostic = Diagnostic::new_simple(range, message.into());
            diagnostic.severity = Some(DiagnosticSeverity::INFORMATION);
            diagnostics.push(diagnostic);
        }
    }

    true.ok()
}

// TODO: Move this to `recurse_if()` and get it out of `dispatch()`
fn check_unexpected_assignment_in_if_conditional(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<bool> {
    let n = node.child_count();
    if n == 0 {
        return false.ok();
    }

    if node.node_type() != NodeType::IfStatement {
        return false.ok();
    }

    let condition = unwrap!(node.child_by_field_name("condition"), None => {
        return false.ok();
    });

    if condition.node_type() != NodeType::BinaryOperator(BinaryOperatorType::EqualsAssignment) {
        return false.ok();
    }

    let range = condition.range();
    let range = lsp_range_from_tree_sitter_range(
        range,
        context.file.line_index(context.db),
        context.encoding,
    )?;
    let message = "Unexpected '='; use '==' to compare values for equality.";
    let diagnostic = Diagnostic::new_simple(range, message.into());
    diagnostics.push(diagnostic);

    true.ok()
}

// TODO: Move this to `recurse_identifier()` and get it out of `dispatch()`
fn check_symbol_in_scope(
    node: Node,
    context: &mut DiagnosticContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<bool> {
    // Skip if we're in a formula.
    if context.in_formula {
        return false.ok();
    }

    // Skip if we're working on the arguments of a call-like node
    if context.in_call_like_arguments {
        return false.ok();
    }

    // Skip if this isn't an identifier.
    if !node.is_identifier() {
        return false.ok();
    }

    // Skip if this identifier belongs to a '$' or `@` node.
    if let Some(parent) = node.parent() {
        if matches!(parent.node_type(), NodeType::ExtractOperator(_)) {
            if let Some(rhs) = parent.child_by_field_name("rhs") {
                if rhs == node {
                    return false.ok();
                }
            }
        }
    }

    // Skip if a symbol with this name is in scope.
    let name = node.node_as_str(context.contents())?;
    let in_scope = match context.unknown_names {
        UnknownNames::Disabled => return false.ok(),
        UnknownNames::Session => context.has_definition(name, node.start_position()),
        UnknownNames::Facts => resolver_may_bind(node, name, context)?,
    };
    if in_scope {
        return false.ok();
    }

    // A missing import in another file could bind `name`. Wait until we'd
    // warn to check the limit, since the first check can index the whole
    // workspace. Salsa reuses the result across names and files.
    if workspace_analysis_limit(context.db).is_some() {
        return false.ok();
    }

    // No symbol in scope; provide a diagnostic.
    let range = node.range();
    let range = lsp_range_from_tree_sitter_range(
        range,
        context.file.line_index(context.db),
        context.encoding,
    )?;
    let identifier = node.node_as_str(context.contents())?;
    let message = format!("No symbol named '{}' in scope.", identifier);
    let mut diagnostic = Diagnostic::new_simple(range, message);
    diagnostic.severity = Some(DiagnosticSeverity::WARNING);
    diagnostics.push(diagnostic);

    true.ok()
}

/// Treat missing supplier reports as uncheckable, not as lookup misses.
fn resolver_may_bind(node: Node, name: &str, context: &DiagnosticContext) -> Result<bool> {
    // The native pipe's `_` placeholder does not require a binding.
    if name == "_" {
        return true.ok();
    }
    let offset = node.start_byte().try_into()?;
    context.file.name_may_be_in_scope(context.db, offset).ok()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::path::PathBuf;

    use aether_lsp_utils::proto::PositionEncoding;
    use aether_path::FilePath;
    use biome_line_index::WideEncoding;
    use oak_db::DbInputs;
    use oak_db::EnvironmentFailure;
    use oak_db::EnvironmentFailureKind;
    use oak_db::File;
    use oak_db::Notebook;
    use oak_db::OakDatabase;
    use oak_db::Package;
    use oak_db::SourceDb;
    use oak_scan::list_libraries;
    use oak_scan::DbScan;
    use oak_scan::ScanScheduler;
    use oak_scan::SuppliedFacts;
    use salsa::Setter;
    use tempfile::TempDir;
    use tower_lsp_server::ls_types as lsp_types;
    use tower_lsp_server::ls_types::Position;
    use tower_lsp_server::ls_types::Uri;

    use super::default_environment_fixes;
    use super::workspace_environment_fixes;
    use super::DiagnosticsConfig;

    const TEST_RESTART: &str = "restart R";
    const TEST_SOURCE: &str = "ark";

    /// The package named `name` as the default environment sees it, for tests
    /// whose libraries come from `set_library_paths()` or that only use
    /// workspace packages.
    fn default_package(db: &dyn SourceDb, name: &str) -> Option<Package> {
        db.default_environment().package_by_name(db, name)
    }

    fn default_fixes() -> String {
        default_environment_fixes(TEST_RESTART)
    }

    fn workspace_fixes() -> String {
        workspace_environment_fixes(TEST_RESTART)
    }

    struct TestState {
        db: OakDatabase,
        session_scopes: Vec<Vec<String>>,
        config: DiagnosticsConfig,
    }

    /// Defaults to one empty scope, a session whose global environment and
    /// search path define nothing. Empty `session_scopes` would skip the
    /// unknown-symbol check that most tests exercise.
    impl Default for TestState {
        fn default() -> Self {
            Self {
                db: OakDatabase::default(),
                session_scopes: vec![Vec::new()],
                config: DiagnosticsConfig::default(),
            }
        }
    }

    impl TestState {
        fn with_db(db: OakDatabase) -> Self {
            Self {
                db,
                ..Default::default()
            }
        }

        fn diagnose(&self, file: File, uri: &Uri) -> Vec<lsp_types::Diagnostic> {
            self.diagnose_with(file, uri, false)
        }

        fn diagnose_with(
            &self,
            file: File,
            uri: &Uri,
            testthat: bool,
        ) -> Vec<lsp_types::Diagnostic> {
            super::generate_diagnostics(
                &self.db,
                file,
                uri,
                &self.config,
                TEST_RESTART,
                TEST_SOURCE,
                PositionEncoding::Wide(WideEncoding::Utf16),
                &self.session_scopes,
                testthat,
                false,
            )
        }
    }

    fn generate_diagnostics(code: &str, state: &TestState) -> Vec<lsp_types::Diagnostic> {
        let url = url::Url::parse("file:///test.R").unwrap();
        let uri: Uri = url.as_str().parse().unwrap();
        let file = oak_db::File::new(
            &state.db,
            FilePath::from_url(&url),
            oak_db::FileRevision::zero(),
            Some(code.to_string()),
            None,
        );
        state.diagnose(file, &uri)
    }

    /// A path as diagnostics show it, after `FilePath` normalization. The raw
    /// `TempDir` path can differ, for example with a doubled `TMPDIR` separator.
    fn shown(path: &Path) -> String {
        let file_path = FilePath::from_path_buf(path.to_path_buf()).unwrap();
        file_path.as_path().unwrap().to_string()
    }

    /// Scan `paths` as the workspace folders until no scan is pending.
    fn set_workspace_paths(db: &mut OakDatabase, paths: &[PathBuf]) {
        let mut scheduler = ScanScheduler::new();
        let mut requests = scheduler.set_workspace_paths(db, paths);
        while let Some(request) = requests.pop() {
            let result = request.run();
            requests.extend(scheduler.apply_scan_completed(db, result));
        }
    }

    /// Install a package named `name` exporting `exports` into the library
    /// directory `library`, writing the `DESCRIPTION` and `NAMESPACE` files
    /// that the library scanner reads.
    fn install_package(library: &Path, name: &str, exports: &[&str]) {
        let package = library.join(name);
        std::fs::create_dir(&package).unwrap();
        std::fs::write(
            package.join("DESCRIPTION"),
            format!("Package: {name}\nVersion: 1.0\n"),
        )
        .unwrap();
        let namespace: String = exports
            .iter()
            .map(|export| format!("export({export})\n"))
            .collect();
        std::fs::write(package.join("NAMESPACE"), namespace).unwrap();
        oak_package_metadata::tests::mark_installed(&package);
    }

    fn standalone_state(library: &Path) -> TestState {
        let mut state = TestState::default();
        state.db.set_library_paths(&[library.to_path_buf()]);
        state.session_scopes.clear();
        state
    }

    fn messages(code: &str, state: &TestState) -> Vec<String> {
        generate_diagnostics(code, state)
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect()
    }

    #[test]
    fn standalone_names_and_conditional_exports() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "base", &[]);
        std::fs::remove_file(library.path().join("base/NAMESPACE")).unwrap();
        install_package(library.path(), "pkg", &["attached"]);
        install_package(library.path(), "utils", &[]);
        std::fs::write(
            library.path().join("utils/NAMESPACE"),
            "if (platform) { if (other) export(foo) else exportMethods('bar') } else export(baz)\n",
        )
        .unwrap();
        install_package(library.path(), "datasets", &[]);
        let data = library.path().join("datasets/data");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("Rdata.rds"), "").unwrap();

        let mut state = standalone_state(library.path());
        let base = default_package(&state.db, "base").unwrap();
        base.set_export_names(&mut state.db, Some(vec!["mean".into(), "library".into()]));
        let datasets = default_package(&state.db, "datasets").unwrap();
        let code = "x <- 1\nx\nmean(unchecked)\nx$field\nx@slot\n~formula\npkg::attached\nlibrary(pkg)\nattached\nfoo\nbar\nbaz\niris\ntypo\n";
        let revision = datasets.description_revision(&state.db);
        state.db.record_package_facts_failure(datasets, revision);
        assert!(messages(code, &state).is_empty());
        state.db.merge_package_facts(datasets, SuppliedFacts {
            lazy_data: Some(vec!["iris".into()]),
            ..Default::default()
        });
        assert_eq!(messages(code, &state), ["No symbol named 'typo' in scope."]);
    }

    // The `_` of a pipe needs no binding, but a name in backticks does.
    #[test]
    fn absence_check_is_silent_on_the_placeholder() {
        let library = TempDir::new().unwrap();
        let state = standalone_with_base(library.path(), &["list"]);
        for stage in ["_$a", "_@a", "_[1]", "_[[1]]"] {
            let code = format!("x <- list(1)\nx |> {stage}\n");
            assert_eq!((stage, messages(&code, &state)), (stage, vec![]));
        }
        assert_eq!(messages("`_`\n", &state), [
            "No symbol named '`_`' in scope."
        ]);
    }

    // Baseline: the absence check is silent on a name that only a callee's
    // function lookup reads, at a string or at a bound non-function. It
    // skips call arguments, as for `mean(unchecked)` above, and checks a
    // top-level symbol. R 4.5.2 stops in both calls.
    #[test]
    fn absence_check_is_silent_on_function_lookups_at_arguments() {
        let library = TempDir::new().unwrap();
        let state = standalone_with_base(library.path(), &["lapply"]);
        assert!(messages("lapply(1, \"nosuch\")\n", &state).is_empty());
        assert!(messages("zz <- 5\nlapply(1, zz)\n", &state).is_empty());
        assert!(messages("lapply(1, nosuch)\n", &state).is_empty());
        assert_eq!(messages("nosuch\n", &state), [
            "No symbol named 'nosuch' in scope."
        ]);
    }

    fn standalone_with_base(library: &Path, names: &[&str]) -> TestState {
        install_package(library, "base", &[]);
        let mut state = standalone_state(library);
        supply_base_names(&mut state, names);
        state
    }

    fn supply_base_names(state: &mut TestState, names: &[&str]) {
        let base = default_package(&state.db, "base").unwrap();
        base.set_export_names(
            &mut state.db,
            Some(names.iter().copied().map(String::from).collect()),
        );
    }

    #[test]
    fn standalone_guarded_attach_reaches_join_but_not_sibling() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &["inside", "sibling", "after"]);
        let state = standalone_with_base(library.path(), &["interactive", "library"]);
        let code = "if (interactive()) { library(pkg); inside() } else { sibling() }\nafter()";
        assert_eq!(messages(code, &state), [
            "No symbol named 'sibling' in scope."
        ]);

        let code = "for (i in 1) { library(pkg); inside() }\nafter()\ntypo";
        assert_eq!(messages(code, &state), ["No symbol named 'typo' in scope."]);
    }

    #[test]
    fn standalone_disputed_direct_attach_preserves_unknown_name_evidence() {
        let library = TempDir::new().unwrap();
        let lib = library.path();
        install_package(lib, "provider", &["visible"]);
        let mut state = standalone_with_base(lib, &["library", "identity"]);
        let code = "if (TRUE) library <- identity\nlibrary(provider)\nvisible()\ntypo";
        assert_eq!(messages(code, &state), ["No symbol named 'typo' in scope."]);
        std::fs::write(
            lib.join("provider/DESCRIPTION"),
            "Package: provider\nVersion: 1\nDepends: missingdep\n",
        )
        .unwrap();
        state.db.set_library_paths(&[lib.to_owned()]);
        supply_base_names(&mut state, &["library", "identity"]);
        assert!(messages(code, &state).is_empty());
    }

    #[test]
    fn standalone_unconditional_wrapped_attach() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &["before", "after"]);
        let state = standalone_with_base(library.path(), &[
            "library",
            "suppressPackageStartupMessages",
        ]);
        let code = "f <- function() after()\nbefore()\nsuppressPackageStartupMessages(library(pkg))\nafter()\ntypo";
        assert_eq!(messages(code, &state), [
            "No symbol named 'before' in scope.",
            "No symbol named 'typo' in scope."
        ]);
    }

    #[test]
    fn standalone_guarded_attach_reaches_later_uses_in_the_same_body_and_descendants() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &[
            "before", "inside", "after", "nested", "sibling", "outside",
        ]);
        let state = standalone_with_base(library.path(), &["library"]);
        let code = "
            f <- function(cond) {
                before()
                if (cond) { library(pkg); inside() }
                after()
                g <- function() nested()
            }
            h <- function() sibling()
            outside()
        ";
        assert_eq!(messages(code, &state), [
            "No symbol named 'before' in scope.",
            "No symbol named 'sibling' in scope.",
            "No symbol named 'outside' in scope."
        ]);
    }

    #[test]
    fn standalone_depends_shares_attach_visibility_and_gate() {
        let library = TempDir::new().unwrap();
        let lib = library.path();
        install_package(lib, "lme4", &[]);
        std::fs::write(
            lib.join("lme4/DESCRIPTION"),
            "Package: lme4\nVersion: 1.0\nDepends: R (>= 4.1), Matrix\n",
        )
        .unwrap();
        let mut state = standalone_with_base(lib, &["library"]);
        let code = "Matrix()\nlibrary(lme4)\nMatrix()\nf <- function() Matrix()\ntypo";
        assert!(messages(code, &state).is_empty());
        install_package(lib, "Matrix", &["Matrix"]);
        // Matrix and lme4 form a cycle. leaf is only reachable through Matrix.
        std::fs::write(
            lib.join("Matrix/DESCRIPTION"),
            "Package: Matrix\nVersion: 1\nDepends: lme4, leaf\n",
        )
        .unwrap();
        install_package(lib, "leaf", &[]);
        std::fs::write(lib.join("leaf/NAMESPACE"), "exportPattern('^leaf')").unwrap();
        state.db.set_library_paths(&[lib.to_owned()]);
        supply_base_names(&mut state, &["library"]);
        let code = format!("{code}\nleaf_export()");
        assert!(messages(&code, &state).is_empty());
        let leaf = default_package(&state.db, "leaf").unwrap();
        leaf.set_export_names(&mut state.db, Some(vec!["leaf_export".into()]));
        assert_eq!(messages(&code, &state), [
            "No symbol named 'Matrix' in scope.",
            "No symbol named 'typo' in scope."
        ]);
    }

    #[test]
    fn standalone_tidy_attaches() {
        for (suite, member, function) in [
            ("tidyverse", "dplyr", "mutate"),
            ("tidymodels", "recipes", "recipe"),
        ] {
            let library = TempDir::new().unwrap();
            let lib = library.path();
            install_package(lib, suite, &[]);
            for name in super::implied_attach_names(suite, &[]).filter(|&name| name != member) {
                install_package(lib, name, &[]);
            }
            let mut state = standalone_with_base(lib, &["library"]);
            let code = format!("typo\nlibrary({suite})\n{function}(x)");
            assert!(messages(&code, &state).is_empty());
            install_package(lib, member, &[function]);
            state.db.set_library_paths(&[lib.to_owned()]);
            supply_base_names(&mut state, &["library"]);
            assert_eq!(messages(&code, &state), [
                "No symbol named 'typo' in scope."
            ]);
        }
    }

    #[test]
    fn standalone_only_recognized_attaches_block_absence_checks() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pacman", &["p_load"]);
        let mut state = standalone_with_base(library.path(), &["library", "require", "lapply"]);
        state.config.experimental = true;
        for call in [
            "for (p in pkgs) library(p, character.only = TRUE)",
            "base::require(get_name(), character.only = TRUE)",
            "library(pack = get_name(), character.only = TRUE)",
            "library(pacman, character.only = flag)",
            "library(pacman, char = TRUE)",
        ] {
            assert!(messages(&format!("typo\n{call}"), &state).is_empty());
        }
        assert_eq!(messages("typo\nlibrary(notinstalled)", &state), [
            "Oak couldn't find `notinstalled` in the R libraries for this project."
        ]);
        for call in [
            "pacman::p_load(pkg)",
            "lapply(pkgs, library, character.only = TRUE)",
            "library <- function(x) x\nlibrary(p, character.only = TRUE)",
            "library()",
            "library(quietly = TRUE)",
            "library(\"pacman\", character.only = flag)",
            "library(\"pacman\", character.only = TRUE)",
        ] {
            assert_eq!(messages(&format!("typo\n{call}"), &state), [
                "No symbol named 'typo' in scope."
            ]);
        }
    }

    #[test]
    fn standalone_source_inherits_implied_attaches_and_forwards_dynamic_blocker() {
        let library = TempDir::new().unwrap();
        let lib = library.path();
        install_package(lib, "parentpkg", &[]);
        install_package(lib, "dep", &["visible"]);
        std::fs::write(
            lib.join("parentpkg/DESCRIPTION"),
            "Package: parentpkg\nVersion: 1\nDepends: dep\n",
        )
        .unwrap();
        let mut state = standalone_with_base(lib, &["library", "source"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        let main = root.join("main.R");
        let helper = root.join("helper.R");
        let after = root.join("after.R");
        std::fs::write(
            &main,
            "if (TRUE) { library(parentpkg); source('helper.R') }\nsource('after.R')\ntypo",
        )
        .unwrap();
        std::fs::write(&helper, "visible()\ntypo").unwrap();
        std::fs::write(&after, "visible()\ntypo").unwrap();
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        assert_eq!(diagnostic_messages(&state, &helper), [
            "No symbol named 'typo' in scope."
        ]);
        assert_eq!(diagnostic_messages(&state, &after), [
            "No symbol named 'typo' in scope."
        ]);
        assert_eq!(diagnostic_messages(&state, &main), [
            "No symbol named 'typo' in scope."
        ]);
        let path = FilePath::from_path_buf(helper).unwrap();
        state
            .db
            .upsert_editor(path, "library(p, character.only = TRUE)".into());
        assert!(diagnostic_messages(&state, &main).is_empty());
    }

    #[test]
    fn standalone_optional_defaults_and_host_fixture() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "envfixture", &["known"]);
        let code = "x <- 1\nmean(x)\nenvfixture::known\nunknown_name\n";
        assert!(messages(code, &standalone_state(library.path())).is_empty()); // no base facts
        let mut state = standalone_with_base(library.path(), &["mean"]);
        let expected = ["No symbol named 'unknown_name' in scope."];
        assert_eq!(messages(code, &state), expected);
        // Installed after the scan, so stats isn't in the name index yet.
        install_package(library.path(), "stats", &["median"]);
        assert!(messages(code, &state).is_empty());
        state.db.set_library_paths(&[library.path().to_owned()]);
        supply_base_names(&mut state, &["mean"]);
        assert_eq!(messages(&format!("{code}median(x)"), &state), expected);
    }

    #[test]
    fn standalone_package_depends_and_testthat_defaults() {
        let library = TempDir::new().unwrap();
        let lib = library.path();
        install_package(lib, "dep", &["from_dep"]);
        install_package(lib, "imported", &["from_import"]);
        install_package(lib, "stats", &["median"]);
        install_package(lib, "testthat", &["expect_true"]);
        let mut state = standalone_with_base(lib, &["mean"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        std::fs::write(
            root.join("DESCRIPTION"),
            "Package: localpkg\nVersion: 1\nDepends: dep\n",
        )
        .unwrap();
        std::fs::write(root.join("NAMESPACE"), "import(imported)\n").unwrap();
        std::fs::create_dir(root.join("R")).unwrap();
        std::fs::create_dir_all(root.join("tests/testthat")).unwrap();
        let script = root.join("R/code.R");
        let setup = root.join("tests/testthat/setup.R");
        for path in [&script, &setup] {
            std::fs::write(
                path,
                "mean\nfrom_dep\nfrom_import\nmedian\nexpect_true\ntypo",
            )
            .unwrap();
        }
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        assert_eq!(diagnostic_messages(&state, &script), [
            "No symbol named 'median' in scope.",
            "No symbol named 'expect_true' in scope.",
            "No symbol named 'typo' in scope."
        ]);
        assert_eq!(diagnostic_messages(&state, &setup), [
            "No symbol named 'typo' in scope."
        ]);
    }

    #[test]
    fn standalone_package_namespace_and_workspace_data() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "stats", &["median"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        std::fs::write(
            root.join("DESCRIPTION"),
            "Package: localpkg\nVersion: 1.0\nLazyData: true\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("R")).unwrap();
        let script = root.join("R/code.R");
        std::fs::write(&script, "median(x)\nmydata\ntypo").unwrap();
        let mut state = standalone_with_base(library.path(), &["library"]);
        for namespace in [
            None,
            Some("import(missing)"),
            Some("if (platform) { import(stats) }"),
            Some("if (a) export(x) else if (b) importFrom(stats, median)"),
            Some("export(local_fn)"),
        ] {
            if let Some(text) = namespace {
                std::fs::write(root.join("NAMESPACE"), text).unwrap();
            }
            set_workspace_paths(&mut state.db, &[]);
            set_workspace_paths(&mut state.db, &[root.to_owned()]);
            let messages = diagnostic_messages(&state, &script);
            if namespace == Some("export(local_fn)") {
                assert_eq!(messages, [
                    "No symbol named 'median' in scope.",
                    "No symbol named 'mydata' in scope.",
                    "No symbol named 'typo' in scope."
                ]);
            } else {
                assert!(messages.is_empty());
            }
            if namespace.is_none() {
                let file = state
                    .db
                    .file_by_path(&FilePath::from_path_buf(script.clone()).unwrap())
                    .unwrap();
                assert!(!file.unknown_names_complete(&state.db, |_, _, _| panic!(
                    "absent workspace NAMESPACE is not an error"
                )));
            }
        }
        assert_eq!(messages("library(localpkg)\nlocal_fn()\ntypo", &state), [
            "No symbol named 'typo' in scope."
        ]);
        std::fs::create_dir(root.join("data")).unwrap();
        std::fs::write(root.join("data/mydata.rda"), []).unwrap();
        assert!(diagnostic_messages(&state, &script).is_empty());
        assert!(messages("library(localpkg)\nmydata\ntypo", &state).is_empty());
    }

    #[test]
    fn standalone_late_attach_gates_the_whole_file() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &[]);
        install_package(library.path(), "base", &[]);
        std::fs::write(library.path().join("pkg/NAMESPACE"), "exportPattern('^x')").unwrap();
        let mut state = standalone_state(library.path());
        let pkg = default_package(&state.db, "pkg").unwrap();
        let revision = pkg.description_revision(&state.db);
        let code = "typo\nf <- function() base::library(pkg)\n1 == NA\n";
        let independent = "Consider using `is.na()` to check `NA` values.";
        let base = default_package(&state.db, "base").unwrap();
        state.db.merge_package_facts(base, SuppliedFacts {
            export_names: Some(vec!["library".into()]),
            ..Default::default()
        });
        assert_eq!(messages(code, &state), [independent]); // unresolved pattern
        pkg.set_export_names(&mut state.db, Some(vec![]));
        state.db.set_facts_may_be_computed(true);
        assert!(pkg.is_pending(&state.db));
        assert_eq!(messages(code, &state), [independent]);
        state.db.record_package_facts_failure(pkg, revision);
        assert!(!pkg.is_pending(&state.db));
        assert_eq!(messages(code, &state), [independent]);
        state.db.merge_package_facts(pkg, SuppliedFacts {
            export_names: Some(vec![]),
            ..Default::default()
        });
        assert_eq!(messages(code, &state), [
            "No symbol named 'typo' in scope.",
            independent
        ]);
    }

    #[test]
    fn standalone_bad_namespace_suppresses_and_reports_at_attach() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &[]);
        std::fs::write(library.path().join("pkg/NAMESPACE"), "export(").unwrap();
        install_package(library.path(), "base", &[]);
        let mut state = standalone_state(library.path());
        let base = default_package(&state.db, "base").unwrap();
        base.set_export_names(&mut state.db, Some(vec!["library".into()]));
        let diagnostics = generate_diagnostics("typo\nlibrary(pkg)\nx == NA\n", &state);
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(
            diagnostics[0].severity,
            Some(lsp_types::DiagnosticSeverity::ERROR)
        );
        assert!(diagnostics[0].message.contains("Failed to parse"));
        assert!(diagnostics[0].message.contains("NAMESPACE"));
        assert_eq!(diagnostics[0].range.start, Position::new(1, 0));
        assert_eq!(diagnostics[0].range.end, Position::new(1, 12));
        assert_eq!(
            diagnostics[1].message,
            "Consider using `is.na()` to check `NA` values."
        );
    }

    /// Pad the body of `load()` past the default 32 KiB limit for one call.
    fn denying(call: &str) -> String {
        let padding = " ".repeat(33 * 1024);
        format!("load <- function(f) {{ source(f){padding} }}\n{call}\n")
    }

    fn buffer_url(name: &str) -> url::Url {
        url::Url::parse(&format!("file:///w/{name}")).unwrap()
    }

    /// The buffer is outside all workspace roots.
    fn open_buffer(state: &mut TestState, name: &str, text: &str) {
        let path = FilePath::from_url(&buffer_url(name));
        state.db.upsert_editor(path, text.to_string());
    }

    /// Use `code@line:column` with zero-based positions for string codes
    /// and the diagnostic message otherwise.
    fn buffer_reports(state: &TestState, name: &str) -> Vec<String> {
        let url = buffer_url(name);
        let uri: Uri = url.as_str().parse().unwrap();
        let file = state.db.file_by_path(&FilePath::from_url(&url)).unwrap();
        state
            .diagnose(file, &uri)
            .into_iter()
            .map(|diagnostic| match diagnostic.code {
                Some(lsp_types::NumberOrString::String(code)) => format!(
                    "{code}@{}:{}",
                    diagnostic.range.start.line, diagnostic.range.start.character
                ),
                _ => diagnostic.message,
            })
            .collect()
    }

    /// In both session modes, an unknown name could come from a missed
    /// import in `a.R`. Syntax errors and the `1 == NA` suggestion don't
    /// depend on name lookup, so Oak can still report them in either file.
    #[test]
    fn analysis_limit_withholds_unknown_names_across_the_workspace() {
        let library = TempDir::new().unwrap();
        let independent = "Consider using `is.na()` to check `NA` values.";
        let states = [
            TestState::default(),
            standalone_with_base(library.path(), &["source"]),
        ];
        for mut state in states {
            let a = format!("{}typo_a\n1 == NA\nx <- )\n", denying("load('x.R')"));
            open_buffer(&mut state, "a.R", &a);
            open_buffer(&mut state, "b.R", "typo_b\n1 == NA\n");
            assert_eq!(buffer_reports(&state, "a.R"), [
                "Syntax error",
                independent,
                "analysis-limit@1:0"
            ]);
            assert_eq!(buffer_reports(&state, "b.R"), [independent]);

            state.config.enable = false;
            assert_eq!(buffer_reports(&state, "a.R"), Vec::<String>::new());
            assert_eq!(buffer_reports(&state, "b.R"), Vec::<String>::new());
            state.config.enable = true;

            open_buffer(&mut state, "a.R", "x <- 1\n");
            assert_eq!(buffer_reports(&state, "b.R"), [
                "No symbol named 'typo_b' in scope.",
                independent
            ]);
        }
    }

    /// Only a load-time call to `f()` closes the cycle and suppresses the
    /// warning about `typo_other`. In standalone mode, the unresolved
    /// `source()` alone suppresses unknown-name warnings in `main.R`
    /// because it could supply the missing names.
    #[test]
    fn deferred_reload_keeps_unknown_names_until_it_runs() {
        let library = TempDir::new().unwrap();
        let unknown = |name: &str| format!("No symbol named '{name}' in scope.");
        // The mock session defines nothing, not even `source()`.
        let states = [
            (TestState::default(), vec![
                unknown("source"),
                unknown("typo_main"),
            ]),
            (standalone_with_base(library.path(), &["source"]), vec![]),
        ];
        for (mut state, main) in states {
            let inert = "f <- function() source('main.R')\ntypo_main\n";
            let other = [unknown("typo_other")];
            open_buffer(&mut state, "main.R", inert);
            open_buffer(&mut state, "other.R", "typo_other\n");
            assert_eq!(buffer_reports(&state, "main.R"), main);
            assert_eq!(buffer_reports(&state, "other.R"), other);

            open_buffer(&mut state, "main.R", &format!("{inert}f()\n"));
            assert_eq!(buffer_reports(&state, "main.R"), ["analysis-limit@0:0"]);
            assert_eq!(buffer_reports(&state, "other.R"), Vec::<String>::new());

            open_buffer(&mut state, "main.R", inert);
            assert_eq!(buffer_reports(&state, "main.R"), main);
            assert_eq!(buffer_reports(&state, "other.R"), other);
        }
    }

    /// R finds `x` in all three programs. In the last one, only the hook's
    /// `source('a.R')` defines it. The unresolved reload suppresses unknown-name
    /// warnings in `main.R` and its caller `driver.R`, but not in `free.R`.
    #[test]
    fn deferred_reload_reports_no_name_the_reload_may_bind() {
        let programs: [&[(&str, &str)]; 3] = [
            &[(
                "main.R",
                "if (exists('again')) x else local({ again <- TRUE; x <- 2; on.exit(source('main.R', local = TRUE)) })\n",
            )],
            &[
                (
                    "main.R",
                    "x\nsetHook('reload', function() { source('a.R'); source('main.R') })\n",
                ),
                ("a.R", "x <- 2\n"),
                ("driver.R", "x <- 1\nsource('main.R')\n"),
            ],
            &[
                (
                    "main.R",
                    "setHook('reload', function() { source('a.R'); source('main.R') })\n",
                ),
                ("a.R", "x <- 2\n"),
                (
                    "driver.R",
                    "source('main.R')\ngetHook('reload')[[1]]()\nx\n",
                ),
            ],
        ];
        let base = [
            "[[", "exists", "getHook", "local", "on.exit", "print", "setHook", "source",
        ];
        for program in programs {
            let library = TempDir::new().unwrap();
            let workspace = TempDir::new().unwrap();
            let mut state = standalone_with_base(library.path(), &base);
            for (name, text) in program.iter().chain(&[("free.R", "typo\n")]) {
                std::fs::write(workspace.path().join(name), text).unwrap();
            }
            set_workspace_paths(&mut state.db, &[workspace.path().to_owned()]);
            for (name, _) in program {
                let messages = diagnostic_messages(&state, &workspace.path().join(name));
                assert_eq!((program, name, messages), (program, name, vec![]));
            }
            assert_eq!(
                diagnostic_messages(&state, &workspace.path().join("free.R")),
                ["No symbol named 'typo' in scope."]
            );
        }
    }

    /// R finds `x` when the skipped reload supplies it, but with a session
    /// Oak reports it as unknown: that check uses the session's names and
    /// doesn't consider unresolved `source()` calls. The result is the same
    /// for a path no file matches.
    #[test]
    fn session_reports_a_name_only_an_unresolved_source_binds() {
        let base = ["exists", "on.exit", "source"];
        let unknown = vec!["No symbol named 'x' in scope.".to_string()];
        let rows = [
            ("source('main.R', local = TRUE)", vec![], unknown.clone()),
            ("source('nope.R', local = TRUE)", vec![], unknown.clone()),
            ("NULL", unknown.clone(), unknown),
        ];
        for (call, standalone, session) in rows {
            let library = TempDir::new().unwrap();
            let workspace = TempDir::new().unwrap();
            let path = workspace.path().join("main.R");
            let code = format!(
                "if (exists('again')) x else {{\n  f <- function() {{ again <- TRUE; x <- 2; on.exit({call}) }}\n  f()\n}}\n"
            );
            std::fs::write(&path, code).unwrap();
            let mut state = standalone_with_base(library.path(), &base);
            set_workspace_paths(&mut state.db, &[workspace.path().to_owned()]);
            assert_eq!(
                (call, diagnostic_messages(&state, &path)),
                (call, standalone)
            );

            state.session_scopes = vec![base.map(String::from).to_vec()];
            assert_eq!((call, diagnostic_messages(&state, &path)), (call, session));
        }
    }

    /// Without a reload, a literal path lets Oak trace `x` back to `driver.R`
    /// and warn only about `typo`. With `source(p, local = TRUE)`, Oak knows
    /// that `f()` sources `a.R` but can't tell which names are in scope.
    /// It withholds both warnings in `a.R` and in `inner.R`, which `a.R`
    /// sources, even when `a.R` exports nothing.
    #[test]
    fn a_file_a_helper_sources_privately_keeps_only_warnings_oak_can_check() {
        let base = ["exists", "source"];
        let typo = vec!["No symbol named 'typo' in scope.".to_string()];
        let load =
            |path: &str| format!("f <- function(p) source({path}, local = TRUE)\nf('a.R')\n");
        let reload = |path: &str| {
            format!(
                "reload <- function() source('main.R')\nif (exists('again')) {{\n{}}}\n",
                load(path)
            )
        };
        let plain = "x <- 2\nsource('main.R')\n";
        let again = "source('main.R')\nagain <- TRUE\nx <- 2\nreload()\n";
        let rows = [
            (load("'a.R'"), plain, typo.clone()),
            (load("p"), plain, vec![]),
            // A skipped reload suppresses both warnings even with a literal path.
            (reload("'a.R'"), again, vec![]),
            (reload("p"), again, vec![]),
        ];
        for (main, driver, expected) in rows {
            for exports in ["", "y <- 1\n"] {
                let library = TempDir::new().unwrap();
                let workspace = TempDir::new().unwrap();
                let mut state = standalone_with_base(library.path(), &base);
                let a = format!("x\ntypo\nsource('inner.R')\n{exports}");
                for (name, text) in [
                    ("main.R", main.as_str()),
                    ("driver.R", driver),
                    ("a.R", &a),
                    ("inner.R", "x\ntypo\n"),
                    ("other.R", "typo\n"),
                    ("importer.R", "source('other.R')\ntypo\n"),
                ] {
                    std::fs::write(workspace.path().join(name), text).unwrap();
                }
                set_workspace_paths(&mut state.db, &[workspace.path().to_owned()]);
                let messages =
                    |name: &str| diagnostic_messages(&state, &workspace.path().join(name));
                for (name, expected) in [
                    ("a.R", &expected),
                    ("inner.R", &expected),
                    ("other.R", &typo),
                    ("importer.R", &typo),
                ] {
                    assert_eq!((&main, name, &messages(name)), (&main, name, expected));
                }
            }
        }
    }

    /// Each file reports its own limit, but unknown-name warnings resume
    /// only after the last file clears its limit.
    #[test]
    fn analysis_limit_reports_each_denied_file_until_every_denial_clears() {
        let mut state = TestState::default();
        open_buffer(&mut state, "a.R", &denying("load('x.R')"));
        open_buffer(
            &mut state,
            "c.R",
            &format!("y <- 1\n{}", denying("load('z.R')")),
        );
        open_buffer(&mut state, "b.R", "typo_b\n");
        assert_eq!(buffer_reports(&state, "a.R"), ["analysis-limit@1:0"]);
        assert_eq!(buffer_reports(&state, "c.R"), ["analysis-limit@2:0"]);
        assert_eq!(buffer_reports(&state, "b.R"), Vec::<String>::new());

        open_buffer(&mut state, "a.R", "typo_a\n");
        assert_eq!(buffer_reports(&state, "a.R"), Vec::<String>::new());
        assert_eq!(buffer_reports(&state, "c.R"), ["analysis-limit@2:0"]);
        assert_eq!(buffer_reports(&state, "b.R"), Vec::<String>::new());

        open_buffer(&mut state, "c.R", "y <- 1\n");
        assert_eq!(buffer_reports(&state, "a.R"), [
            "No symbol named 'typo_a' in scope."
        ]);
        assert_eq!(buffer_reports(&state, "b.R"), [
            "No symbol named 'typo_b' in scope."
        ]);
    }

    /// A buffer outside the workspace root counts as a workspace file
    /// only while it's open.
    #[test]
    fn analysis_limit_in_an_orphan_buffer_withholds_until_closed() {
        let mut state = TestState::default();
        let workspace = TempDir::new().unwrap();
        let main = workspace.path().join("main.R");
        std::fs::write(&main, "typo\n").unwrap();
        set_workspace_paths(&mut state.db, &[workspace.path().to_owned()]);
        let typo = ["No symbol named 'typo' in scope."];
        assert_eq!(diagnostic_messages(&state, &main), typo);

        open_buffer(&mut state, "scratch.R", &denying("load('x.R')"));
        assert_eq!(diagnostic_messages(&state, &main), Vec::<String>::new());

        state
            .db
            .close_editor(&FilePath::from_url(&buffer_url("scratch.R")));
        assert_eq!(diagnostic_messages(&state, &main), typo);
    }

    /// A missing import in another file can't explain a parse error in
    /// the package's `NAMESPACE`.
    #[test]
    fn analysis_limit_keeps_namespace_errors() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &[]);
        std::fs::write(library.path().join("pkg/NAMESPACE"), "export(").unwrap();
        let mut state = standalone_with_base(library.path(), &["library"]);
        open_buffer(&mut state, "a.R", &denying("load('x.R')"));
        let diagnostics = generate_diagnostics("typo\nlibrary(pkg)\nx == NA\n", &state);
        let messages: Vec<&str> = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains("Failed to parse"));
        assert_eq!(diagnostics[0].range.start, Position::new(1, 0));
        assert_eq!(
            messages[1],
            "Consider using `is.na()` to check `NA` values."
        );
    }

    /// At the last occurrence of `name`, return whether lookup found
    /// evidence and how many definitions it resolved. A package export can
    /// count as evidence without a definition.
    fn resolver_at(state: &TestState, path: &Path, name: &str) -> (bool, usize) {
        let file_path = FilePath::from_path_buf(path.to_path_buf()).unwrap();
        let file = state.db.file_by_path(&file_path).unwrap();
        let offset = file.source_text(&state.db).rfind(name).unwrap();
        let offset = offset.try_into().unwrap();
        let visible = file.name_may_be_in_scope(&state.db, offset);
        let definitions = oak_ide::goto_definition(&state.db, file, offset);
        (visible, definitions.len())
    }

    #[test]
    fn standalone_unrelated_workspace_definition_is_not_visible() {
        let library = TempDir::new().unwrap();
        let mut state = standalone_with_base(library.path(), &["source"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        let analysis = root.join("analysis.R");
        std::fs::write(root.join("scratch.R"), "helper <- function() 1\n").unwrap();
        std::fs::write(&analysis, "helper()\n").unwrap();
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        assert_eq!(resolver_at(&state, &analysis, "helper"), (false, 0));
        assert_eq!(diagnostic_messages(&state, &analysis), [
            "No symbol named 'helper' in scope."
        ]);

        let path = FilePath::from_path_buf(analysis.clone()).unwrap();
        state
            .db
            .upsert_editor(path, "source('scratch.R')\nhelper()\n".into());
        assert_eq!(resolver_at(&state, &analysis, "helper"), (true, 1));
        assert!(diagnostic_messages(&state, &analysis).is_empty());
    }

    #[test]
    fn standalone_disputed_forwarded_attach_mask() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &["foo"]);
        let mut state = standalone_with_base(library.path(), &["source", "identity", "library"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        let main = root.join("main.R");
        std::fs::write(root.join("helpers.R"), "library(pkg)").unwrap();
        std::fs::write(
            &main,
            "foo()\nflag <- TRUE\nif (flag) source <- identity\nsource('helpers.R')\nfoo()\ntypo",
        )
        .unwrap();
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        assert_eq!(diagnostic_messages(&state, &main), [
            "No symbol named 'foo' in scope.", // only the use before source()
            "No symbol named 'typo' in scope."
        ]);
    }

    #[test]
    fn standalone_unfollowed_sources_close_the_gate() {
        let library = TempDir::new().unwrap();
        let mut state = standalone_with_base(library.path(), &["source", "file.path", "paste0"]);
        assert!(messages("source('nowhere.R')\ntypo", &state).is_empty());

        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        let main = root.join("main.R");
        let nested = root.join("nested.R");
        std::fs::write(root.join("utils.R"), "helper <- function() 1\n").unwrap();
        std::fs::write(&main, "source(file.path('.', 'utils.R'))\nhelper()\n").unwrap();
        std::fs::write(root.join("dynamic.R"), "source(paste0('utils', '.R'))\n").unwrap();
        std::fs::write(&nested, "source('dynamic.R')\nhelper()\ntypo\n").unwrap();
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        assert!(diagnostic_messages(&state, &main).is_empty());
        assert!(diagnostic_messages(&state, &nested).is_empty());

        let path = FilePath::from_path_buf(main.clone()).unwrap();
        state
            .db
            .upsert_editor(path, "source('utils.R')\nhelper()\ntypo\n".into());
        assert_eq!(diagnostic_messages(&state, &main), [
            "No symbol named 'typo' in scope."
        ]);
    }

    #[test]
    fn standalone_source_cycle_closes_the_gate() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &["attached"]);
        let mut state = standalone_with_base(library.path(), &["library", "source"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        let b = root.join("b.R");
        let c = root.join("c.R");
        std::fs::write(root.join("a.R"), "library(pkg)\nsource('b.R')\n").unwrap();
        std::fs::write(&b, "source('c.R')\nattached()\ntypo\n").unwrap();
        std::fs::write(&c, "source('a.R')\nattached()\ntypo\n").unwrap();
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        let rebuilt = ["Oak found a loading cycle and analyzed this file without imports, so it may have missed definitions.\nRename and diagnostics that depend on this analysis are disabled across the workspace."];
        assert_eq!(diagnostic_messages(&state, &b), rebuilt);
        assert_eq!(diagnostic_messages(&state, &c), rebuilt);
    }

    // `b.R` loads after `a.R`, so only `a.R`'s deferred context walks its
    // attaches, and the file `a.R` sources inherits that walk.
    #[test]
    fn standalone_later_collation_files_missing_depends_closes_the_gate() {
        let library = TempDir::new().unwrap();
        let lib = library.path();
        install_lme4_without_matrix(lib);
        let mut state = standalone_with_base(lib, &["library", "source"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        std::fs::write(root.join("DESCRIPTION"), "Package: localpkg\nVersion: 1\n").unwrap();
        std::fs::write(root.join("NAMESPACE"), "export(f)\n").unwrap();
        std::fs::create_dir(root.join("R")).unwrap();
        std::fs::create_dir(root.join("inst")).unwrap();
        let a = root.join("R/a.R");
        let helper = root.join("inst/h.R");
        std::fs::write(&a, "f <- function() typo\nsource('inst/h.R')\n").unwrap();
        std::fs::write(root.join("R/b.R"), "library(lme4)\n").unwrap();
        std::fs::write(&helper, "typo\n").unwrap();
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        assert!(diagnostic_messages(&state, &a).is_empty());
        assert!(diagnostic_messages(&state, &helper).is_empty());

        install_package(lib, "Matrix", &[]);
        state.db.set_library_paths(&[lib.to_owned()]);
        supply_base_names(&mut state, &["library", "source"]);
        assert_eq!(diagnostic_messages(&state, &a), [
            "No symbol named 'typo' in scope."
        ]);
        assert_eq!(diagnostic_messages(&state, &helper), [
            "No symbol named 'typo' in scope."
        ]);
    }

    // The gap is in `main.R`'s own attaches. The gate sees it only through
    // the band `build_inherited_layers()` walks for `helper.R`.
    #[test]
    fn standalone_sourcing_files_missing_depends_closes_the_gate() {
        let library = TempDir::new().unwrap();
        let lib = library.path();
        install_lme4_without_matrix(lib);
        let mut state = standalone_with_base(lib, &["library", "source"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        let helper = root.join("helper.R");
        std::fs::write(root.join("main.R"), "library(lme4)\nsource('helper.R')\n").unwrap();
        std::fs::write(&helper, "typo\n").unwrap();
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        assert!(diagnostic_messages(&state, &helper).is_empty());

        install_package(lib, "Matrix", &[]);
        state.db.set_library_paths(&[lib.to_owned()]);
        supply_base_names(&mut state, &["library", "source"]);
        assert_eq!(diagnostic_messages(&state, &helper), [
            "No symbol named 'typo' in scope."
        ]);
    }

    // `helper.R` sees `main.R`'s gap only through the band `setup.R` inherits
    // from `main.R`.
    #[test]
    fn standalone_grandparents_missing_depends_closes_the_gate() {
        let library = TempDir::new().unwrap();
        let lib = library.path();
        install_lme4_without_matrix(lib);
        let mut state = standalone_with_base(lib, &["library", "source"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        let helper = root.join("helper.R");
        std::fs::write(root.join("main.R"), "library(lme4)\nsource('setup.R')\n").unwrap();
        std::fs::write(root.join("setup.R"), "source('helper.R')\n").unwrap();
        std::fs::write(&helper, "typo\n").unwrap();
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        assert!(diagnostic_messages(&state, &helper).is_empty());

        install_package(lib, "Matrix", &[]);
        state.db.set_library_paths(&[lib.to_owned()]);
        supply_base_names(&mut state, &["library", "source"]);
        assert_eq!(diagnostic_messages(&state, &helper), [
            "No symbol named 'typo' in scope."
        ]);
    }

    fn install_lme4_without_matrix(lib: &Path) {
        install_package(lib, "lme4", &[]);
        std::fs::write(
            lib.join("lme4/DESCRIPTION"),
            "Package: lme4\nVersion: 1.0\nDepends: Matrix\n",
        )
        .unwrap();
    }

    #[test]
    fn standalone_require_guards_attach() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &["attached"]);
        let state = standalone_with_base(library.path(), &["require", "stop"]);
        for guard in ["if (!require(pkg)) stop()", "require(pkg) || stop()"] {
            let code = format!("{guard}\nattached()\ntypo");
            assert_eq!(messages(&code, &state), [
                "No symbol named 'typo' in scope."
            ]);
        }
    }

    // Bindings inside `local()` do not escape. A function body can see later
    // top-level definitions, and `assign()` can bind a literal name.
    #[test]
    fn standalone_local_scopes_follow_oak() {
        let library = TempDir::new().unwrap();
        let state = standalone_with_base(library.path(), &["local", "assign"]);
        let code =
            "local({ y <- 1 })\ny\nf <- function() g()\ng <- function() 1\nassign('z', 1)\nz";
        assert_eq!(messages(code, &state), ["No symbol named 'y' in scope."]);
    }

    #[test]
    fn standalone_package_code_sees_depends_like_the_resolver() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "dep", &["from_dep"]);
        let mut state = standalone_with_base(library.path(), &["mean"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        std::fs::write(root.join("NAMESPACE"), "").unwrap();
        std::fs::create_dir(root.join("R")).unwrap();
        let script = root.join("R/code.R");
        std::fs::write(&script, "f <- function() from_dep()\n").unwrap();
        for (depends, visible) in [("Depends: dep\n", true), ("", false)] {
            std::fs::write(
                root.join("DESCRIPTION"),
                format!("Package: localpkg\nVersion: 1\n{depends}"),
            )
            .unwrap();
            set_workspace_paths(&mut state.db, &[]);
            set_workspace_paths(&mut state.db, &[root.to_owned()]);
            assert_eq!(resolver_at(&state, &script, "from_dep"), (visible, 0));
            let expected: &[&str] = match visible {
                true => &[],
                false => &["No symbol named 'from_dep' in scope."],
            };
            assert_eq!(diagnostic_messages(&state, &script), expected);
        }
    }

    #[test]
    fn standalone_testthat_sees_default_search_path_like_the_resolver() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "stats", &["median"]);
        install_package(library.path(), "testthat", &[]);
        let mut state = standalone_with_base(library.path(), &["mean"]);
        let workspace = TempDir::new().unwrap();
        let root = workspace.path();
        std::fs::write(root.join("DESCRIPTION"), "Package: localpkg\nVersion: 1\n").unwrap();
        std::fs::write(root.join("NAMESPACE"), "").unwrap();
        std::fs::create_dir(root.join("R")).unwrap();
        std::fs::create_dir_all(root.join("tests/testthat")).unwrap();
        let script = root.join("R/code.R");
        let test = root.join("tests/testthat/test-code.R");
        std::fs::write(&script, "median(x)\n").unwrap();
        std::fs::write(&test, "median(x)\n").unwrap();
        set_workspace_paths(&mut state.db, &[root.to_owned()]);
        assert_eq!(resolver_at(&state, &test, "median"), (true, 0));
        assert!(diagnostic_messages(&state, &test).is_empty());
        assert_eq!(resolver_at(&state, &script, "median"), (false, 0));
        assert_eq!(diagnostic_messages(&state, &script), [
            "No symbol named 'median' in scope."
        ]);
    }

    #[test]
    fn test_library_static_exports() {
        // `mockpkg` exports `foo` and `bar`
        let library = TempDir::new().unwrap();
        install_package(library.path(), "mockpkg", &["foo", "bar"]);

        let mut db = OakDatabase::new();
        db.set_library_paths(&[library.path().to_path_buf()]);

        // Whereas `current_state()` returns a state with the base package
        // attached, this world state only contains `mockpkg` as an installed
        // package and `library()` on the search path.
        let mut state = TestState::with_db(db);
        state.session_scopes = vec![vec!["library".to_string()]];

        // Test that exported symbols are recognized
        let code = "
                library(mockpkg)
                foo()
                bar
            ";
        let diagnostics = generate_diagnostics(code, &state);

        assert_eq!(diagnostics.len(), 0);

        // Test that non-exported symbols still generate diagnostics
        let code = "
                library('mockpkg')
                undefined()
                also_undefined
            ";

        let diagnostics = generate_diagnostics(code, &state);
        assert_eq!(diagnostics.len(), 2);

        assert!(diagnostics
            .first()
            .unwrap()
            .message
            .contains("No symbol named 'undefined' in scope"));
        assert!(diagnostics
            .get(1)
            .unwrap()
            .message
            .contains("No symbol named 'also_undefined' in scope"));

        // Test duplicate call
        let code = "
                library(mockpkg)
                library(mockpkg)  # duplicate is fine
                foo()
                bar
            ";
        let diagnostics = generate_diagnostics(code, &state);
        assert_eq!(diagnostics.len(), 0);

        // If the library call includes the `character.only` argument, we bail
        let code = r#"
                library(mockpkg, character.only = TRUE)
                foo()
            "#;
        let diagnostics = generate_diagnostics(code, &state);
        assert_eq!(diagnostics.len(), 1);

        // Same if passed `FALSE`, we're not trying to be smart (yet)
        let code = r#"
                library(mockpkg, character.only = FALSE)
                foo()
            "#;
        let diagnostics = generate_diagnostics(code, &state);
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn test_library_static_exports_multiple_packages() {
        // pkg1 exports `foo` and `bar`, pkg2 exports `bar` and `baz`
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg1", &["foo", "bar"]);
        install_package(library.path(), "pkg2", &["bar", "baz"]);

        let mut db = OakDatabase::new();
        db.set_library_paths(&[library.path().to_path_buf()]);

        let mut state = TestState::with_db(db);
        state.session_scopes = vec![vec!["library".to_string()]];

        // Code with two library calls at different points
        let code = "
                    foo           # not in scope
                    bar           # not in scope
                    baz           # not in scope

                    library(pkg1)
                    foo           # in scope
                    bar           # in scope
                    baz           # not in scope

                    library(pkg2)
                    foo           # in scope
                    bar           # in scope
                    baz           # in scope
                ";
        let diagnostics = generate_diagnostics(code, &state);

        let messages: Vec<_> = diagnostics.iter().map(|d| d.message.clone()).collect();
        assert!(messages.iter().any(|m| m.contains("No symbol named 'foo'")));
        assert!(messages.iter().any(|m| m.contains("No symbol named 'bar'")));
        assert!(messages.iter().any(|m| m.contains("No symbol named 'baz'")));
        assert!(messages.iter().any(|m| m.contains("No symbol named 'baz'")));
        assert_eq!(messages.len(), 4);
    }

    #[test]
    fn test_library_static_exports_require() {
        // `pkg` exports `foo` and `bar`
        let library = TempDir::new().unwrap();
        install_package(library.path(), "pkg", &["foo", "bar"]);

        let mut db = OakDatabase::new();
        db.set_library_paths(&[library.path().to_path_buf()]);

        let mut state = TestState::with_db(db);
        state.session_scopes = vec![vec!["require".to_string()]];

        let code = "
                    foo()
                    require(pkg)
                    bar
                    foo()
                ";
        let diagnostics = generate_diagnostics(code, &state);
        assert!(diagnostics
            .iter()
            .any(|d| d.message.contains("No symbol named 'foo'")));
        assert_eq!(diagnostics.len(), 1);
    }

    fn open_notebook(db: &mut OakDatabase, name: &str, sources: &[&str]) -> Vec<(File, Uri)> {
        let cells: Vec<(File, Uri)> = sources
            .iter()
            .enumerate()
            .map(|(handle, contents)| {
                let url =
                    url::Url::parse(&format!("vscode-notebook-cell:/{name}.ipynb#W{handle}s"))
                        .unwrap();
                let file = File::new(
                    &*db,
                    FilePath::from_url(&url),
                    oak_db::FileRevision::zero(),
                    Some(contents.to_string()),
                    None,
                );
                (file, url.as_str().parse().unwrap())
            })
            .collect();
        let notebook = Notebook::new(
            &*db,
            FilePath::parse(&format!("file:///{name}.ipynb")).unwrap(),
            cells.iter().map(|(file, _)| *file).collect(),
        );
        let mut notebooks = db.open_notebooks().notebooks(&*db).clone();
        notebooks.push(notebook);
        db.open_notebooks().set_notebooks(db).to(notebooks);
        cells
    }

    #[test]
    fn test_notebook_cell_sees_only_certain_attaches_of_earlier_cells() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "mockpkg", &["foo"]);

        let mut db = OakDatabase::new();
        db.set_library_paths(&[library.path().to_path_buf()]);
        let certain = open_notebook(&mut db, "certain", &["library(mockpkg)\n", "foo()\n"]);
        let guarded = open_notebook(&mut db, "guarded", &[
            "if (flag) library(mockpkg)\n",
            "foo()\n",
        ]);

        let mut state = TestState::with_db(db);
        state.session_scopes = vec![vec!["library".to_string()]];

        let (cell, uri) = &certain[1];
        assert_eq!(state.diagnose(*cell, uri).len(), 0);

        // The guarded attach may not run, so `foo()` is unknown in the next cell.
        let (cell, uri) = &guarded[1];
        let diagnostics = state.diagnose(*cell, uri);
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("No symbol named 'foo'"));
    }

    #[test]
    fn test_namespace_library_package_not_flagged() {
        let library = TempDir::new().unwrap();
        install_package(library.path(), "mockpkg", &["foo"]);

        let mut db = OakDatabase::new();
        db.set_library_paths(&[library.path().to_path_buf()]);
        let state = TestState::with_db(db);

        let diagnostics = generate_diagnostics("mockpkg::foo", &state);
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn test_namespace_unknown_package_flagged() {
        let state = TestState::with_db(OakDatabase::new());

        for code in ["mockpkg::foo", "mockpkg:::foo"] {
            let diagnostics = generate_diagnostics(code, &state);
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(
                diagnostics[0].message,
                "Package 'mockpkg' is not installed."
            );
        }
    }

    #[test]
    fn test_namespace_workspace_package_not_flagged() {
        let workspace = TempDir::new().unwrap();
        std::fs::write(
            workspace.path().join("DESCRIPTION"),
            "Package: devpkg\nVersion: 1.0.0\n",
        )
        .unwrap();

        let mut state = TestState::with_db(OakDatabase::new());
        set_workspace_paths(&mut state.db, &[workspace.path().to_path_buf()]);

        let diagnostics = generate_diagnostics("devpkg::foo", &state);
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn test_penguins_symbol_no_diagnostic() {
        let library = oak_package_metadata::tests::temp_palmerpenguin();

        let mut db = OakDatabase::new();
        db.set_library_paths(&[library.path().to_path_buf()]);

        // Simulate a world state with the penguins package installed and
        // `library()` on the search path
        let mut state = TestState::with_db(db);
        state.session_scopes = vec![vec!["library".to_string()]];

        let code = r#"
                library(penguins)
                penguins
                path_to_file
                penguins_raw
            "#;
        let diagnostics = generate_diagnostics(code, &state);
        assert!(diagnostics.is_empty());

        let code = r#"
                penguins
                path_to_file
                penguins_raw
                library(penguins)
            "#;
        let diagnostics = generate_diagnostics(code, &state);
        assert_eq!(diagnostics.len(), 3);
    }

    #[test]
    fn test_no_diagnostics_for_library_files() {
        // Library files are foreign code the user can't fix, so we don't
        // diagnose them even though `undefined_symbol` is unresolved.
        let library = TempDir::new().unwrap();
        let pkg_dir = library.path().join("mockpkg");
        std::fs::create_dir_all(pkg_dir.join("R")).unwrap();
        std::fs::write(
            pkg_dir.join("DESCRIPTION"),
            "Package: mockpkg\nVersion: 1.0.0\n",
        )
        .unwrap();
        std::fs::write(pkg_dir.join("R").join("a.R"), "undefined_symbol\n").unwrap();
        oak_package_metadata::tests::mark_installed(&pkg_dir);

        let mut db = OakDatabase::new();
        db.set_library_paths(&[library.path().to_path_buf()]);

        let package = default_package(&db, "mockpkg").unwrap();
        // The scanner registers installed packages without reading their
        // sources; simulate the Oak cache's `set_package_sources` ingestion.
        db.set_package_sources(package, &pkg_dir.join("R"));
        let file = *package.files(&db).first().unwrap();

        let state = TestState::with_db(db);

        let url = url::Url::parse("file:///a.R").unwrap();
        let uri: Uri = url.as_str().parse().unwrap();
        let diagnostics = state.diagnose(file, &uri);
        assert!(diagnostics.is_empty());
    }

    /// The syntax error (`}`) remains when unresolved libraries suppress the
    /// out-of-scope diagnostic for `foo`.
    const SYNTAX_AND_SEMANTIC: &str = "foo\n1 }\n";

    /// [`OakDatabase::new()`] starts with the default environment resolved
    /// to an empty library list, so semantic checks run without starting R.
    fn full_diagnostics() -> Vec<lsp_types::Diagnostic> {
        generate_diagnostics(SYNTAX_AND_SEMANTIC, &TestState::default())
    }

    #[test]
    fn test_default_world_state_gives_full_diagnostics() {
        let diagnostics = full_diagnostics();
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].range.start, Position::new(1, 2));
        assert_eq!(diagnostics[1].message, "No symbol named 'foo' in scope.");
    }

    /// Before any session scopes arrive, names from `base` and undefined names
    /// alike go unflagged. Other semantic checks still run.
    #[test]
    fn test_empty_session_scopes_skip_unknown_symbol_check() {
        let state = TestState {
            session_scopes: Vec::new(),
            ..Default::default()
        };

        let messages: Vec<String> =
            generate_diagnostics("mean(1)\nundefined_thing\nNA == NA\n", &state)
                .into_iter()
                .map(|diagnostic| diagnostic.message)
                .collect();
        assert_eq!(messages, vec![
            "Consider using `is.na()` to check `NA` values.",
            "Consider using `is.na()` to check `NA` values.",
        ]);
    }

    #[test]
    fn test_session_scopes_flag_unknown_symbols() {
        let state = TestState {
            session_scopes: vec![vec!["mean".to_string()]],
            ..Default::default()
        };

        let messages: Vec<String> = generate_diagnostics("mean(1)\nundefined_thing\n", &state)
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect();
        assert_eq!(messages, vec![
            "No symbol named 'undefined_thing' in scope."
        ]);
    }

    #[test]
    fn test_unresolved_environment_gives_syntax_diagnostics_only() {
        let mut db = OakDatabase::new();
        db.mark_default_environment_unresolved();
        let state = TestState::with_db(db);

        let diagnostics = generate_diagnostics(SYNTAX_AND_SEMANTIC, &state);
        assert_eq!(diagnostics, full_diagnostics()[..1].to_vec());
    }

    /// `base::` has no error node, so the syntax pass alone doesn't report it.
    /// The unresolved environment still drops "Package 'base' is not installed".
    #[test]
    fn test_unresolved_environment_reports_missing_namespace_rhs() {
        let mut db = OakDatabase::new();
        db.mark_default_environment_unresolved();
        let state = TestState::with_db(db);

        let messages: Vec<String> = generate_diagnostics("f(base::)\nutils::\n", &state)
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect();
        assert_eq!(messages, vec![
            "Invalid namespace operator '::'. Missing a right hand side.",
            "Invalid namespace operator '::'. Missing a right hand side.",
        ]);
    }

    /// Without R, no startup file ran, so a workspace failure points to no
    /// startup file and gives the restart advice.
    #[test]
    fn test_missing_r_failure_gives_restart_advice_in_workspace() {
        let workspace = TempDir::new().unwrap();
        std::fs::write(workspace.path().join(".Rprofile"), "").unwrap();
        let script = workspace.path().join("a.R");
        std::fs::write(&script, SYNTAX_AND_SEMANTIC).unwrap();

        let mut db = OakDatabase::new();
        set_workspace_paths(&mut db, &[workspace.path().to_path_buf()]);
        db.reconcile_environments();

        let file_path = FilePath::from_path_buf(script.clone()).unwrap();
        let file = db.file_by_path(&file_path).unwrap();
        let environment = file.environment(&db);
        db.record_environment_failure(
            environment,
            EnvironmentFailure::new(EnvironmentFailureKind::NoRExecutable, "R is not installed"),
        );
        let state = TestState::with_db(db);

        let url = url::Url::from_file_path(&script).unwrap();
        let uri: Uri = url.as_str().parse().unwrap();
        let diagnostics = state.diagnose(file, &uri);
        assert_eq!(
            diagnostics[0].message,
            format!(
                "R startup failed in {dir}, so only syntax is checked.\n\
                 \n\
                 R is not installed\n\
                 \n\
                 {fixes}",
                fixes = default_fixes(),
                dir = shown(workspace.path()),
            )
        );
    }

    /// A timeout retains links to startup files and adds a hint about startup
    /// files that wait for input or network access.
    #[test]
    fn test_timeout_failure_gives_timeout_hint_in_workspace() {
        let workspace = TempDir::new().unwrap();
        let rprofile = workspace.path().join(".Rprofile");
        std::fs::write(&rprofile, "readline()\n").unwrap();
        let script = workspace.path().join("a.R");
        std::fs::write(&script, SYNTAX_AND_SEMANTIC).unwrap();

        let mut db = OakDatabase::new();
        set_workspace_paths(&mut db, &[workspace.path().to_path_buf()]);
        db.reconcile_environments();

        let file_path = FilePath::from_path_buf(script.clone()).unwrap();
        let file = db.file_by_path(&file_path).unwrap();
        let environment = file.environment(&db);
        db.record_environment_failure(
            environment,
            EnvironmentFailure::new(
                EnvironmentFailureKind::TimedOut,
                "can't run R at /usr/bin/R: R subprocess timed out after 30s",
            ),
        );
        let state = TestState::with_db(db);

        let url = url::Url::from_file_path(&script).unwrap();
        let uri: Uri = url.as_str().parse().unwrap();
        let diagnostics = state.diagnose(file, &uri);
        assert_eq!(
            diagnostics[0].message,
            format!(
                "R startup failed in {dir}, so only syntax is checked. See {rprofile}.\n\
                 \n\
                 can't run R at /usr/bin/R: R subprocess timed out after 30s\n\
                 \n\
                 A startup file that waits, for example on a prompt or the network, \
                 is a common cause of timeouts. {fixes}",
                fixes = workspace_fixes(),
                dir = shown(workspace.path()),
                rprofile = shown(&rprofile),
            )
        );
    }

    #[test]
    fn test_first_failure_gives_syntax_and_information_until_success() {
        let mut db = OakDatabase::new();
        db.mark_default_environment_unresolved();
        let default = db.default_environment();
        db.record_environment_failure(
            default,
            EnvironmentFailure::new(EnvironmentFailureKind::NoRExecutable, "R is not installed"),
        );
        let mut state = TestState::with_db(db);

        let diagnostics = generate_diagnostics(SYNTAX_AND_SEMANTIC, &state);
        let [failure, syntax] = diagnostics.as_slice() else {
            panic!("Expected two diagnostics, got {diagnostics:?}");
        };
        assert_eq!(
            failure.severity,
            Some(lsp_types::DiagnosticSeverity::INFORMATION)
        );
        assert_eq!(failure.range, lsp_types::Range::default());
        assert_eq!(
            failure.message,
            "R startup failed for the default environment (files outside workspace folders), \
             so only syntax is checked.\n\
             \n\
             R is not installed\n\
             \n\
             Fixes, such as installing R or editing ~/.Rprofile, take effect after you restart R."
        );
        assert_eq!(*syntax, full_diagnostics()[0]);

        state.db.resolve_environment(default, Vec::new(), None);
        let diagnostics = generate_diagnostics(SYNTAX_AND_SEMANTIC, &state);
        assert_eq!(diagnostics, full_diagnostics());
    }

    /// With R disabled and no resolved libraries, only syntax diagnostics are
    /// emitted.
    #[test]
    fn test_r_disabled_failure_gives_syntax_without_notice() {
        let mut db = OakDatabase::new();
        db.mark_default_environment_unresolved();
        let default = db.default_environment();
        db.record_environment_failure(
            default,
            EnvironmentFailure::new(EnvironmentFailureKind::RDisabled, "R is disabled"),
        );
        let state = TestState::with_db(db);

        let diagnostics = generate_diagnostics(SYNTAX_AND_SEMANTIC, &state);
        assert_eq!(diagnostics, vec![full_diagnostics()[0].clone()]);
    }

    #[test]
    fn test_failed_rerun_gives_full_diagnostics_and_warning_until_success() {
        let mut db = OakDatabase::new();
        let default = db.default_environment();
        db.record_environment_failure(
            default,
            EnvironmentFailure::new(
                EnvironmentFailureKind::Startup,
                "R exited with status 1:\nError: boom\nExecution halted",
            ),
        );
        let mut state = TestState::with_db(db);

        let diagnostics = generate_diagnostics(SYNTAX_AND_SEMANTIC, &state);
        let [failure, rest @ ..] = diagnostics.as_slice() else {
            panic!("Expected diagnostics");
        };
        assert_eq!(
            failure.severity,
            Some(lsp_types::DiagnosticSeverity::WARNING)
        );
        assert_eq!(failure.range, lsp_types::Range::default());
        assert_eq!(
            failure.message,
            "R startup failed for the default environment (files outside workspace folders), \
             so libraries come from the last successful startup.\n\
             \n\
             R exited with status 1:\n\
             Error: boom\n\
             Execution halted\n\
             \n\
             Fixes, such as installing R or editing ~/.Rprofile, take effect after you restart R."
        );
        assert_eq!(rest.to_vec(), full_diagnostics());

        state.db.resolve_environment(default, Vec::new(), None);
        let diagnostics = generate_diagnostics(SYNTAX_AND_SEMANTIC, &state);
        assert_eq!(diagnostics, full_diagnostics());
    }

    /// Creating or deleting startup files updates the hint without another
    /// environment resolution.
    #[test]
    fn test_workspace_failure_points_to_existing_startup_files() {
        let workspace = TempDir::new().unwrap();
        let rprofile = workspace.path().join(".Rprofile");
        let renviron = workspace.path().join(".Renviron");
        let script = workspace.path().join("a.R");
        std::fs::write(&rprofile, "stop('boom')\n").unwrap();
        std::fs::write(&script, SYNTAX_AND_SEMANTIC).unwrap();

        let mut db = OakDatabase::new();
        set_workspace_paths(&mut db, &[workspace.path().to_path_buf()]);
        db.reconcile_environments();

        let file_path = FilePath::from_path_buf(script.clone()).unwrap();
        let file = db.file_by_path(&file_path).unwrap();
        let environment = file.environment(&db);
        assert_ne!(environment, db.default_environment());
        db.record_environment_failure(
            environment,
            EnvironmentFailure::new(
                EnvironmentFailureKind::Startup,
                "R exited with status 1:\nError: boom\nExecution halted",
            ),
        );
        let state = TestState::with_db(db);

        let url = url::Url::from_file_path(&script).unwrap();
        let uri: Uri = url.as_str().parse().unwrap();
        let failure_message = |state: &TestState| {
            let diagnostics = state.diagnose(file, &uri);
            assert_eq!(diagnostics.len(), 2);
            diagnostics[0].message.clone()
        };
        let dir = shown(workspace.path());
        let message = |see: &str| {
            format!(
                "R startup failed in {dir}, so only syntax is checked.{see}\n\
                 \n\
                 R exited with status 1:\n\
                 Error: boom\n\
                 Execution halted\n\
                 \n\
                 Edits to .Rprofile or .Renviron in this directory are picked up automatically. \
                 Other fixes, such as installing R or renv, or editing ~/.Rprofile, take effect after you restart R."
            )
        };

        let rprofile_shown = shown(&rprofile);
        let renviron_shown = shown(&renviron);
        assert_eq!(
            failure_message(&state),
            message(&format!(" See {rprofile_shown}."))
        );

        std::fs::write(&renviron, "").unwrap();
        assert_eq!(
            failure_message(&state),
            message(&format!(" See {rprofile_shown} and {renviron_shown}."))
        );

        std::fs::remove_file(&rprofile).unwrap();
        std::fs::remove_file(&renviron).unwrap();
        assert_eq!(failure_message(&state), message(""));
    }

    /// Supply one library list per workspace environment, in merge order.
    /// Leave the default environment's libraries unchanged.
    fn resolve_workspace_environments(db: &mut OakDatabase, libraries: &[&[&Path]]) {
        db.reconcile_environments();
        let environments = db.workspace_environments().environments(db).clone();
        assert_eq!(environments.len(), libraries.len());
        for (environment, paths) in environments.into_iter().zip(libraries) {
            let paths = paths.iter().map(|path| path.to_path_buf()).collect();
            db.resolve_environment(environment, list_libraries(paths), None);
        }
    }

    fn diagnostic_messages(state: &TestState, path: &Path) -> Vec<String> {
        diagnostic_messages_with(state, path, false)
    }

    fn diagnostic_messages_with(state: &TestState, path: &Path, testthat: bool) -> Vec<String> {
        let file_path = FilePath::from_path_buf(path.to_path_buf()).unwrap();
        let file = state.db.file_by_path(&file_path).unwrap();
        let url = url::Url::from_file_path(path).unwrap();
        let uri: Uri = url.as_str().parse().unwrap();
        state
            .diagnose_with(file, &uri, testthat)
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect()
    }

    #[test]
    fn test_namespace_package_only_in_another_environment_flagged() {
        let workspace = TempDir::new().unwrap();
        let sub = workspace.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join(".Rprofile"), "").unwrap();
        let top_script = workspace.path().join("a.R");
        let sub_script = sub.join("b.R");
        std::fs::write(&top_script, "mockpkg::foo\n").unwrap();
        std::fs::write(&sub_script, "mockpkg::foo\n").unwrap();
        let sub_library = TempDir::new().unwrap();
        install_package(sub_library.path(), "mockpkg", &["foo"]);

        let mut db = OakDatabase::new();
        set_workspace_paths(&mut db, &[workspace.path().to_path_buf()]);
        resolve_workspace_environments(&mut db, &[&[], &[sub_library.path()]]);
        let state = TestState::with_db(db);

        assert_eq!(diagnostic_messages(&state, &top_script), vec![
            "Package 'mockpkg' is not installed."
        ]);
        assert_eq!(
            diagnostic_messages(&state, &sub_script),
            Vec::<String>::new()
        );
    }

    /// A nested `tests/` environment does not change where the enclosing
    /// package's `import()` directives resolve. Both the merged library list
    /// and the `tests/` environment find `tests_library` first. Only the
    /// package's environment finds the copy of `dep` with `package_fn()`.
    #[test]
    fn test_namespace_import_resolves_in_package_environment_from_nested_environment() {
        let workspace = TempDir::new().unwrap();
        let package = workspace.path().join("pkg");
        let tests = package.join("tests");
        let testthat = tests.join("testthat");
        std::fs::create_dir_all(&testthat).unwrap();
        std::fs::write(
            package.join("DESCRIPTION"),
            "Package: mypkg\nVersion: 1.0.0\n",
        )
        .unwrap();
        std::fs::write(package.join("NAMESPACE"), "import(dep)\n").unwrap();
        std::fs::write(package.join(".Rprofile"), "").unwrap();
        std::fs::write(tests.join(".Rprofile"), "").unwrap();
        let test_file = testthat.join("test-a.R");
        std::fs::write(&test_file, "package_fn()\ntests_fn()\n").unwrap();
        let package_library = TempDir::new().unwrap();
        install_package(package_library.path(), "dep", &["package_fn"]);
        install_package(package_library.path(), "base", &[]);
        install_package(package_library.path(), "testthat", &[]);
        let tests_library = TempDir::new().unwrap();
        install_package(tests_library.path(), "dep", &["tests_fn"]);

        let mut db = OakDatabase::new();
        set_workspace_paths(&mut db, &[workspace.path().to_path_buf()]);
        resolve_workspace_environments(&mut db, &[
            &[tests_library.path()],
            &[package_library.path()],
            &[tests_library.path()],
        ]);
        let base = db.workspace_environments().environments(&db)[1]
            .package_by_name(&db, "base")
            .unwrap();
        base.set_export_names(&mut db, Some(vec![]));
        let state = TestState::with_db(db);

        assert_eq!(diagnostic_messages(&state, &test_file), vec![
            "No symbol named 'tests_fn' in scope."
        ]);
        let mut standalone = state;
        standalone.session_scopes.clear();
        assert_eq!(diagnostic_messages(&standalone, &test_file), [
            "No symbol named 'tests_fn' in scope."
        ]);
    }

    /// A test file in a nested `tests/` environment sees the `testthat` copy
    /// from its package's environment, as Oak's testthat loader resolves it.
    /// Only the package environment's copy exports `expect_package()`.
    #[test]
    fn test_testthat_exports_resolve_in_package_environment_from_nested_environment() {
        let workspace = TempDir::new().unwrap();
        let package = workspace.path().join("pkg");
        let tests = package.join("tests");
        let testthat = tests.join("testthat");
        std::fs::create_dir_all(&testthat).unwrap();
        std::fs::write(
            package.join("DESCRIPTION"),
            "Package: mypkg\nVersion: 1.0.0\n",
        )
        .unwrap();
        std::fs::write(package.join("NAMESPACE"), "").unwrap();
        std::fs::write(package.join(".Rprofile"), "").unwrap();
        std::fs::write(tests.join(".Rprofile"), "").unwrap();
        let test_file = testthat.join("test-a.R");
        std::fs::write(&test_file, "expect_package()\nexpect_tests()\n").unwrap();
        let package_library = TempDir::new().unwrap();
        install_package(package_library.path(), "testthat", &["expect_package"]);
        let tests_library = TempDir::new().unwrap();
        install_package(tests_library.path(), "testthat", &["expect_tests"]);

        let mut db = OakDatabase::new();
        set_workspace_paths(&mut db, &[workspace.path().to_path_buf()]);
        resolve_workspace_environments(&mut db, &[
            &[tests_library.path()],
            &[package_library.path()],
            &[tests_library.path()],
        ]);
        let state = TestState::with_db(db);

        assert_eq!(diagnostic_messages_with(&state, &test_file, true), vec![
            "No symbol named 'expect_tests' in scope."
        ]);
    }
}
