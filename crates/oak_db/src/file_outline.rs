use aether_syntax::AnyRArgumentName;
use aether_syntax::AnyRExpression;
use aether_syntax::AnyRStatement;
use aether_syntax::AnyRValue;
use aether_syntax::RArgument;
use aether_syntax::RBinaryExpression;
use aether_syntax::RBracedStatements;
use aether_syntax::RCall;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RLanguage;
use aether_syntax::RRoot;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::AstPtr;
use biome_rowan::AstSeparatedList;
use biome_rowan::SyntaxNodePtr;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::identifier::sym_quote_invalid;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_index::semantic_index::DefinitionKind;
use oak_index::semantic_index::SemanticIndex;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::file_sections::list_entries;
use crate::file_sections::trivia_headings;
use crate::file_sections::SectionHeading;
use crate::Db;
use crate::File;

/// One entry of [`File::outline()`].
///
/// Contains no syntax nodes, so it remains usable after the file's parse tree
/// is evicted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineSymbol {
    /// The name to display. A bound name is backticked when
    /// `sym_quote_invalid()` considers it non-syntactic (`"my fun" <- ...`
    /// shows `` `my fun` ``).
    /// A complex assignment target such as `x$y` shows its source text.
    /// Section titles and `test_that()` descriptions are text, shown as
    /// written.
    pub name: String,
    pub kind: OutlineSymbolKind,
    /// `function(a, b)` for a function, `function()` for a method.
    pub detail: Option<String>,
    /// The assignment or call, or a section's heading and following lines.
    /// A section ends before the next heading of equal or higher level in
    /// the same syntactic list, or before the list's last line. If the list
    /// ends on the heading's line, the range extends to the end of the list.
    pub range: TextRange,
    /// The name within `range`, covering the assignment target, the name
    /// argument of `assign()`, the method's argument name, the `test_that()`
    /// description string, or the section's heading comment.
    pub name_range: TextRange,
    /// The index of the enclosing entry in the outline. A parent always
    /// precedes its children.
    pub parent: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineSymbolKind {
    /// A function literal bound by an assignment or `assign()`.
    Function,
    /// Any other value bound by an assignment or `assign()`.
    ///
    /// `in_block` is `true` for a binding inside a call or function body.
    /// When `oak.symbols.includeAssignmentsInBlocks` is off, consumers omit
    /// these entries and move their children to the nearest retained ancestor.
    Variable { in_block: bool },
    /// A named argument whose value is a function literal, such as an R6
    /// method in `public = list(foo = function() ...)`.
    Method,
    /// A `test_that()` call with a literal description.
    Test,
    /// A comment heading such as `# Section ----`.
    Section,
}

#[salsa::tracked]
impl File {
    /// Definitions, methods, `test_that()` blocks and comment sections in
    /// source order, with parent indices rather than nested entries.
    ///
    /// Scans syntactic lists (the program, `{}` blocks, call arguments and
    /// function parameters) for headings on their own lines. Headings nest
    /// by `#` count within their own list. Function bindings are listed
    /// regardless of location. Other bindings are flagged with `in_block`
    /// in [`OutlineSymbolKind::Variable`] when inside a call or function
    /// body, so consumers can filter them. Braces, `if` and loops alone do
    /// not make a binding an in-block binding.
    ///
    /// Depends on this file's parse tree, source text and semantic index, not
    /// on display options. The semantic index supplies effect-based bindings
    /// such as `assign("x", 1)` and their names.
    #[salsa::tracked(returns(ref))]
    pub fn outline(self, db: &dyn Db) -> Vec<OutlineSymbol> {
        let root = self.parse(db).tree();
        let text = self.source_text(db);
        let (assign_sites, binding_values) = assign_sites(self.semantic_index(db));

        let mut collector = Collector {
            text,
            root: root.syntax().clone(),
            assign_sites,
            binding_values,
            symbols: Vec::new(),
        };
        collector.program(&root);
        collector.symbols
    }
}

/// An effect-based binding, from a [`DefinitionKind::Assign`] definition.
struct AssignSite {
    name: String,
    name_range: TextRange,
    value: Option<AstPtr<AnyRExpression>>,
}

