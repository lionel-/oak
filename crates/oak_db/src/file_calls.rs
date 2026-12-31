use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::AstSeparatedList;
use oak_core::call::evaluated_call;
use oak_core::call::ArgumentView;
use oak_core::call::CallView;
use oak_core::identifier::is_dot_dot_n;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RCallExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_index::semantic_index::DefinitionKind;
use oak_index::semantic_index::ScopeId;
use oak_index::signature::is_uncertain_name;
use oak_index::signature::Formal;
use oak_index::value_eval::literal_constant;

use crate::Db;
use crate::File;
use crate::FunctionId;
use crate::Scope;

impl<'db> File {
    /// The analyzed calls of this file that `keep` accepts, in source order,
    /// each with the scope that looks up its head. This leaves out a call in
    /// captured code, such as `f()` in `quote(f())`, but not one in a hole,
    /// such as `f()` in `bquote(.(f()))`.
    ///
    /// `keep` runs before the scope search, which walks the children of each
    /// enclosing scope until one contains the call.
    ///
    /// Nodes are request-local, as for [`File::syntax_tree()`].
    pub fn analyzed_calls(
        self,
        db: &'db dyn Db,
        keep: impl Fn(&RCall) -> bool,
    ) -> impl Iterator<Item = (Scope<'db>, RCall)> {
        self.analyzed_calls_in(db, self.parse(db).syntax(), keep)
    }

    /// [`Self::analyzed_calls()`] among the descendants of `node`, a node of
    /// this file's current syntax tree.
    fn analyzed_calls_in(
        self,
        db: &'db dyn Db,
        node: RSyntaxNode,
        keep: impl Fn(&RCall) -> bool,
    ) -> impl Iterator<Item = (Scope<'db>, RCall)> {
        node.descendants()
            .filter_map(RCall::cast)
            .filter(move |call| keep(call))
            .filter_map(move |call| {
                let range = call.syntax().text_trimmed_range();
                let (scope, analyzed) = self.analysis_scope_at(db, range.start())?;
                // A hole that holds only the start of the call leaves the
                // rest captured.
                analyzed.contains_range(range).then_some((scope, call))
            })
    }

    /// The function that supplies all the `...` spliced by `call`. In
    /// `function(...) function(i) h(i, ...)`, this is the outer function.
    ///
    /// Returns `None` if there are no splices or Oak can't establish that
    /// they all read the same parameter.
    ///
    /// Also returns `None` if the index may have missed a nearer `...`.
    /// In both examples, R reads the inner `...` but the index finds the
    /// outer one.
    ///
    /// - In `function(...) function(x = h(...), ...) x`, R evaluates the
    ///   default with all parameters in scope. The index binds them in order.
    /// - In ``function(...) function(`\x2e..`) h(...)``, R decodes the
    ///   escape in the parameter name. The index doesn't.
    ///
    /// `call` must come from this file's current syntax tree.
    pub fn dots_owner(self, db: &'db dyn Db, call: &RCall) -> Option<FunctionId<'db>> {
        let dots = call.spliced_dots();
        let mut reads = dots.iter().map(|dots| DotsRead::new(db, self, dots));
        let owner = reads.next()??.certain_owner()?;
        if !reads.all(|read| read.and_then(|read| read.certain_owner()) == Some(owner)) {
            return None;
        }
        let owner_range = self.scope(db, owner)?.range(db);
        let mut nearer_functions = call
            .syntax()
            .ancestors()
            .filter_map(RFunctionDefinition::cast)
            .take_while(|function| function.syntax().text_trimmed_range() != owner_range);
        if nearer_functions.any(|function| may_hide_outer_dots(&function, call)) {
            return None;
        }
        self.function(db, owner)
    }
}

