use aether_parser::RParserOptions;
use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RArgument;
use aether_syntax::RCall;
use aether_syntax::RSyntaxKind::R_RAW_STRING_LITERAL;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::AstSeparatedList;
use biome_rowan::SyntaxResult;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RIdentifierExt;
use stdext::SortedVec;

/// Parsed NAMESPACE file
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Namespace {
    /// Names of objects exported with `export()`, and generics exported with
    /// `exportMethods()`. Class names from `exportClasses()` aren't bindings
    /// reachable through `pkg::`, so they're left out.
    pub exports: SortedVec<String>,
    /// Literal exports in conditional branches. They may be in scope, but
    /// are not definite exports for completion or resolution.
    pub possible_exports: SortedVec<String>,
    /// A directive or argument the parser skipped could name other exports.
    /// Patterns are tracked separately by [`Self::has_export_patterns()`].
    pub has_unparsed_exports: bool,
    /// Whether the file calls `exportPattern()` somewhere, including in a
    /// conditional branch or with an undecodable argument, while
    /// `export_patterns` is empty. When `export_patterns` is non-empty this
    /// is false even if other patterns were omitted, since
    /// [`Self::has_export_patterns()`] already holds.
    pub has_unexpanded_patterns: bool,
    /// Regular expressions from `exportPattern()`, in file order. Expanding
    /// them requires the package's own bindings, which are unavailable until
    /// its sources are indexed. Consumers compile the patterns.
    pub export_patterns: Vec<String>,
    /// Conditional imports are not part of the resolver's definite imports.
    pub has_conditional_imports: bool,
    /// Symbols imported with `importFrom()`, with their source package.
    pub imports: Vec<Import>,
    /// Names of packages bulk-imported with `import()`
    pub package_imports: Vec<String>,
}

/// A single `importFrom()` directive: one symbol imported from a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import {
    pub name: String,
    pub package: String,
}

impl Namespace {
    /// A conditional directive or an undecoded pattern still needs R to
    /// determine the installed exports.
    pub fn contains_export_pattern(contents: &str) -> bool {
        if !contents.contains("exportPattern") {
            return false;
        }
        let parsed = aether_parser::parse(contents, RParserOptions::default());
        if !parsed.diagnostics().is_empty() {
            return false;
        }
        Self::tree_contains_export_pattern(&parsed.tree())
    }

    fn tree_contains_export_pattern(root: &aether_syntax::RRoot) -> bool {
        let mut calls = root.syntax().descendants().filter_map(RCall::cast);
        calls.any(|call| {
            let Ok(AnyRExpression::RIdentifier(name)) = call.function() else {
                return false;
            };
            name.name_text() == "exportPattern" &&
                call.arguments().is_ok_and(|args| !args.items().is_empty())
        })
    }

    /// Parse a NAMESPACE file to extract exports and imports.
    pub fn parse(contents: &str) -> anyhow::Result<Self> {
        let parsed = aether_parser::parse(contents, RParserOptions::default());

        if let Some(diagnostic) = parsed.diagnostics().first() {
            return Err(anyhow::anyhow!(
                "Failed to parse NAMESPACE file: {message}",
                message = diagnostic.message
            ));
        }

        let root = parsed.tree();

        let mut exports = Vec::new();
        let mut possible_exports = Vec::new();
        let mut has_unparsed_exports = false;
        let mut has_conditional_imports = false;
        let mut export_patterns = Vec::new();
        let mut imports = Vec::new();
        let mut package_imports = Vec::new();

        for statement in root.statements().iter() {
            let Some(expression) = statement.expression() else {
                continue;
            };
            if matches!(expression, AnyRExpression::RIfStatement(_)) {
                collect_conditional_directives(
                    expression,
                    &mut possible_exports,
                    &mut has_conditional_imports,
                    &mut has_unparsed_exports,
                );
                continue;
            }
            let AnyRExpression::RCall(call) = expression else {
                has_unparsed_exports = true;
                continue;
            };
            let Ok(AnyRExpression::RIdentifier(fn_ident)) = call.function() else {
                has_unparsed_exports = true;
                continue;
            };
            let fn_name = fn_ident.name_text();
            let Ok(args) = call.arguments() else {
                has_unparsed_exports = true;
                continue;
            };

            // TODO: `import(foo, except = c(bar, baz))`
            //
            // Regarding `exportMethods`, see WRE: "Note that exporting methods on a
            // generic in the namespace will also export the generic"
            match fn_name.as_str() {
                "export" | "exportMethods" => {
                    has_unparsed_exports |=
                        !collect_arg_identifiers(args.items().iter(), &mut exports);
                },
                "exportPattern" => {
                    collect_patterns(args.items().iter(), &mut export_patterns);
                    has_unparsed_exports |= args.items().is_empty();
                },
                "importFrom" => {
                    collect_imports(args.items().iter(), &mut imports);
                },
                "import" => {
                    collect_arg_identifiers(args.items().iter(), &mut package_imports);
                },
                directive => has_unparsed_exports |= !non_export_directive(directive),
            }
        }

        // Take unique values of imports and exports. In the future we'll lint
        // this but for now just be defensive.
        let exports = SortedVec::from_vec(exports);
        imports.sort_by(|a, b| a.name.cmp(&b.name));
        imports.dedup_by(|a, b| a.name == b.name);
        package_imports.sort();
        package_imports.dedup();

        Ok(Namespace {
            imports,
            has_conditional_imports,
            has_unparsed_exports,
            exports,
            possible_exports: SortedVec::from_vec(possible_exports),
            has_unexpanded_patterns: export_patterns.is_empty() &&
                contents.contains("exportPattern") &&
                Self::tree_contains_export_pattern(&root),
            export_patterns,
            package_imports,
        })
    }

