//! Checks which `legacy_ide` items `oak_lsp` names.
//!
//! `oak_lsp` may use `legacy_ide` APIs that hide tree-sitter types, but not
//! tree-sitter-facing items such as `DocumentContext`, `coordinates`, or
//! `FileLegacyExt::tree_sitter()`. The direct-dependency check in `crate_graph`
//! does not cover these. Type inference lets `oak_lsp` use tree-sitter values
//! without naming the crate.
//!
//! Every `legacy_ide` path that `oak_lsp` writes, in a `use` or anywhere else,
//! must be an allowed item or a path inside one (an enum variant or an
//! associated item). An allowlist rejects unlisted items rather than relying
//! on a list of known tree-sitter-facing items.
//!
//! The check rejects imports of the crate or of its modules (`use legacy_ide;`,
//! `use legacy_ide::{self as x}`, `use legacy_ide::symbols;`), any
//! `extern crate legacy_ide`, and glob imports from `legacy_ide`. Then every
//! local name bound to a `legacy_ide` path, renamed or not, binds an allowed
//! item, so paths written through local names need no alias resolution.
//!
//! This is a syntax check. It does not resolve types or follow method calls
//! on returned values. Review allowed APIs to ensure they do not expose
//! tree-sitter types through signatures, public fields, or associated items.

use std::fs;
use std::path::Path;

use proc_macro2::Delimiter;
use proc_macro2::Ident;
use proc_macro2::Spacing;
use proc_macro2::TokenStream;
use proc_macro2::TokenTree;
use syn::visit;
use syn::visit::Visit;
use syn::ItemExternCrate;
use syn::ItemUse;
use syn::Macro;
use syn::UseTree;
use walkdir::WalkDir;

const LEGACY_CRATE: &str = "legacy_ide";

/// Allowed APIs must hide tree-sitter types from callers. Associated items
/// and enum variants under an allowed path are accepted without separate
/// entries.
const ALLOWED_ITEMS: [&str; 14] = [
    "legacy_ide::code_action::code_actions",
    "legacy_ide::db::LegacyDb",
    "legacy_ide::diagnostics::DiagnosticsConfig",
    "legacy_ide::diagnostics::NO_R_EXECUTABLE",
    "legacy_ide::diagnostics::WORKSPACE_ENVIRONMENT_FIXES",
    "legacy_ide::diagnostics::generate_diagnostics",
    "legacy_ide::folding_range::folding_range",
    "legacy_ide::indent::IndentStyle",
    "legacy_ide::indent::IndentationConfig",
    "legacy_ide::indent::on_type_indent",
    "legacy_ide::indexer::warm",
    "legacy_ide::selection_range::selection_ranges",
    "legacy_ide::symbols::document_symbols",
    "legacy_ide::symbols::symbols",
];

#[test]
fn check_oak_lsp_legacy_ide_items() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../oak_lsp");
    let violations = violations(&crate_sources(&crate_dir));

    if !violations.is_empty() {
        panic!(
            "`oak_lsp` names `legacy_ide` paths outside the allowlist in `oak_tidy`'s `legacy_ide_items.rs`. \
             Import allowed items by their full path, not the crate or their modules, and without globs. \
             For a missing item, go through an entry point that takes LSP positions instead of tree-sitter types, \
             or add an item that exposes no tree-sitter types to the allowlist:\n\n{}",
            violations.join("\n")
        );
    }
}

/// Reads every Rust file of the crate, including tests and benches, as
/// `(path relative to the crate, source)` pairs.
fn crate_sources(crate_dir: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();

    let walk = WalkDir::new(crate_dir)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| entry.file_name() != "target");

    for entry in walk {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => panic!("failed to walk {}: {err}", crate_dir.display()),
        };
        let path = entry.path();
        if !entry.file_type().is_file() ||
            path.extension().and_then(|ext| ext.to_str()) != Some("rs")
        {
            continue;
        }

        let rel_path = match path.strip_prefix(crate_dir) {
            Ok(rel_path) => rel_path.to_string_lossy().replace('\\', "/"),
            Err(_) => panic!("{} is not under {}", path.display(), crate_dir.display()),
        };
        let source = match fs::read_to_string(path) {
            Ok(source) => source,
            Err(err) => panic!("failed to read {}: {err}", path.display()),
        };
        files.push((rel_path, source));
    }

    files
}

/// Returns one `path: description` line per rejected `legacy_ide` path,
/// glob import, or `extern crate legacy_ide`.
fn violations(files: &[(String, String)]) -> Vec<String> {
    let mut violations = Vec::new();

    for (rel_path, source) in files {
        let file = match syn::parse_file(source) {
            Ok(file) => file,
            Err(err) => panic!("failed to parse {rel_path}: {err}"),
        };

        let mut visitor = PathVisitor::default();
        visitor.visit_file(&file);

        violations.extend(
            visitor
                .violations
                .into_iter()
                .map(|violation| format!("{rel_path}: {violation}")),
        );
    }

    violations.sort();
    violations.dedup();
    violations
}

/// Accepts allowed items and paths inside them, such as enum variants.
fn is_allowed(path: &[String]) -> bool {
    ALLOWED_ITEMS.iter().any(|item| {
        let item: Vec<&str> = item.split("::").collect();
        path.len() >= item.len() && path.iter().zip(&item).all(|(a, b)| a == b)
    })
}

