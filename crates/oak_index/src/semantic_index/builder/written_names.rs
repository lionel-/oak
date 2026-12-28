//! The names code may write, read from its syntax and the declarations of the
//! functions it may call.

use std::borrow::Cow;

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::WalkEvent;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RCallExt;

use super::callee::resolve_qualified_effects;
use super::effects_resolve::writer_argument;
use super::effects_resolve::writes_names;
use super::head::assignment_root;
use super::head::call_head;
use super::head::for_variable_name;
use super::head::AssignmentOperator;
use super::head::CallHead;
use crate::declaration::Declaration;
use crate::effects::source_dir_idiom;
use crate::effects::CallMatch;
use crate::effects::DeclarationTable;
use crate::effects::EnclosingWrite;
use crate::effects::JoinedUses;
use crate::effects::LookupFrames;
use crate::name_set::NameSet;
use crate::resolver::ImportsResolver;

/// Add the names `call` may bind in an enclosing frame to `targets`. A
/// bare callee counts the assign declarations of every package that
/// declares its name, since this prepass runs before any callee is resolved.
pub(super) fn insert_call_super_targets(
    targets: &mut NameSet,
    call: &RCall,
    resolver: &dyn ImportsResolver,
) {
    let head = call_head(call);
    match &head {
        CallHead::Undecodable => targets.mark_incomplete(),
        CallHead::Dynamic => {},
        _ if head.assignment_operator() == Some(AssignmentOperator::Super) => {
            insert_target_root(targets, call.argument_value(0).as_ref());
        },
        CallHead::Bare { name: function, .. } => {
            for declaration in resolver.declarations().lookup_any(function) {
                insert_enclosing_write(targets, declaration, call, resolver);
            }
        },
        CallHead::Qualified {
            package,
            function,
            access,
        } => {
            if let Some(declaration) = resolve_qualified_effects(
                resolver,
                package,
                function,
                *access,
                Declaration::has_assign,
            )
            .candidate()
            {
                insert_enclosing_write(targets, declaration, call, resolver);
            }
        },
    }
}

pub(super) fn insert_target_root(targets: &mut NameSet, target: Option<&AnyRExpression>) {
    match target.and_then(assignment_root) {
        Some(name) => targets.insert(&name),
        None => targets.mark_incomplete(),
    }
}

fn insert_enclosing_write(
    targets: &mut NameSet,
    declaration: &Declaration,
    call: &RCall,
    resolver: &dyn ImportsResolver,
) {
    if !declaration.has_assign() {
        return;
    }
    match CallMatch::new(declaration, call).enclosing_write(resolver) {
        EnclosingWrite::None => {},
        EnclosingWrite::Name(name) => targets.insert(&name),
        EnclosingWrite::Unknown => targets.mark_incomplete(),
    }
}

/// The names evaluating `expr` in a frame may bind there, read from its
/// syntax alone: the roots of its assignment targets, including those of
/// direct calls to assignment operators and of binding operators such as
/// `%<>%`), loop variables and literal targets of annotated writers. A
/// write without a known target covers every name.
/// Function bodies run in frames of their own and are skipped.
pub(super) fn frame_writes(expr: &AnyRExpression, resolver: &dyn ImportsResolver) -> NameSet {
    let mut writes = NameSet::default();
    let mut preorder = expr.syntax().preorder();
    while let Some(event) = preorder.next() {
        let WalkEvent::Enter(node) = event else {
            continue;
        };
        if RFunctionDefinition::can_cast(node.kind()) {
            preorder.skip_subtree();
        } else if let Some(stmt) = aether_syntax::RForStatement::cast_ref(&node) {
            match stmt.variable().ok().as_ref().and_then(for_variable_name) {
                Some(name) => writes.insert(&name),
                None => writes.mark_incomplete(),
            }
        } else if let Some(bin) = RBinaryExpression::cast_ref(&node) {
            insert_operator_writes(&mut writes, &bin, resolver.declarations());
        } else if let Some(call) = RCall::cast_ref(&node) {
            insert_call_writes(&mut writes, &call, resolver);
        }
    }
    writes
}

fn insert_operator_writes(
    writes: &mut NameSet,
    bin: &RBinaryExpression,
    declarations: &DeclarationTable,
) {
    if bin.is_assignment() {
        let target = if bin.is_right_assignment() {
            bin.right()
        } else {
            bin.left()
        };
        insert_target_root(writes, target.ok().as_ref());
        return;
    }
    let Ok(op) = bin.operator() else {
        return;
    };
    let binds = matches!(op.kind(), RSyntaxKind::SPECIAL | RSyntaxKind::WALRUS) &&
        declarations
            .lookup_any(op.text_trimmed())
            .any(Declaration::has_assign);
    if binds {
        insert_target_root(writes, bin.left().ok().as_ref());
    }
}