    /// Every possible export is in `exports` or `possible_exports`. A
    /// conditional directive need not run, but cannot export any other name.
    pub fn exports_complete(&self) -> bool {
        !self.has_unparsed_exports && !self.has_export_patterns()
    }

    pub fn has_export_patterns(&self) -> bool {
        self.has_unexpanded_patterns || !self.export_patterns.is_empty()
    }

    /// TODO: Take a `Library` and incorporate bulk imports
    pub(crate) fn _resolve_imports(&self) -> &Vec<Import> {
        &self.imports
    }
}

// `parseNamespaceFile()` handles these without exporting object names.
fn non_export_directive(name: &str) -> bool {
    matches!(
        name,
        "S3method" |
            "useDynLib" |
            "exportClass" |
            "exportClasses" |
            "exportClassPattern" |
            "importClassFrom" |
            "importClassesFrom" |
            "importMethodsFrom"
    )
}

fn collect_conditional_directives(
    expression: AnyRExpression,
    out: &mut Vec<String>,
    has_imports: &mut bool,
    unparsed: &mut bool,
) {
    match expression {
        AnyRExpression::RIfStatement(branch) => {
            if let Ok(then) = branch.consequence() {
                collect_conditional_directives(then, out, has_imports, unparsed);
            }
            if let Some(otherwise) = branch
                .else_clause()
                .and_then(|clause| clause.alternative().ok())
            {
                collect_conditional_directives(otherwise, out, has_imports, unparsed);
            }
        },
        AnyRExpression::RBracedStatements(block) => {
            for statement in block.statements().iter() {
                if let Some(expression) = statement.expression() {
                    collect_conditional_directives(expression, out, has_imports, unparsed);
                }
            }
        },
        AnyRExpression::RCall(call) => {
            let Ok(AnyRExpression::RIdentifier(function)) = call.function() else {
                *unparsed = true;
                return;
            };
            match function.name_text().as_str() {
                "import" | "importFrom" | "importMethodsFrom" | "importClassesFrom" => {
                    *has_imports = true
                },
                "export" | "exportMethods" => {
                    *unparsed |= !call
                        .arguments()
                        .is_ok_and(|args| collect_arg_identifiers(args.items().iter(), out));
                },
                "exportPattern" => *unparsed = true,
                directive => *unparsed |= !non_export_directive(directive),
            }
        },
        _ => *unparsed = true,
    }
}

/// Collect `importFrom(pkg, a, b, c)` into `Import` entries. The first
/// argument is the package name, the rest are imported symbols.
fn collect_imports(args: impl Iterator<Item = SyntaxResult<RArgument>>, out: &mut Vec<Import>) {
    let mut args = args;
    let Some(Ok(first_arg)) = args.next() else {
        return;
    };
    let Some(pkg_name) = first_arg.value().as_ref().and_then(directive_name) else {
        return;
    };

    for item in args {
        let Ok(arg) = item else { continue };
        let Some(name) = arg.value().as_ref().and_then(directive_name) else {
            continue;
        };
        out.push(Import {
            name,
            package: pkg_name.clone(),
        });
    }
}

