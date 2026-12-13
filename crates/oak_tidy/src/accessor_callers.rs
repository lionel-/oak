use std::fs;
use std::path::Path;
use std::path::PathBuf;

use proc_macro2::Delimiter;
use proc_macro2::Spacing;
use proc_macro2::TokenStream;
use proc_macro2::TokenTree;
use syn::visit;
use syn::visit::Visit;
use syn::Attribute;
use syn::ExprMethodCall;
use syn::ExprPath;
use syn::ImplItemFn;
use syn::ItemFn;
use syn::ItemImpl;
use syn::ItemMod;
use syn::ItemTrait;
use syn::Macro;
use syn::TraitItemFn;
use syn::Type;
use walkdir::WalkDir;

use crate::salsa_inventory::has_cfg_test;
use crate::salsa_inventory::is_test_path;
use crate::salsa_inventory::normalize_tokens;

pub const ACCESSOR_CALLERS_CHECKLIST: &str = "\
Updating this snapshot means code outside `oak_db` gained or lost a call to a broad accessor such as `File::syntax_tree()`. For each new caller, check whether a narrow `oak_db` query answers its question instead. If none does, ask the human before accepting the snapshot.";

pub const INDEX_CALLERS_CHECKLIST: &str = "\
Updating this snapshot means code outside `oak_db` gained or lost a call to a per-scope or per-file view of the semantic index such as `Scope::use_def_map()`. These views serve the type layer in `oak_types`. For each new caller in another crate, check whether a narrow `oak_db` query answers its question instead. If none does, ask the human before accepting the snapshot.";

pub const EXPORTS_CALLERS_CHECKLIST: &str = "\
Updating this snapshot means non-test code gained or lost a call to `exports()`, which answers for the end of a file. For each new caller, check that its question is about the end of the file and not about a point in it.";

/// Configuration for an accessor-caller snapshot.
///
/// `syn` does not resolve types, so accessor names must be unique among the
/// scanned crates to avoid matching unrelated methods, or be told apart by
/// their argument count (see [`Accessor`]).
struct CallerReport {
    title: &'static str,
    accessors: &'static [Accessor],
    /// Excludes the owning crate's internal calls and dependencies with
    /// same-named methods. Those dependencies cannot call the accessors
    /// without creating a crate cycle. Matched against the first component
    /// of each scanned path.
    skipped_crates: &'static [&'static str],
}

/// An accessor matched by name. With `method_args`, a method call must also
/// pass that many arguments, which tells the accessor apart from a
/// same-named method that the scanned crates call on another type, such as
/// `Bindings::definitions()` against `Scope::definitions(db)`. Path calls,
/// function references and calls inside macros are matched by name only.
struct Accessor {
    name: &'static str,
    method_args: Option<usize>,
}

impl Accessor {
    const fn named(name: &'static str) -> Self {
        Self {
            name,
            method_args: None,
        }
    }

    const fn with_method_args(name: &'static str, method_args: usize) -> Self {
        Self {
            name,
            method_args: Some(method_args),
        }
    }

    /// `method_args` is `None` when the call's argument count is unknown.
    fn matches(&self, name: &str, method_args: Option<usize>) -> bool {
        self.name == name &&
            match (self.method_args, method_args) {
                (Some(expected), Some(actual)) => expected == actual,
                (None, _) | (_, None) => true,
            }
    }
}

const BROAD_ACCESSORS: CallerReport = CallerReport {
    title: "broad accessor callers",
    accessors: &[Accessor::named("syntax_tree")],
    skipped_crates: &["oak_db"],
};

// Exclude `oak_semantic` because its same-named methods, such as
// `SemanticIndex::use_def_map()`, cannot be calls into `oak_db`.
const INDEX_ACCESSORS: CallerReport = CallerReport {
    title: "semantic index callers",
    accessors: &[
        Accessor::named("analysis_range_at"),
        Accessor::named("analysis_scope_at"),
        Accessor::named("captured_holes"),
        Accessor::named("captured_regions"),
        Accessor::named("child_scopes"),
        Accessor::with_method_args("definitions", 1),
        Accessor::named("resolve_definition"),
        Accessor::named("scope_at"),
        Accessor::named("scopes"),
        Accessor::named("symbol_table"),
        Accessor::named("use_def_map"),
        Accessor::named("use_lookup"),
        Accessor::named("use_sites"),
    ],
    skipped_crates: &["oak_db", "oak_semantic"],
};

// The file query, its resolver wrapper and the semantic index method share
// this name. All three answer for the end of a file, so callers inside
// `oak_db` and `oak_semantic` are listed too.
const EXPORTS: CallerReport = CallerReport {
    title: "end-of-file exports callers",
    accessors: &[Accessor::named("exports")],
    skipped_crates: &[],
};

