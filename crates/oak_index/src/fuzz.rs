//! Program model and renderer for generated R fuzz inputs.
//!
//! This module renders candidate effects. The production builder decides whether
//! the rendered code has an effect.
//!
//! Mutually recursive with [`crate::effects::fuzz`]: an effect's body
//! holds statements, and a statement can hold an effect.

use crate::effects::fuzz::callee;
use crate::effects::fuzz::render_effect;
use crate::effects::fuzz::Callee;
use crate::effects::fuzz::EffectRecipe;

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Program {
    pub statements: Vec<Stmt>,
}

pub type Block = Vec<Stmt>;

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Stmt {
    /// Binding a callee name shadows that callee for later bare calls.
    Bind {
        name: String,
        value: Expr,
    },
    Expr(Expr),
    Effect {
        recipe: EffectRecipe,
        invocation: Invocation,
    },
    /// A replacement write such as `target[1] <- value`, which rebinds
    /// `target` through a replacement function.
    Replace {
        target: String,
        form: Replacement,
        value: Expr,
    },
    /// An `if` with both branches, joining the bindings each branch makes.
    If {
        condition: Expr,
        then: Block,
        otherwise: Block,
    },
    /// A loop whose body runs any number of times, none included, so a
    /// binding in the body can read the value the previous iteration bound.
    Loop {
        form: LoopForm,
        body: Block,
    },
}

/// The header of a [`Stmt::Loop`].
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LoopForm {
    /// `for (i in 1:3)`, binding [`LOOP_VARIABLE`].
    For,
    /// `while (condition)`.
    While { condition: Expr },
}

/// The variable a [`LoopForm::For`] binds. No generated binding has this name.
pub const LOOP_VARIABLE: &str = "i";

impl Stmt {
    pub fn bind(name: &str, value: Expr) -> Stmt {
        Stmt::Bind {
            name: name.to_string(),
            value,
        }
    }

    pub fn use_of(name: &str) -> Stmt {
        Stmt::Expr(Expr::Ident(name.to_string()))
    }