/// A call that may pass on the `...` of an enclosing function, from
/// [`FunctionId::dots_sites()`].
#[derive(Debug, Clone)]
pub struct DotsSite<'db> {
    /// The scope that looks up the head of `call`.
    pub scope: Scope<'db>,
    pub call: RCall,
    /// Whether every `...` that the call splices is certain to read the
    /// parameter of the function.
    ///
    /// When false, one of them may read another binding, such as a conditional
    /// assignment to `...`, or the index has no binding for it. The index has
    /// none for an escaped name such as `` `\x2e..` ``, nor for the `...` of
    /// `h()` in `function(x = h(...), ...)`, because it binds the parameters
    /// in order.
    pub is_bound: bool,
    /// Whether the function body consists of this call, optionally in braces,
    /// and nothing else in the function can read `...`. A native pipe whose
    /// input Oak can place counts as the corresponding call, so `... |> h()`
    /// counts as `h(...)`.
    ///
    /// - The head of the call is a plain or qualified name.
    /// - Exactly one of the arguments is a `...`.
    /// - The other arguments and the parameter defaults are constants or
    ///   ordinary names. This leaves out `..1`, and any other call, which
    ///   could read `...` as `...names()` and `match.call()` do.
    pub is_whole_function: bool,
}

impl<'db> FunctionId<'db> {
    /// The calls from [`File::analyzed_calls()`] that run in this function's
    /// frame, including calls in parameter defaults. Calls inside `local()`
    /// or a nested function run in a different frame.
    ///
    /// Each call comes with the scope that looks up its head. For example,
    /// `f()` in `on.exit(f())` has a separate scope but runs in this
    /// function's frame.
    pub fn frame_calls(self, db: &'db dyn Db) -> impl Iterator<Item = (Scope<'db>, RCall)> {
        let file = self.file(db);
        self.literal(db)
            .into_iter()
            .flat_map(move |literal| file.analyzed_calls_in(db, literal.into_syntax(), |_| true))
            .filter(move |(scope, _)| {
                let frame = file.semantic_index(db).frame_scope_id(scope.scope_id(db));
                frame == self.scope_id(db)
            })
    }

    /// The analyzed calls in this function's literal that may splice its own
    /// `...`, in source order. [`DotsSite::is_bound`] says whether that is
    /// certain. In `function(...) function(i) h(i, ...)`, the call to `h()` is
    /// a site, but not if the inner function has a `...` too.
    ///
    /// The calls may never run, and they aren't all the uses of `...`: `x[...]`
    /// and `UseMethod()` aren't listed.
    ///
    /// Nodes are request-local, as for [`File::syntax_tree()`].
    pub fn dots_sites(self, db: &'db dyn Db) -> Vec<DotsSite<'db>> {
        // An incomplete signature can stop before the `...`, as for
        // `function(x = , ...)`.
        let signature = self.signature(db);
        if signature.is_complete() && signature.dots().is_none() {
            return Vec::new();
        }
        let Some(literal) = self.literal(db) else {
            return Vec::new();
        };
        let whole_function = whole_function_call(&literal);
        let splices = |call: &RCall| !call.spliced_dots().is_empty();
        self.file(db)
            .analyzed_calls_in(db, literal.into_syntax(), splices)
            .filter_map(|(scope, call)| {
                let bindings: Vec<DotsBinding> = call
                    .spliced_dots()
                    .iter()
                    .map(|dots| self.dots_binding(db, dots))
                    .collect();
                if bindings
                    .iter()
                    .all(|binding| *binding == DotsBinding::Other)
                {
                    return None;
                }
                Some(DotsSite {
                    is_bound: bindings.iter().all(|binding| *binding == DotsBinding::Own),
                    is_whole_function: whole_function.as_ref() == Some(&call),
                    scope,
                    call,
                })
            })
            .collect()
    }

    /// Whether `dots`, a `...` in this function's literal, reads the function's
    /// own parameter.
    fn dots_binding(self, db: &'db dyn Db, dots: &AnyRExpression) -> DotsBinding {
        let Some(read) = DotsRead::new(db, self.file(db), dots) else {
            return DotsBinding::Uncertain;
        };
        let own = Some(self.scope_id(db));
        if read.certain_owner() == own {
            DotsBinding::Own
        } else if !read.owners.is_empty() && !read.owners.contains(&own) {
            DotsBinding::Other
        } else {
            DotsBinding::Uncertain
        }
    }
}

/// The bindings that one `...` may read.
struct DotsRead {
    /// Each reaching definition contributes its function's scope if it is
    /// a parameter, or `None` otherwise.
    owners: Vec<Option<ScopeId>>,
    is_bound: bool,
}

impl DotsRead {
    /// `None` if the index has no use at `dots`.
    fn new(db: &dyn Db, file: File, dots: &AnyRExpression) -> Option<Self> {
        let index = file.semantic_index(db);
        let occurrence = index.occurrence_at(dots.syntax().text_trimmed_range().start())?;
        let (scope, use_id) = (occurrence.scope(), occurrence.expression()?);
        let owners = index
            .reaching_definitions(scope, use_id)
            .map(|(owner, definition)| {
                let kind = index.definitions(owner)[definition].kind();
                matches!(kind, DefinitionKind::Parameter(_)).then_some(owner)
            })
            .collect();
        Some(Self {
            owners,
            is_bound: index.use_is_bound(scope, use_id),
        })
    }