/// The effect-based bindings of a file, keyed by the call or operator node
/// that creates them, and the set of their value nodes.
///
/// When `Collector::argument()` finds a value in the set, it belongs to
/// the call being walked. The assign handler takes the value from a
/// supplied argument. A native pipe can supply it from outside the call,
/// but the outline collector doesn't descend into either operand of `|>`.
fn assign_sites(
    index: &SemanticIndex,
) -> (
    FxHashMap<SyntaxNodePtr<RLanguage>, AssignSite>,
    FxHashSet<SyntaxNodePtr<RLanguage>>,
) {
    let mut sites = FxHashMap::default();

    for scope_id in index.scope_ids() {
        let symbols = index.symbols(scope_id);
        for (_, definition) in index.definitions(scope_id).iter() {
            let DefinitionKind::Assign { node, value, .. } = definition.kind() else {
                continue;
            };
            // Each site is assumed to bind one name. Effect handlers return a
            // `Vec<AssignBinding>`, but the production handlers return one
            // binding. Later bindings of the same node are ignored.
            sites
                .entry(node.syntax_node_ptr())
                .or_insert_with(|| AssignSite {
                    name: symbols.symbol(definition.symbol()).name().to_string(),
                    name_range: definition.range(),
                    value: value.clone(),
                });
        }
    }

    // Built from the retained sites, so the value of an ignored later binding
    // of the same node is not in the set.
    let values = sites
        .values()
        .filter_map(|site| site.value.as_ref().map(AstPtr::syntax_node_ptr))
        .collect();

    (sites, values)
}

/// Calls and function definitions turn `top_level` off for their contents.
/// Braces, `if`, loops and assigned values preserve it.
#[derive(Clone, Copy)]
struct Context {
    parent: Option<usize>,
    top_level: bool,
}

impl Context {
    fn nested(self, parent: usize) -> Self {
        Self {
            parent: Some(parent),
            ..self
        }
    }

    fn not_top_level(self) -> Self {
        Self {
            top_level: false,
            ..self
        }
    }
}

#[derive(Clone, Copy)]
enum ListKind {
    Statements,
    Arguments,
    /// Only headings count in function parameters. Default values are not
    /// walked.
    Parameters,
}

struct Collector<'a> {
    text: &'a str,
    root: RSyntaxNode,
    assign_sites: FxHashMap<SyntaxNodePtr<RLanguage>, AssignSite>,
    /// Value nodes of `assign_sites`, such as `function() 1` in
    /// `assign("f", value = function() 1)`.
    binding_values: FxHashSet<SyntaxNodePtr<RLanguage>>,
    symbols: Vec<OutlineSymbol>,
}

