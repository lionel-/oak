use aether_path::FilePath;
use aether_syntax::AnyRExpression;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::stub_declarations;
use oak_db::DbInputs;
use oak_db::File;
use oak_db::OakDatabase;
use oak_db::Scope;
use oak_scan::DbScan;
use url::Url;

use crate::infer::infer_scope_types;
use crate::infer::ExpressionKey;
use crate::SemanticModel;
use crate::Type;

fn upsert(db: &mut OakDatabase, contents: &str) -> File {
    let url = match Url::parse("file:///project/R/test.R") {
        Ok(url) => url,
        Err(err) => panic!("invalid test URL: {err}"),
    };
    db.upsert_editor(FilePath::from_url(&url), contents.to_string())
}

fn offset_of(contents: &str, needle: &str) -> TextSize {
    TextSize::from(contents.find(needle).unwrap() as u32)
}

/// The outermost expression spanning the first occurrence of `needle`.
fn expression(db: &OakDatabase, file: File, needle: &str) -> ExpressionKey {
    let contents = file.source_text(db);
    let range = TextRange::at(
        offset_of(contents, needle),
        TextSize::from(needle.len() as u32),
    );
    let expression = file
        .syntax_tree(db)
        .descendants()
        .filter(|node| node.text_trimmed_range() == range)
        .find_map(AnyRExpression::cast)
        .unwrap();
    ExpressionKey::new(&expression)
}

/// Whether `scope`'s inference records `needle`, and how many events it has.
fn recorded(db: &OakDatabase, scope: Scope, key: &ExpressionKey) -> (bool, usize) {
    let inference = infer_scope_types(db, scope);
    (
        inference.expression_type(key).is_some(),
        inference.events().len(),
    )
}

#[test]
fn function_sharing_the_file_range_is_inferred_in_its_own_scope_only() {
    let mut db = OakDatabase::new();
    let contents = "function() {\n  x <- c(TRUE, \"a\")\n  x\n}";
    let file = upsert(&mut db, contents);
    let call = expression(&db, file, "c(TRUE, \"a\")");

    let scopes = file.scopes(&db);
    assert_eq!(scopes.len(), 2);
    let (file_scope, function_scope) = (scopes[0], scopes[1]);
    assert_eq!(file_scope.range(&db), function_scope.range(&db));

    assert_eq!(recorded(&db, file_scope, &call), (false, 0));
    assert_eq!(recorded(&db, function_scope, &call), (true, 1));
}

#[test]
fn function_sharing_an_nse_scope_range_is_inferred_in_its_own_scope_only() {
    let mut db = OakDatabase::new();
    let contents = "local(function(x) {\n  c(TRUE, \"a\")\n})\n";
    let file = upsert(&mut db, contents);
    let call = expression(&db, file, "c(TRUE, \"a\")");
    let function = expression(&db, file, "function(x) {\n  c(TRUE, \"a\")\n}");

    let scopes = file.scopes(&db);
    assert_eq!(scopes.len(), 3);
    let (file_scope, local_scope, function_scope) = (scopes[0], scopes[1], scopes[2]);
    assert_eq!(local_scope.range(&db), function_scope.range(&db));

    assert_eq!(recorded(&db, file_scope, &call), (false, 0));
    assert_eq!(recorded(&db, local_scope, &call), (false, 0));
    assert_eq!(recorded(&db, function_scope, &call), (true, 1));
    // The value of the `local()` block is the function, not the result
    // of its body. The call itself has no result rule.
    let Some(identity) = file.function(&db, function_scope.scope_id(&db)) else {
        panic!("Missing function scope");
    };
    assert_eq!(
        infer_scope_types(&db, local_scope).expression_type(&function),
        Some(Type::Function(identity))
    );
    assert_eq!(
        SemanticModel::new(&db, file).type_at(offset_of(contents, "(")),
        Some(Type::Unknown)
    );
}

/// The first token of a scope can follow comments, and several scopes can
/// start at the same token.
#[test]
fn a_scope_is_inferred_whatever_surrounds_it() {
    for contents in [
        "# before\nfunction() 1L # after\n",
        "f <- # before\n  function() 1L\n",
        "local(# before\n  (function() 1L)() # after\n)\n",
        "(function() function() 1L)()()\n",
        "function() { 1L",
        "function() local(function() 1L)",
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, contents);
        let literal = expression(&db, file, "1L");
        let recorded: Vec<bool> = file
            .scopes(&db)
            .iter()
            .map(|&scope| recorded(&db, scope, &literal).0)
            .collect();
        let mut expected = vec![false; recorded.len()];
        if let Some(innermost) = expected.last_mut() {
            *innermost = true;
        }
        assert_eq!((contents, recorded), (contents, expected));
    }
}

#[test]
fn rejected_arguments_create_no_scopes_or_types() {
    let mut db = OakDatabase::new();
    let contents = "base::source(local(function(x) x), nonexistent = 42)";
    let file = upsert(&mut db, contents);
    assert_eq!(file.scopes(&db).len(), 1);
    let model = SemanticModel::new(&db, file);
    for needle in ["local", "function", "x)", "42"] {
        assert_eq!(model.type_at(offset_of(contents, needle)), None);
    }
}

/// Every formal of every stub, probed with a `bquote()` hole (`escaped`), a
/// symbol `substitute()` can replace (`bound`) and code neither visits
/// (`inert`). Inference records a type exactly where the walk records a use.
/// Only `quote()`, `bquote()` and `substitute()` leave some probe unvisited.
#[test]
fn stub_argument_rules_agree_with_the_walk() {
    let mut db = OakDatabase::new();
    let mut contents = String::from("function(bound) {\n");
    let mut probes = Vec::new();
    for (package, stub) in db.stub_files().files(&db) {
        for (name, declaration) in stub_declarations(&db, *stub).declarations() {
            for formal in declaration.signature().formals() {
                if formal.is_dots() {
                    continue;
                }
                let formal = formal.name();
                probes.push(format!("{package}::{name}({formal})"));
                contents.push_str(&format!(
                    "{package}::`{name}`(`{formal}` = probe(.(escaped), bound, inert))\n"
                ));
            }
        }
    }
    contents.push('}');
    let file = upsert(&mut db, &contents);
    let root = file.syntax_tree(&db);
    let mut unvisited = Vec::new();
    let mut columns = vec![[false; 3]; probes.len()];
    for (column, marker) in ["escaped", "bound,", "inert"].into_iter().enumerate() {
        let offsets = contents.match_indices(marker);
        assert_eq!(offsets.clone().count(), probes.len());
        for ((offset, _), visited) in offsets.zip(&mut columns) {
            let offset = TextSize::from(offset as u32);
            let scope = file.scope_at(&db, offset);
            let used = scope
                .use_sites(&db)
                .iter()
                .any(|(_, site)| site.range().start() == offset);
            let Some(expression) = root
                .token_at_offset(offset)
                .right_biased()
                .and_then(|token| token.parent())
                .and_then(AnyRExpression::cast)
            else {
                panic!("missing probe at {offset:?}")
            };
            let inferred = recorded(&db, scope, &ExpressionKey::new(&expression)).0;
            assert_eq!((offset, used), (offset, inferred));
            visited[column] = used;
        }
    }
    for (probe, visited) in probes.iter().zip(&columns) {
        if *visited != [true; 3] {
            unvisited.push((probe.as_str(), *visited));
        }
    }
    assert_eq!(unvisited, [
        ("base::bquote(expr)", [true, false, false]),
        ("base::quote(expr)", [false, false, false]),
        ("base::substitute(expr)", [false, true, false]),
    ]);
}