/// Returns a stable list of calls to broad `oak_db` accessors from the
/// non-test sources of the crates below `crates_dir`, one
/// `path: enclosing fn -> accessor` line per caller.
///
/// Excludes `oak_db` and test code, using the test exclusions of
/// `salsa_inventory()` and skipping `#[test]` items. New entries prompt review
/// of whether a narrow query would serve the caller. Tests inspecting trees
/// do not need that review.
pub fn accessor_callers(crates_dir: &Path) -> String {
    let files = read_sources(crates_dir, &crate_dirs_in(crates_dir));
    render_report(&files, &BROAD_ACCESSORS)
}

/// Returns a stable list of calls to `oak_db`'s per-scope views of the
/// semantic index, such as `Scope::use_def_map()`, in the format and with the
/// test exclusions of [`accessor_callers()`].
pub fn index_callers(crates_dir: &Path) -> String {
    let files = read_sources(crates_dir, &crate_dirs_in(crates_dir));
    render_report(&files, &INDEX_ACCESSORS)
}

/// Returns a stable list of calls to end-of-file `exports()` from the
/// non-test sources of every workspace crate, including `oak_db` and the Zed
/// extension, with paths relative to `workspace_root`.
pub fn exports_callers(workspace_root: &Path) -> String {
    let mut crate_dirs = crate_dirs_in(&workspace_root.join("crates"));
    crate_dirs.push(workspace_root.join("editors/zed"));
    let files = read_sources(workspace_root, &crate_dirs);
    render_report(&files, &EXPORTS)
}

fn crate_dirs_in(crates_dir: &Path) -> Vec<PathBuf> {
    let mut crate_dirs = match fs::read_dir(crates_dir) {
        Ok(entries) => entries
            .map(|entry| match entry {
                Ok(entry) => entry.path(),
                Err(err) => panic!("failed to read {}: {err}", crates_dir.display()),
            })
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>(),
        Err(err) => panic!("failed to read {}: {err}", crates_dir.display()),
    };
    crate_dirs.sort();
    crate_dirs
}

/// The `(path, source_text)` pairs of the Rust sources under each crate's
/// `src/` directory, with paths relative to `root`.
fn read_sources(root: &Path, crate_dirs: &[PathBuf]) -> Vec<(String, String)> {
    let mut files = Vec::new();

    for crate_dir in crate_dirs {
        let source_dir = crate_dir.join("src");
        if !source_dir.is_dir() {
            continue;
        }

        for entry in WalkDir::new(&source_dir).sort_by_file_name() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => panic!("failed to walk {}: {err}", source_dir.display()),
            };
            if !entry.file_type().is_file() {
                continue;
            }

            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }

            let rel_path = match path.strip_prefix(root) {
                Ok(rel_path) => rel_path,
                Err(_) => panic!("{} is not under {}", path.display(), root.display()),
            };
            let rel_path = match rel_path.to_str() {
                Some(rel_path) => rel_path.replace('\\', "/"),
                None => panic!("non-utf8 path: {}", path.display()),
            };

            let source = match fs::read_to_string(path) {
                Ok(source) => source,
                Err(err) => panic!("failed to read {}: {err}", path.display()),
            };

            files.push((rel_path, source));
        }
    }

    files
}

/// Renders the caller list from in-memory `(path, source_text)` pairs. Files
/// gated by an inner `#![cfg(test)]` count as test code.
fn render_report(files: &[(String, String)], report: &CallerReport) -> String {
    let mut entries = Vec::new();

    for (rel_path, source) in files {
        let path = Path::new(rel_path);
        let crate_name = path
            .components()
            .next()
            .and_then(|component| component.as_os_str().to_str());
        if crate_name.is_some_and(|crate_name| report.skipped_crates.contains(&crate_name)) {
            continue;
        }
        if is_test_path(path) {
            continue;
        }

        let file = match syn::parse_file(source) {
            Ok(file) => file,
            Err(err) => panic!("failed to parse {rel_path}: {err}"),
        };
        if has_cfg_test(&file.attrs) {
            continue;
        }

        let mut visitor = CallerVisitor::new(report.accessors);
        visitor.visit_file(&file);

        for (caller, accessor) in visitor.calls {
            entries.push(format!("{rel_path}: {caller} -> {accessor}"));
        }
    }

    entries.sort();
    entries.dedup();

    let mut lines = vec![format!("== {} ==", report.title)];
    lines.extend(entries);
    lines.join("\n")
}

/// Collects `(enclosing item path, accessor)` pairs. Paths include inline
/// modules, impl types, traits and function names. Closures retain the
/// enclosing path, while named nested functions add their own segment.
struct CallerVisitor {
    accessors: &'static [Accessor],
    scope: Vec<String>,
    calls: Vec<(String, &'static str)>,
}

impl CallerVisitor {
    fn new(accessors: &'static [Accessor]) -> Self {
        Self {
            accessors,
            scope: Vec::new(),
            calls: Vec::new(),
        }
    }

    /// `method_args` is the argument count of a method call, `None` for
    /// other calls and references.
    fn record(&mut self, name: &str, method_args: Option<usize>) {
        let Some(accessor) = self
            .accessors
            .iter()
            .find(|accessor| accessor.matches(name, method_args))
        else {
            return;
        };
        let caller = if self.scope.is_empty() {
            "<module>".to_string()
        } else {
            self.scope.join("::")
        };
        self.calls.push((caller, accessor.name));
    }