/// Keep the names we can read and report whether we decoded every argument.
fn collect_arg_identifiers(
    args: impl Iterator<Item = SyntaxResult<RArgument>>,
    out: &mut Vec<String>,
) -> bool {
    let mut complete = true;
    for item in args {
        let Ok(arg) = item else {
            complete = false;
            continue;
        };
        let Some(name) = arg.value().as_ref().and_then(directive_name) else {
            complete = false;
            continue;
        };
        // R keeps argument tags and decodes escapes in quoted names.
        complete &= arg.name_clause().is_none() && !name.contains('\\') && !name.is_empty();
        out.push(name);
    }
    complete
}

/// Collect `exportPattern()` arguments, decoding the string escapes a regex
/// needs (`"^[^\\.]"` is the regex `^[^\.]`). Raw strings have no escapes, so
/// `r"(^[^\.])"` is taken verbatim.
fn collect_patterns(args: impl Iterator<Item = SyntaxResult<RArgument>>, out: &mut Vec<String>) {
    for item in args {
        let Ok(arg) = item else { continue };
        let Some(value) = arg.value() else { continue };
        let pattern = match &value {
            AnyRExpression::RIdentifier(ident) => ident.name_text(),
            AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => {
                let (Ok(token), Ok(text)) = (string.value(), string.inner_string_text()) else {
                    continue;
                };
                if token.kind() == R_RAW_STRING_LITERAL {
                    out.push(text.to_string());
                    continue;
                }
                let Some(pattern) = decode_pattern(text.text()) else {
                    log::warn!("Skipping `exportPattern()` with unsupported escape: {text}");
                    continue;
                };
                pattern
            },
            _ => continue,
        };
        out.push(pattern);
    }
}

/// Decode `\\` and escaped quotes. Return `None` for any other escape.
fn decode_pattern(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            escaped @ ('\\' | '"' | '\'') => out.push(escaped),
            _ => return None,
        }
    }
    Some(out)
}