pub(super) fn insert_call_writes(
    writes: &mut NameSet,
    call: &RCall,
    resolver: &dyn ImportsResolver,
) {
    let head = call_head(call);
    if head.assignment_operator().is_some() {
        insert_target_root(writes, call.argument_value(0).as_ref());
        return;
    }
    let mut declared_write = |declaration: &Declaration| {
        if declaration.has_source() || declaration.has_eval() {
            writes.mark_incomplete();
        } else if declaration.has_assign() {
            match CallMatch::new(declaration, call).literal_target() {
                Some(name) => writes.insert(&name),
                None => writes.mark_incomplete(),
            }
        }
    };
    match &head {
        CallHead::Bare { name, .. } => {
            for declaration in bare_declarations(resolver, name) {
                declared_write(&declaration);
            }
        },
        CallHead::Qualified {
            package,
            function,
            access,
        } => {
            if let Some(declaration) =
                resolve_qualified_effects(resolver, package, function, *access, |declaration| {
                    declaration.writes_names() || declaration.has_eval()
                })
                .candidate()
            {
                declared_write(declaration);
            }
        },
        CallHead::Undecodable => writes.mark_incomplete(),
        CallHead::Dynamic => {},
    }
    let declarations = head.argument_declarations(resolver.declarations());
    // The writer check reads only the probed uses, whatever their frame.
    let uses = JoinedUses::new(
        call,
        declarations.into_iter().map(Some),
        &mut LookupFrames::unknown(),
    );
    if writer_argument(call, uses.probed(), |head| match head {
        CallHead::Bare { name, .. } => {
            bare_declarations(resolver, &name).any(|declaration| writes_names(&declaration))
        },
        CallHead::Qualified {
            package,
            function,
            access,
        } => resolve_qualified_effects(resolver, &package, &function, access, writes_names)
            .candidate()
            .is_some_and(writes_names),
        CallHead::Undecodable => true,
        CallHead::Dynamic => false,
    }) {
        writes.mark_incomplete();
    }
}

/// Without a resolved binding, consider every package's handler for this
/// name and the `sourceDir()` idiom.
pub(super) fn bare_declarations<'a>(
    resolver: &'a dyn ImportsResolver,
    name: &str,
) -> impl Iterator<Item = Cow<'a, Declaration>> {
    let idiom = source_dir_idiom(name).map(|idiom| Cow::Owned(Declaration::clone(&idiom)));
    resolver
        .declarations()
        .lookup_any(name)
        .map(Cow::Borrowed)
        .chain(idiom)
}

#[cfg(test)]
mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::AnyRExpression;
    use aether_syntax::RCall;
    use biome_rowan::AstNode;

    use super::call_head;
    use super::frame_writes;
    use super::writer_argument;
    use super::CallHead;
    use crate::effects::DeclarationTable;
    use crate::effects::JoinedUses;
    use crate::effects::LookupFrames;
    use crate::semantic_index::UseKind;
    use crate::stubs::bundled_declarations;
    use crate::stubs::parse_stub;
    use crate::NoopImportsResolver;

    #[test]
    fn writer_probe_visits_each_use_once() {
        let stub = |statements: &str| {
            let code = format!("probe <- function(x, y, z) declare(oak({{ {statements} }}))");
            let stub = parse_stub(&parse(&code, RParserOptions::default()).tree());
            assert!(stub.diagnostics().is_empty());
            stub
        };
        let first = stub("Get(.(x)); MatchFun(.(y))");
        let second = stub("if (.(is.character(x))) GetFunction(.(x)); MatchFun(.(y)); Get(.(z))");
        let table = DeclarationTable::new([("a", &first), ("b", &second)]);
        let parsed = parse(
            r#"probe(z = "last", y = sym, x = "first")"#,
            RParserOptions::default(),
        );
        let Some(call) = parsed.tree().syntax().descendants().find_map(RCall::cast) else {
            panic!("Missing call")
        };
        let mut probes = Vec::new();
        let declarations = call_head(&call).argument_declarations(&table);
        let uses = JoinedUses::new(
            &call,
            declarations.into_iter().map(Some),
            &mut LookupFrames::unknown(),
        );
        assert!(!writer_argument(&call, uses.probed(), |head| {
            let CallHead::Bare { name, kind, .. } = head else {
                panic!("Expected a bare name")
            };
            probes.push((name.to_string(), kind));
            false
        }));
        probes.sort_by_key(|(name, kind)| (name.clone(), *kind == UseKind::Function));
        assert_eq!(probes, [
            (String::from("first"), UseKind::Value),
            (String::from("first"), UseKind::Function),
            (String::from("last"), UseKind::Value),
            (String::from("sym"), UseKind::Value),
            (String::from("sym"), UseKind::Function),
        ]);
    }

    #[test]
    fn test_frame_writes_suspect_the_source_dir_idiom_as_an_argument() {
        for call in ["lapply(dirs, sourceDir)", r#"lapply(dirs, "sourceDir")"#] {
            let tree = parse(call, RParserOptions::default()).tree();
            let Some(node) = tree.syntax().descendants().find_map(RCall::cast) else {
                panic!("Missing call")
            };
            let expr = AnyRExpression::RCall(node);
            let resolver = NoopImportsResolver::new(bundled_declarations());
            assert!(frame_writes(&expr, &resolver).is_incomplete(), "{call}");
        }
    }
}