    fn in_scope(&mut self, name: String, walk: impl FnOnce(&mut Self)) {
        self.scope.push(name);
        walk(self);
        self.scope.pop();
    }
}

impl<'ast> Visit<'ast> for CallerVisitor {
    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        if is_test_item(&item.attrs) {
            return;
        }
        self.in_scope(item.ident.to_string(), |this| {
            visit::visit_item_mod(this, item)
        });
    }

    fn visit_item_impl(&mut self, item: &'ast ItemImpl) {
        if is_test_item(&item.attrs) {
            return;
        }
        self.in_scope(type_name(&item.self_ty), |this| {
            visit::visit_item_impl(this, item)
        });
    }

    fn visit_item_trait(&mut self, item: &'ast ItemTrait) {
        if is_test_item(&item.attrs) {
            return;
        }
        self.in_scope(item.ident.to_string(), |this| {
            visit::visit_item_trait(this, item)
        });
    }

    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        if is_test_item(&item.attrs) {
            return;
        }
        self.in_scope(item.sig.ident.to_string(), |this| {
            visit::visit_item_fn(this, item)
        });
    }

    fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
        if is_test_item(&item.attrs) {
            return;
        }
        self.in_scope(item.sig.ident.to_string(), |this| {
            visit::visit_impl_item_fn(this, item)
        });
    }

    fn visit_trait_item_fn(&mut self, item: &'ast TraitItemFn) {
        if is_test_item(&item.attrs) {
            return;
        }
        self.in_scope(item.sig.ident.to_string(), |this| {
            visit::visit_trait_item_fn(this, item)
        });
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        self.record(&call.method.to_string(), Some(call.args.len()));
        visit::visit_expr_method_call(self, call);
    }

    /// Covers path calls (`File::syntax_tree(file, db)`) and function
    /// references (`.map(File::syntax_tree)`), since a call's callee is an
    /// `ExprPath` too. A single-segment path is a local or a free function,
    /// not the method, so a variable named `syntax_tree` isn't listed.
    fn visit_expr_path(&mut self, expr: &'ast ExprPath) {
        if expr.qself.is_some() || expr.path.segments.len() > 1 {
            if let Some(segment) = expr.path.segments.last() {
                self.record(&segment.ident.to_string(), None);
            }
        }
        visit::visit_expr_path(self, expr);
    }

    /// `syn` doesn't parse macro arguments into expressions, so calls inside
    /// `format!()`, `assert_eq!()` and the like are found by scanning tokens.
    fn visit_macro(&mut self, mac: &'ast Macro) {
        for name in accessor_names_in_tokens(mac.tokens.clone()) {
            self.record(&name, None);
        }
        visit::visit_macro(self, mac);
    }
}

/// Exclude standalone `#[test]` functions as well as `#[cfg(test)]` items.
fn is_test_item(attrs: &[Attribute]) -> bool {
    has_cfg_test(attrs) || attrs.iter().any(|attr| attr.path().is_ident("test"))
}

/// Names the impl block by its type's last path segment, without generics,
/// so lifetime or parameter renames don't churn the list.
fn type_name(ty: &Type) -> String {
    if let Type::Path(type_path) = ty {
        if let Some(segment) = type_path.path.segments.last() {
            return segment.ident.to_string();
        }
    }
    normalize_tokens(ty)
}

/// Match method calls and qualified paths in macro tokens. Requiring `(` or
/// a turbofish after a method name excludes field accesses.
fn accessor_names_in_tokens(tokens: TokenStream) -> Vec<String> {
    let tokens = tokens.into_iter().collect::<Vec<_>>();
    let mut names = Vec::new();

    for (index, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Group(group) => names.extend(accessor_names_in_tokens(group.stream())),
            TokenTree::Ident(ident) => {
                let previous = index.checked_sub(1).and_then(|index| tokens.get(index));
                let next = tokens.get(index + 1);

                let after_dot =
                    matches!(previous, Some(TokenTree::Punct(punct)) if punct.as_char() == '.');
                let called = match next {
                    Some(TokenTree::Group(group)) => group.delimiter() == Delimiter::Parenthesis,
                    Some(TokenTree::Punct(punct)) => {
                        punct.as_char() == ':' && punct.spacing() == Spacing::Joint
                    },
                    _ => false,
                };
                let after_path_sep = index >= 2 &&
                    matches!(&tokens[index - 1], TokenTree::Punct(punct) if punct.as_char() == ':') &&
                    matches!(&tokens[index - 2], TokenTree::Punct(punct) if punct.as_char() == ':' && punct.spacing() == Spacing::Joint);

                if (after_dot && called) || after_path_sep {
                    names.push(ident.to_string());
                }
            },
            _ => {},
        }
    }

    names
}

#[cfg(test)]
mod tests;