    /// The function scope if the index resolves this use to the same
    /// parameter on every path.
    fn certain_owner(&self) -> Option<ScopeId> {
        let owner = (*self.owners.first()?)?;
        let is_certain = self.is_bound && self.owners.iter().all(|other| *other == Some(owner));
        is_certain.then_some(owner)
    }
}

/// A `...` declared after `call` is in scope when R evaluates the default.
/// A name that Oak can't read reliably could spell `...` anywhere in the
/// parameter list.
fn may_hide_outer_dots(function: &RFunctionDefinition, call: &RCall) -> bool {
    let Ok(parameters) = function.parameters() else {
        return false;
    };
    let end = call.syntax().text_trimmed_range().end();
    parameters.items().iter().flatten().any(|parameter| {
        let is_later = parameter.syntax().text_trimmed_range().start() >= end;
        Formal::from_parameter(&parameter).is_some_and(|formal| {
            is_uncertain_name(formal.name()) || (is_later && formal.is_dots())
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DotsBinding {
    /// The function's own parameter, on every path.
    Own,
    /// Only another binding, such as the parameter of a nested function.
    Other,
    Uncertain,
}

/// The call that satisfies [`DotsSite::is_whole_function`] in `function`.
fn whole_function_call(function: &RFunctionDefinition) -> Option<RCall> {
    let body = match function.body().ok()? {
        AnyRExpression::RBracedStatements(braced) => {
            braced.r_curly_token().ok()?;
            let mut statements = braced.statements().iter();
            let statement = statements.next()?.expression()?;
            if statements.next().is_some() {
                return None;
            }
            statement
        },
        body => body,
    };
    let call = evaluated_call(&body)?;
    if !matches!(
        call.function().ok()?,
        AnyRExpression::RIdentifier(_) | AnyRExpression::RNamespaceExpression(_)
    ) {
        return None;
    }

    call.arguments().ok()?;
    let mut splices = 0;
    for argument in CallView::from_call(&call).arguments() {
        if argument == ArgumentView::Malformed {
            return None;
        }
        if argument.expands_dots() {
            splices += 1;
        } else if !is_plain_operand(&argument.expression()?) {
            return None;
        }
    }
    if splices != 1 {
        return None;
    }

    for parameter in function.parameters().ok()?.items().iter() {
        if let Some(default) = parameter.ok()?.default() {
            if !is_plain_operand(&default.value().ok()?) {
                return None;
            }
        }
    }
    Some(call)
}

/// A constant or an ordinary name, whose evaluation can't read `...`.
fn is_plain_operand(expression: &AnyRExpression) -> bool {
    let AnyRExpression::RIdentifier(identifier) = expression else {
        return literal_constant(expression).is_some();
    };
    // R reads `..1` and `...` in backticks as it does the bare forms, and
    // an escape can spell either.
    let name = identifier.name_text();
    name != "..." && !is_dot_dot_n(&name) && !name.contains('\\')
}