fn directive_name(value: &AnyRExpression) -> Option<String> {
    match value {
        AnyRExpression::RIdentifier(ident) => Some(ident.name_text()),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => {
            Some(string.inner_string_text().ok()?.to_string())
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_exports_include_possible_names_without_making_them_definite() {
        let parsed = Namespace::parse(
            r#"
            S3method(print, obj)
            export(new_class, "method<-")
            if (version) { export(`@`); exportMethods(f) } else export(g)
            if (other) S3method(base::`@`, obj)
            importFrom(utils, head)
            useDynLib(S7, .registration = TRUE)
        "#,
        )
        .unwrap();
        assert!(parsed.exports_complete());
        assert_eq!(parsed.exports.to_vec(), ["method<-", "new_class"]);
        assert_eq!(parsed.possible_exports.to_vec(), ["@", "f", "g"]);
        assert!(Namespace::parse("").unwrap().exports_complete());
    }

    #[test]
    fn incomplete_exports_cannot_exclude_omitted_names() {
        for input in [
            "exportPattern('.')",
            "if (cond) exportPattern('.')",
            "exportPattern()",
            "{ export(f) }",
            "x <- export(f)",
            "x = export(f)",
            "other(export(f))",
            "if (cond) { x <- export(f) }",
            "export(a, c(b, c))",
            "exportMethods(a, 2)",
            "if (cond) exportMethods(c(b, c))",
            r#"export("\x66")"#,
            "export(alias = f)",
        ] {
            assert!(!Namespace::parse(input).unwrap().exports_complete());
        }
    }

    #[test]
    fn parses_exports() {
        let ns = r#"
            export(foo)
            export(bar)
            exports(baz) # typo
        "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.exports.to_vec(), vec!["bar", "foo"]);
        assert!(parsed.imports.is_empty());
    }

    #[test]
    fn parses_importfrom() {
        let ns = r#"
            importFrom(stats, median)
            importFrom(utils, head)
            importsFrom(utils, tail) # typo
        "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.imports, vec![
            Import {
                name: "head".to_string(),
                package: "utils".to_string()
            },
            Import {
                name: "median".to_string(),
                package: "stats".to_string()
            },
        ]);
        assert!(parsed.exports.is_empty());
    }

    #[test]
    fn parses_mixed_namespace_with_duplicates() {
        let ns = r#"
            export(foo)
            importFrom(stats, median)
            export(bar)
            importFrom(utils, head)
            importFrom(utils, median)
        "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.exports.to_vec(), vec!["bar", "foo"]);
        assert_eq!(parsed.imports, vec![
            Import {
                name: "head".to_string(),
                package: "utils".to_string()
            },
            Import {
                name: "median".to_string(),
                package: "stats".to_string()
            },
        ]);
    }

    #[test]
    fn parses_bulk_imports() {
        let ns = r#"
                import(rlang)
                import(utils)
                export(foo)
                import(utils)
                importFrom(stats, median)
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.package_imports, vec!["rlang", "utils"]);
        assert_eq!(parsed.exports.to_vec(), vec!["foo"]);
        assert_eq!(parsed.imports, vec![Import {
            name: "median".to_string(),
            package: "stats".to_string()
        }]);
    }

    #[test]
    fn parses_multiple_args() {
        let ns = r#"
                import(foo, bar)
                export(baz, qux)
                importFrom(pkg, a, b, c)
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.imports, vec![
            Import {
                name: "a".to_string(),
                package: "pkg".to_string()
            },
            Import {
                name: "b".to_string(),
                package: "pkg".to_string()
            },
            Import {
                name: "c".to_string(),
                package: "pkg".to_string()
            },
        ]);
        assert_eq!(parsed.package_imports, vec!["bar", "foo"]);
        assert_eq!(parsed.exports.to_vec(), vec!["baz", "qux"]);
    }

    #[test]
    fn parses_s4_exports() {
        let ns = r#"
                exportClasses(foo)
                exportClasses(bar, baz)
                exportMethods(qux)
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.exports.to_vec(), vec!["qux"]);
    }

    #[test]
    fn conditional_names_are_possible_not_definite_exports() {
        let ns = "if (export(predicate)) { if (x) export(a) else exportMethods('b') } else { export(c); unrelated(export(argument)) }";
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.possible_exports.to_vec(), ["a", "b", "c"]);
        assert!(parsed.exports.is_empty());
        assert!(!Namespace::contains_export_pattern(ns));
    }

    #[test]
    fn parses_quoted_exports() {
        let ns = r#"
                export("foo", "bar")
                exportClasses("baz")
                exportMethods("qux")
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.exports.to_vec(), vec!["bar", "foo", "qux"]);
    }

    #[test]
    fn parses_export_patterns() {
        let ns = r#"
                exportPattern("^[^\\.]")
                export(foo)
                exportPattern("^as_", 'quote\'d', "\"x\"")
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.export_patterns, vec![
            r"^[^\.]", "^as_", "quote'd", r#""x""#
        ]);
        assert_eq!(parsed.exports.to_vec(), vec!["foo"]);
    }

    #[test]
    fn parses_raw_string_export_patterns_verbatim() {
        let ns = r#"
                exportPattern(r"(^[^\.])", r"-[\\x]-")
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.export_patterns, vec![r"^[^\.]", r"\\x"]);

        let quoted = Namespace::parse(r#"exportPattern("^[^\\.]")"#).unwrap();
        assert_eq!(quoted.export_patterns[0], parsed.export_patterns[0]);
    }

    #[test]
    fn skips_export_pattern_with_unsupported_escape() {
        let ns = r#"
                exportPattern("^\\.x", "\t", "^y")
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.export_patterns, vec![r"^\.x", "^y"]);
    }

    #[test]
    fn parses_exports_mixing_quoted_and_unquoted() {
        let ns = r#"
                export("toTitleCase", langElts, 'file_ext')
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.exports.to_vec(), vec![
            "file_ext",
            "langElts",
            "toTitleCase"
        ]);
    }

    #[test]
    fn parses_non_syntactic_exports() {
        let ns = r#"
                export("%>%")
                export("[.myclass", "+.money")
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.exports.to_vec(), vec!["%>%", "+.money", "[.myclass"]);
    }

    #[test]
    fn parses_quoted_importfrom() {
        let ns = r#"
                importFrom("stats", "median", head)
                importFrom(utils, "tail")
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.imports, vec![
            Import {
                name: "head".to_string(),
                package: "stats".to_string()
            },
            Import {
                name: "median".to_string(),
                package: "stats".to_string()
            },
            Import {
                name: "tail".to_string(),
                package: "utils".to_string()
            },
        ]);
    }

    #[test]
    fn parses_quoted_bulk_imports() {
        let ns = r#"
                import("rlang")
                import(cli, "utils")
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.package_imports, vec!["cli", "rlang", "utils"]);
    }

    #[test]
    fn parses_directive_ignoring_non_name_arguments() {
        let ns = r#"
                import(rlang, except = c(abort))
                export(foo, 42)
            "#;
        let parsed = Namespace::parse(ns).unwrap();
        assert_eq!(parsed.package_imports, vec!["rlang"]);
        assert_eq!(parsed.exports.to_vec(), vec!["foo"]);
    }
}