impl Collector<'_> {
    fn program(&mut self, root: &RRoot) {
        let ctx = Context {
            parent: None,
            top_level: true,
        };

        // A comment on the first line after a byte order mark is the mark's
        // trailing trivia.
        let after_bom = root
            .bom_token()
            .map(|bom| trivia_headings(bom.trailing_trivia().pieces()))
            .unwrap_or_default();

        let end = root.syntax().text_range_with_trivia().end();

        self.list(
            root.statements().syntax(),
            after_bom,
            root.eof_token().ok(),
            end,
            ListKind::Statements,
            ctx,
        );
    }

    /// A heading closes open sections in this list with at least as many
    /// leading `#`s. It never closes sections in an enclosing list, so the
    /// outline keeps the syntax tree's nesting. A section closed by a heading
    /// ends at the end of the line before the heading. A section still open
    /// at the end of the list ends at the end of the line before the list's
    /// last line, or at `end` when the list ends on the heading's line. It
    /// always extends to the end of the list's last element, which can share
    /// that last line with the closing token (`x <- 1 }`, or a file without a
    /// final newline). Clients find the symbol under the cursor by `range`, so
    /// a section must contain all of its children.
    fn list(
        &mut self,
        list: &RSyntaxNode,
        leading: Vec<SectionHeading>,
        closing: Option<RSyntaxToken>,
        end: TextSize,
        kind: ListKind,
        ctx: Context,
    ) {
        // Open sections as `(entry index, level)`, innermost last.
        let mut open: Vec<(usize, usize)> = Vec::new();

        self.headings(leading, &mut open, ctx);

        for (token, element) in list_entries(list) {
            let headings = trivia_headings(token.leading_trivia().pieces());
            self.headings(headings, &mut open, ctx);

            let Some(element) = element else {
                continue;
            };
            let ctx = Context {
                parent: open.last().map(|(index, _)| *index).or(ctx.parent),
                ..ctx
            };
            match kind {
                ListKind::Statements => self.statement(&element, ctx),
                ListKind::Arguments => self.argument(&element, ctx),
                ListKind::Parameters => {},
            }
        }

        if let Some(closing) = closing {
            let headings = trivia_headings(closing.leading_trivia().pieces());
            self.headings(headings, &mut open, ctx);
        }

        let last_element_end = list.text_trimmed_range().end();
        for (index, _) in open.into_iter().rev() {
            let start = self.symbols[index].range.start();
            let end = if self.text[usize::from(start)..usize::from(end)].contains('\n') {
                end_of_previous_line(self.text, end)
            } else {
                end
            };
            self.close_section(index, end.max(last_element_end));
        }
    }

    fn headings(
        &mut self,
        headings: Vec<SectionHeading>,
        open: &mut Vec<(usize, usize)>,
        ctx: Context,
    ) {
        for heading in headings {
            while let Some(&(index, level)) = open.last() {
                if level < heading.level {
                    break;
                }
                open.pop();
                let end = end_of_previous_line(self.text, heading.range.start());
                self.close_section(index, end);
            }

            let parent = open.last().map(|(index, _)| *index).or(ctx.parent);
            let index = self.push(OutlineSymbol {
                name: heading.title,
                kind: OutlineSymbolKind::Section,
                detail: None,
                range: heading.range,
                name_range: heading.range,
                parent,
            });
            open.push((index, heading.level));
        }
    }

    /// The end is clamped to the end of the heading comment. `end` comes from
    /// `end_of_previous_line()`, which can return an offset before the
    /// heading: 0 when the text before it has no `\n` (CR-only line endings),
    /// or an earlier line's end with mixed line endings. `TextRange::new()`
    /// asserts `start <= end`, so without the clamp such a file would panic
    /// the outline. The clamp also keeps `range` containing `name_range`.
    fn close_section(&mut self, index: usize, end: TextSize) {
        let section = &mut self.symbols[index];
        section.range = TextRange::new(section.range.start(), end.max(section.name_range.end()));
    }

    fn statement(&mut self, element: &RSyntaxNode, ctx: Context) {
        let Some(statement) = AnyRStatement::cast_ref(element) else {
            return;
        };
        let AnyRStatement::RExpressionStatement(statement) = statement else {
            return;
        };
        let Ok(expression) = statement.expression() else {
            return;
        };
        self.expression(&expression, ctx);
    }

    fn expression(&mut self, expression: &AnyRExpression, ctx: Context) {
        match expression {
            AnyRExpression::RBracedStatements(braced) => self.braced(braced, ctx),

            AnyRExpression::RIfStatement(node) => {
                if let Ok(condition) = node.condition() {
                    self.expression(&condition, ctx);
                }
                if let Ok(consequence) = node.consequence() {
                    self.expression(&consequence, ctx);
                }
                if let Some(Ok(alternative)) = node.else_clause().map(|clause| clause.alternative())
                {
                    self.expression(&alternative, ctx);
                }
            },

            AnyRExpression::RForStatement(node) => {
                if let Ok(sequence) = node.sequence() {
                    self.expression(&sequence, ctx);
                }
                if let Ok(body) = node.body() {
                    self.expression(&body, ctx);
                }
            },

            AnyRExpression::RWhileStatement(node) => {
                if let Ok(condition) = node.condition() {
                    self.expression(&condition, ctx);
                }
                if let Ok(body) = node.body() {
                    self.expression(&body, ctx);
                }
            },

            AnyRExpression::RRepeatStatement(node) => {
                if let Ok(body) = node.body() {
                    self.expression(&body, ctx);
                }
            },

            AnyRExpression::RBinaryExpression(binary) => {
                if binary.is_assignment() {
                    self.assignment(binary, ctx);
                } else {
                    self.assign_site(binary.syntax(), ctx);
                }
            },

            AnyRExpression::RCall(call) => {
                if !self.assign_site(call.syntax(), ctx) {
                    self.call(call, ctx.not_top_level());
                }
            },

            AnyRExpression::RFunctionDefinition(function) => {
                self.function(function, ctx.not_top_level());
            },

            // Do not descend into parentheses, subsetting or other
            // unrecognized expressions.
            _ => {},
        }
    }

    fn braced(&mut self, braced: &RBracedStatements, ctx: Context) {
        self.list(
            braced.statements().syntax(),
            Vec::new(),
            braced.r_curly_token().ok(),
            braced.syntax().text_trimmed_range().end(),
            ListKind::Statements,
            ctx,
        );
    }

    fn function(&mut self, function: &RFunctionDefinition, ctx: Context) {
        if let Ok(parameters) = function.parameters() {
            self.list(
                parameters.items().syntax(),
                Vec::new(),
                parameters.r_paren_token().ok(),
                parameters.syntax().text_trimmed_range().end(),
                ListKind::Parameters,
                ctx,
            );
        }
        if let Ok(body) = function.body() {
            self.expression(&body, ctx);
        }
    }

    fn call(&mut self, call: &RCall, ctx: Context) {
        if let Ok(AnyRExpression::RIdentifier(callee)) = call.function() {
            if callee.syntax().text_trimmed() == "test_that" {
                self.test_that(call, ctx);
                return;
            }
        }

        self.arguments(call, ctx);
    }

    fn arguments(&mut self, call: &RCall, ctx: Context) {
        let Ok(arguments) = call.arguments() else {
            return;
        };
        self.list(
            arguments.items().syntax(),
            Vec::new(),
            arguments.r_paren_token().ok(),
            arguments.syntax().text_trimmed_range().end(),
            ListKind::Arguments,
            ctx,
        );
    }

    /// A named argument whose value is a function literal is a method, unless
    /// that value is in `binding_values`, since the binding entry already
    /// lists it. Other argument values are walked.
    fn argument(&mut self, element: &RSyntaxNode, ctx: Context) {
        let Some(argument) = RArgument::cast_ref(element) else {
            return;
        };
        let Some(value) = argument.value() else {
            return;
        };

        if self
            .binding_values
            .contains(&SyntaxNodePtr::new(value.syntax()))
        {
            self.expression(&value, ctx);
            return;
        }

        let name = argument.name_clause().and_then(|clause| clause.name().ok());
        let (AnyRExpression::RFunctionDefinition(function), Some(name)) = (&value, name) else {
            self.expression(&value, ctx);
            return;
        };

        // Function literals in arguments named `...`, `..1` or `NULL` are
        // neither listed as methods nor walked.
        let name_text = match &name {
            AnyRArgumentName::RIdentifier(identifier) => sym_quote_invalid(&identifier.name_text()),
            AnyRArgumentName::RStringValue(string) => {
                let Ok(inner) = string.inner_string_text() else {
                    return;
                };
                sym_quote_invalid(&inner)
            },
            _ => return,
        };

        let name_range = name.syntax().text_trimmed_range();
        let index = self.push(OutlineSymbol {
            name: name_text,
            kind: OutlineSymbolKind::Method,
            detail: Some(String::from("function()")),
            // LSP requires the symbol's range to contain `name_range`.
            range: name_range.cover(function.syntax().text_trimmed_range()),
            name_range,
            parent: ctx.parent,
        });
        self.function(function, ctx.nested(index));
    }

    /// Only recognizes a nonempty string literal in the first, unnamed
    /// argument. Otherwise, skips the entire call, including its body.
    fn test_that(&mut self, call: &RCall, ctx: Context) {
        let Ok(arguments) = call.arguments() else {
            return;
        };
        let Some(Ok(first)) = arguments.items().iter().next() else {
            return;
        };
        if first.name_clause().is_some() {
            return;
        }
        let Some(AnyRExpression::AnyRValue(AnyRValue::RStringValue(description))) = first.value()
        else {
            return;
        };
        let Ok(name) = description.inner_string_text() else {
            return;
        };
        if name.is_empty() {
            return;
        }

        let index = self.push(OutlineSymbol {
            name: name.to_string(),
            kind: OutlineSymbolKind::Test,
            detail: None,
            range: call.syntax().text_trimmed_range(),
            name_range: description.syntax().text_trimmed_range(),
            parent: ctx.parent,
        });

        // Headings directly in the arguments are not sections, and named
        // function arguments are not methods.
        for argument in arguments.items().iter().flatten() {
            if let Some(value) = argument.value() {
                self.expression(&value, ctx.nested(index));
            }
        }
    }

    fn assignment(&mut self, binary: &RBinaryExpression, ctx: Context) {
        let right_assignment = binary.is_right_assignment();
        let (target, value) = if right_assignment {
            (binary.right(), binary.left())
        } else {
            (binary.left(), binary.right())
        };
        let Ok(target) = target else {
            return;
        };
        // An incomplete assignment such as `x <-` still lists its target.
        let value = value.ok();

        // In `(function() 1) -> f`, R's grammar requires the parentheses, so
        // they don't hide the function.
        let function_value = match &value {
            Some(value) if right_assignment => Some(strip_parentheses(value.clone())),
            _ => value.clone(),
        };

        let name = symbol_name(&target);
        // A complex target such as `x$y` is never a function binding.
        let function = match (&name, &function_value) {
            (Some(_), Some(AnyRExpression::RFunctionDefinition(function))) => Some(function),
            _ => None,
        };
        let name = name.unwrap_or_else(|| target.syntax().text_trimmed().to_string());

        let index = self.binding(
            name,
            function,
            binary.syntax().text_trimmed_range(),
            target.syntax().text_trimmed_range(),
            ctx,
        );
        self.bound_value(index, function, value.as_ref(), ctx);
    }

    /// Lists an effect-based binding at `node`, such as `assign("x", 1)` or
    /// `x %<>% f()`. Returns `false` if the semantic index records no such
    /// binding at `node`.
    ///
    /// A write-only operator is listed like an assignment. A read-write
    /// operator lists a variable and walks the right operand beneath it.
    /// A call lists the binding, then walks its arguments nested under
    /// the binding. So headings and other bindings in the arguments are kept,
    /// and bindings in the arguments are in-block bindings.
    fn assign_site(&mut self, node: &RSyntaxNode, ctx: Context) -> bool {
        let Some(site) = self.assign_sites.get(&SyntaxNodePtr::new(node)) else {
            return false;
        };
        let name = sym_quote_invalid(&site.name);
        let name_range = site.name_range;
        let value = site.value.as_ref().map(|value| value.to_node(&self.root));
        let function = match &value {
            Some(AnyRExpression::RFunctionDefinition(function)) => Some(function),
            _ => None,
        };

        let index = self.binding(name, function, node.text_trimmed_range(), name_range, ctx);

        if let Some(call) = RCall::cast_ref(node) {
            self.arguments(&call, ctx.nested(index).not_top_level());
        } else if value.is_some() {
            self.bound_value(index, function, value.as_ref(), ctx);
        } else if let Some(stage) =
            RBinaryExpression::cast_ref(node).and_then(|binary| binary.right().ok())
        {
            // A read-write operator's right operand can contain bindings
            // even though it isn't the value bound to the left operand.
            self.expression(&stage, ctx.nested(index));
        }
        true
    }

    /// Pushes a binding entry. A function literal value makes it a function
    /// with its signature as detail. Any other value, or none, makes it a
    /// variable, flagged `in_block` outside the top level.
    fn binding(
        &mut self,
        name: String,
        function: Option<&RFunctionDefinition>,
        range: TextRange,
        name_range: TextRange,
        ctx: Context,
    ) -> usize {
        let (kind, detail) = match function {
            Some(function) => (OutlineSymbolKind::Function, Some(function_detail(function))),
            None => (
                OutlineSymbolKind::Variable {
                    in_block: !ctx.top_level,
                },
                None,
            ),
        };
        self.push(OutlineSymbol {
            name,
            kind,
            detail,
            range,
            name_range,
            parent: ctx.parent,
        })
    }

    /// Walks the value of an assignment or binding operator under its entry
    /// at `index`. A bound function's body is not at top level. Any other
    /// value keeps the current context, so in `x <- { y <- 1 }` at top level,
    /// `y` is not an in-block binding.
    fn bound_value(
        &mut self,
        index: usize,
        function: Option<&RFunctionDefinition>,
        value: Option<&AnyRExpression>,
        ctx: Context,
    ) {
        match (function, value) {
            (Some(function), _) => self.function(function, ctx.nested(index).not_top_level()),
            (None, Some(value)) => self.expression(value, ctx.nested(index)),
            (None, None) => {},
        }
    }

    fn push(&mut self, symbol: OutlineSymbol) -> usize {
        self.symbols.push(symbol);
        self.symbols.len() - 1
    }
}