    pub fn effect(recipe: EffectRecipe, invocation: Invocation) -> Stmt {
        Stmt::Effect { recipe, invocation }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Replacement {
    /// `target[1] <- value`
    Index,
    /// `names(target) <- value`
    Names,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Expr {
    Num(i32),
    Null,
    Ident(String),
    /// A double-quoted string literal. The renderer escapes backslashes and
    /// double quotes.
    Str(String),
    /// `TRUE`, `FALSE`, or `NA` for `None`.
    Logical(Option<bool>),
    /// A call with positional arguments, such as `c(1, "a")`, or
    /// `base::c(1, "a")` with a `package`.
    Apply {
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        package: Option<String>,
        name: String,
        args: Vec<Expr>,
    },

    Function {
        body: Block,
    },

    Call {
        name: String,
    },
    /// `bquote()` evaluation hole. A `Block` rather than a bare `Expr` because
    /// effects only exist as `Stmt::Effect`, so a hole needs a block to hold
    /// an escaped effect like `.(source("b.R"))`.
    Hole(Block),
}

impl Expr {
    pub fn function(body: Block) -> Expr {
        Expr::Function { body }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Invocation {
    Bare,
    Qualified,
}

pub struct Rendered {
    /// Byte offset of the first call-shaped effect callee, including nested
    /// effects. Qualified calls point to the function name, not the package.
    pub first_call: Option<usize>,
    /// Byte offset of the last identifier. Never points inside a string literal.
    pub last_identifier: Option<usize>,
    /// Uses that read the file's state when a function is called rather than
    /// while the file loads, in source order. See [`LazyUse`].
    pub lazy_uses: Vec<LazyUse>,
    pub text: String,
}

/// A bare identifier statement directly in the body of a function bound at
/// top level, when every statement of that body is an expression. Such a body
/// binds no local that could shadow the name, and its function runs only when
/// called, so a lookup at the use sees the file's end-of-file bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LazyUse {
    pub name: String,
    /// Byte offset of the identifier, including a backtick that quotes it.
    pub offset: usize,
}

impl Rendered {
    /// Offset of the first [`LazyUse`] of `name`.
    pub fn lazy_use(&self, name: &str) -> Option<usize> {
        self.lazy_uses
            .iter()
            .find(|lazy_use| lazy_use.name == name)
            .map(|lazy_use| lazy_use.offset)
    }
}

impl Program {
    pub fn render(&self) -> Rendered {
        let mut renderer = Renderer::default();
        for stmt in &self.statements {
            renderer.top_level(stmt);
        }
        renderer.finish()
    }

    /// Effect callees in source order, including nested bodies, for shadow selection.
    pub fn callees(&self) -> Vec<Callee> {
        let mut callees = Vec::new();
        collect_block_callees(&self.statements, &mut callees);
        callees
    }
}

fn collect_block_callees(block: &Block, callees: &mut Vec<Callee>) {
    for stmt in block {
        collect_stmt_callees(stmt, callees);
    }
}

fn collect_stmt_callees(stmt: &Stmt, callees: &mut Vec<Callee>) {
    match stmt {
        Stmt::Bind { value, .. } | Stmt::Expr(value) | Stmt::Replace { value, .. } => {
            collect_expr_callees(value, callees)
        },
        Stmt::Effect { recipe, .. } => {
            callees.push(callee(recipe));
            collect_effect_body_callees(recipe, callees);
        },
        Stmt::If {
            condition,
            then,
            otherwise,
        } => {
            collect_expr_callees(condition, callees);
            collect_block_callees(then, callees);
            collect_block_callees(otherwise, callees);
        },
        Stmt::Loop { form, body } => {
            if let LoopForm::While { condition } = form {
                collect_expr_callees(condition, callees);
            }
            collect_block_callees(body, callees);
        },
    }
}

fn collect_effect_body_callees(recipe: &EffectRecipe, callees: &mut Vec<Callee>) {
    match recipe {
        EffectRecipe::Eval { body, .. } |
        EffectRecipe::Quote { body } |
        EffectRecipe::QuoteHoles { body } |
        EffectRecipe::Substitute { body } => collect_block_callees(body, callees),
        EffectRecipe::Rebind { value, .. } | EffectRecipe::Assign { value, .. } => {
            collect_expr_callees(value, callees)
        },
        EffectRecipe::Source { .. } | EffectRecipe::Attach { .. } => {},
    }
}

fn collect_expr_callees(expr: &Expr, callees: &mut Vec<Callee>) {
    match expr {
        Expr::Function { body } | Expr::Hole(body) => collect_block_callees(body, callees),
        Expr::Apply { args, .. } => {
            for arg in args {
                collect_expr_callees(arg, callees);
            }
        },
        Expr::Num(_) |
        Expr::Null |
        Expr::Ident(_) |
        Expr::Str(_) |
        Expr::Logical(_) |
        Expr::Call { .. } => {},
    }
}

/// Renders program text while recording offsets, avoiding a search of completed text.
///
/// [`crate::effects::fuzz::render_effect`] writes to the same output and offset state.
#[derive(Default)]
pub(crate) struct Renderer {
    out: String,
    depth: usize,
    first_call: Option<usize>,
    last_identifier: Option<usize>,
    lazy_uses: Vec<LazyUse>,
}

impl Renderer {
    fn finish(self) -> Rendered {
        Rendered {
            text: self.out,
            first_call: self.first_call,
            last_identifier: self.last_identifier,
            lazy_uses: self.lazy_uses,
        }
    }

    fn indent(&mut self) {
        for _ in 0..self.depth {
            self.out.push_str("  ");
        }
    }

    pub(crate) fn push_str(&mut self, text: &str) {
        self.out.push_str(text);
    }

    pub(crate) fn push_identifier(&mut self, text: &str) {
        self.last_identifier = Some(self.out.len());
        self.out.push_str(text);
    }

    pub(crate) fn push_call_identifier(&mut self, text: &str) {
        if self.first_call.is_none() {
            self.first_call = Some(self.out.len());
        }
        self.push_name(text);
    }

    pub(crate) fn push_name(&mut self, name: &str) {
        if is_syntactic_name(name) {
            self.push_identifier(name);
            return;
        }
        // A backtick or backslash inside the name would close the quoting early.
        let escaped = name.replace('\\', "\\\\").replace('`', "\\`");
        self.push_identifier(&format!("`{escaped}`"));
    }

    /// Renders like [`Self::line()`], recording the uses in a function body
    /// that qualify as [`LazyUse`]s.
    fn top_level(&mut self, stmt: &Stmt) {
        let Stmt::Bind {
            name,
            value: Expr::Function { body },
        } = stmt
        else {
            return self.line(stmt, false);
        };
        if !body.iter().all(|stmt| matches!(stmt, Stmt::Expr(_))) {
            return self.line(stmt, false);
        }
        self.push_name(name);
        self.out.push_str(" <- function(...) ");
        self.block_with(body, true);
        self.out.push('\n');
    }

    /// With `lazy`, records `stmt` as a [`LazyUse`] if it is a bare identifier.
    fn line(&mut self, stmt: &Stmt, lazy: bool) {
        self.indent();
        self.body_stmt(stmt, lazy);
        self.out.push('\n');
    }

    fn body_stmt(&mut self, stmt: &Stmt, lazy: bool) {
        if lazy {
            if let Stmt::Expr(Expr::Ident(name)) = stmt {
                self.lazy_uses.push(LazyUse {
                    name: name.clone(),
                    offset: self.out.len(),
                });
            }
        }
        self.inline(stmt);
    }

    fn inline(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Bind { name, value } => {
                self.push_name(name);
                self.out.push_str(" <- ");
                self.expr(value);
            },
            Stmt::Expr(expr) => self.expr(expr),
            Stmt::Effect { recipe, invocation } => render_effect(self, recipe, *invocation),
            Stmt::Replace {
                target,
                form: Replacement::Index,
                value,
            } => {
                self.push_name(target);
                self.out.push_str("[1] <- ");
                self.expr(value);
            },
            Stmt::Replace {
                target,
                form: Replacement::Names,
                value,
            } => {
                self.push_name("names");
                self.out.push('(');
                self.push_name(target);
                self.out.push_str(") <- ");
                self.expr(value);
            },
            Stmt::If {
                condition,
                then,
                otherwise,
            } => {
                self.out.push_str("if (");
                self.expr(condition);
                self.out.push_str(") ");
                self.block(then);
                self.out.push_str(" else ");
                self.block(otherwise);
            },
            Stmt::Loop { form, body } => {
                match form {
                    LoopForm::For => {
                        self.out.push_str("for (");
                        self.push_identifier(LOOP_VARIABLE);
                        self.out.push_str(" in 1:3) ");
                    },
                    LoopForm::While { condition } => {
                        self.out.push_str("while (");
                        self.expr(condition);
                        self.out.push_str(") ");
                    },
                }
                self.block(body);
            },
        }
    }

    pub(crate) fn expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Num(n) => self.out.push_str(&n.to_string()),
            Expr::Null => self.out.push_str("NULL"),
            Expr::Ident(name) => self.push_name(name),
            // Escapes go through `push_str()`, so `last_identifier` never
            // points into the literal.
            Expr::Str(text) => {
                let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
                self.out.push('"');
                self.out.push_str(&escaped);
                self.out.push('"');
            },
            Expr::Logical(Some(true)) => self.out.push_str("TRUE"),
            Expr::Logical(Some(false)) => self.out.push_str("FALSE"),
            Expr::Logical(None) => self.out.push_str("NA"),
            Expr::Apply {
                package,
                name,
                args,
            } => {
                if let Some(package) = package {
                    self.push_name(package);
                    self.out.push_str("::");
                }
                self.push_name(name);
                self.out.push('(');
                for (index, arg) in args.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str(", ");
                    }
                    self.expr(arg);
                }
                self.out.push(')');
            },
            Expr::Function { body } => {
                self.out.push_str("function(...) ");
                self.block(body);
            },
            Expr::Call { name } => {
                self.push_name(name);
                self.out.push_str("()");
            },
            Expr::Hole(body) => {
                self.out.push_str(".(");
                self.block(body);
                self.out.push(')');
            },
        }
    }

    /// Renders an empty block as `NULL`, a single statement inline, and longer
    /// blocks with braces. This matches R function and non-standard-evaluation bodies.
    pub(crate) fn block(&mut self, block: &Block) {
        self.block_with(block, false);
    }

    /// Renders like [`Self::block()`]. With `lazy`, records the block's bare
    /// identifier statements as [`LazyUse`]s.
    fn block_with(&mut self, block: &Block, lazy: bool) {
        match block.as_slice() {
            [] => self.out.push_str("NULL"),
            [only] => self.body_stmt(only, lazy),
            stmts => {
                self.out.push_str("{\n");
                self.depth += 1;
                for stmt in stmts {
                    self.line(stmt, lazy);
                }
                self.depth -= 1;
                self.indent();
                self.out.push('}');
            },
        }
    }
}

/// R's reserved words: syntactically valid identifiers R's parser never treats
/// as a name.
const RESERVED_WORDS: &[&str] = &[
    "if",
    "else",
    "repeat",
    "while",
    "function",
    "for",
    "next",
    "break",
    "TRUE",
    "FALSE",
    "NULL",
    "Inf",
    "NaN",
    "NA",
    "NA_integer_",
    "NA_real_",
    "NA_character_",
];

/// Whether `name` can render bare instead of backtick-quoted in R.
fn is_syntactic_name(name: &str) -> bool {
    if RESERVED_WORDS.contains(&name) {
        return false;
    }

    let mut chars = name.chars();
    match chars.next() {
        // A leading dot followed by a digit lexes as a number (`.1`), not a name.
        Some('.') if name.chars().nth(1).is_some_and(|c| c.is_ascii_digit()) => return false,
        Some(first) if first.is_ascii_alphabetic() || first == '.' => {},
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}