/// `r#legacy_ide` names the same crate as `legacy_ide`.
fn ident_name(ident: &Ident) -> String {
    let name = ident.to_string();
    match name.strip_prefix("r#") {
        Some(name) => name.to_string(),
        None => name,
    }
}

#[derive(Default)]
struct PathVisitor {
    violations: Vec<String>,
}

impl PathVisitor {
    /// Paths that don't start with `legacy_ide` are ignored. Paths that do are
    /// checked with or without a leading `::`: a local name `legacy_ide` that
    /// shadows the crate could at worst cause a false positive.
    fn check_path(&mut self, path: &[String]) {
        if path.first().map(String::as_str) == Some(LEGACY_CRATE) && !is_allowed(path) {
            self.violations.push(format!("`{}`", path.join("::")));
        }
    }

    fn check_use(&mut self, tree: &UseTree, prefix: &mut Vec<String>) {
        match tree {
            UseTree::Path(use_path) => {
                prefix.push(ident_name(&use_path.ident));
                self.check_use(&use_path.tree, prefix);
                prefix.pop();
            },
            UseTree::Group(use_group) => {
                for tree in &use_group.items {
                    self.check_use(tree, prefix);
                }
            },
            UseTree::Name(use_name) => {
                self.check_path(&use_leaf_path(prefix, &use_name.ident));
            },
            UseTree::Rename(use_rename) => {
                self.check_path(&use_leaf_path(prefix, &use_rename.ident));
            },
            UseTree::Glob(_) => {
                if prefix.first().map(String::as_str) == Some(LEGACY_CRATE) {
                    self.violations.push(format!(
                        "`use {}::*` (glob imports from `legacy_ide` can't be checked)",
                        prefix.join("::")
                    ));
                }
            },
        }
    }

    /// `syn` leaves macro arguments as tokens, so AST traversal alone misses
    /// `legacy_ide` paths inside macros such as `assert!()` or the body of a
    /// `macro_rules!`.
    fn check_tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();

        let mut index = 0;
        while index < tokens.len() {
            match &tokens[index] {
                TokenTree::Group(group) => {
                    self.check_tokens(group.stream());
                    index += 1;
                },
                TokenTree::Ident(_) => index = self.check_token_path(&tokens, index),
                TokenTree::Punct(_) | TokenTree::Literal(_) => index += 1,
            }
        }
    }

    /// Checks the path starting at `tokens[start]` and returns the index after
    /// it.
    ///
    /// A `legacy_ide` path followed by `::{...}` is a grouped import. Its
    /// prefix alone would read as a module path, so the whole tree is parsed
    /// as a `UseTree` and its leaves are checked instead.
    fn check_token_path(&mut self, tokens: &[TokenTree], start: usize) -> usize {
        let TokenTree::Ident(first) = &tokens[start] else {
            return start + 1;
        };
        let mut segments = vec![ident_name(first)];
        let mut index = start + 1;

        while is_path_sep(tokens, index) {
            match tokens.get(index + 2) {
                Some(TokenTree::Ident(next)) => {
                    segments.push(ident_name(next));
                    index += 3;
                },
                Some(TokenTree::Group(group))
                    if group.delimiter() == Delimiter::Brace && segments[0] == LEGACY_CRATE =>
                {
                    let end = index + 3;
                    let use_tokens: TokenStream = tokens[start..end].iter().cloned().collect();
                    match syn::parse2::<UseTree>(use_tokens) {
                        Ok(tree) => self.check_use(&tree, &mut Vec::new()),
                        Err(_) => self.violations.push(format!(
                            "`{}::{{...}}` in a macro (can't be checked)",
                            segments.join("::")
                        )),
                    }
                    return end;
                },
                _ => break,
            }
        }

        self.check_path(&segments);
        index
    }
}

/// `use foo::{self}` imports `foo` itself.
fn use_leaf_path(prefix: &[String], ident: &Ident) -> Vec<String> {
    let name = ident_name(ident);
    let mut path = prefix.to_vec();
    if name != "self" {
        path.push(name);
    }
    path
}

fn is_path_sep(tokens: &[TokenTree], index: usize) -> bool {
    matches!(
        (tokens.get(index), tokens.get(index + 1)),
        (Some(TokenTree::Punct(first)), Some(TokenTree::Punct(second)))
            if first.as_char() == ':' && first.spacing() == Spacing::Joint && second.as_char() == ':'
    )
}

impl<'ast> Visit<'ast> for PathVisitor {
    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        self.check_use(&item.tree, &mut Vec::new());
    }

    /// `extern crate legacy_ide` binds the crate as an item of the enclosing
    /// module, reachable through paths such as `crate::legacy_ide::...` that
    /// don't start with `legacy_ide`.
    fn visit_item_extern_crate(&mut self, item: &'ast ItemExternCrate) {
        if ident_name(&item.ident) == LEGACY_CRATE {
            self.violations
                .push("`extern crate legacy_ide` (binds the crate under other paths)".to_string());
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| ident_name(&segment.ident))
            .collect();
        self.check_path(&segments);
        visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        self.check_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

mod tests;