/// The display name of an identifier or string assignment target. `None` for
/// complex targets such as `x$y` or `names(x)`.
fn symbol_name(target: &AnyRExpression) -> Option<String> {
    match target {
        AnyRExpression::RIdentifier(identifier) => Some(sym_quote_invalid(&identifier.name_text())),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => {
            Some(sym_quote_invalid(&string.inner_string_text().ok()?))
        },
        _ => None,
    }
}

/// `function(a, b)`, from the parameter names as written.
fn function_detail(function: &RFunctionDefinition) -> String {
    let names: Vec<String> = function
        .parameters()
        .map(|parameters| {
            parameters
                .items()
                .iter()
                .flatten()
                .filter_map(|parameter| parameter.name().ok())
                .map(|name| name.syntax().text_trimmed().to_string())
                .collect()
        })
        .unwrap_or_default();
    format!("function({})", names.join(", "))
}

/// The end of the line before the one containing `offset`, excluding its line
/// terminator. On the first line, the start of the file.
fn end_of_previous_line(text: &str, offset: TextSize) -> TextSize {
    let before = &text[..usize::from(offset)];
    let Some(newline) = before.rfind('\n') else {
        return TextSize::from(0);
    };
    let line = &before[..newline];
    let end = line.strip_suffix('\r').unwrap_or(line).len();
    TextSize::from(end as u32)
}
