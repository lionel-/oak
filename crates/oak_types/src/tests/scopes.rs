use aether_path::FilePath;
use aether_syntax::AnyRExpression;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::OakDatabase;
use oak_db::Scope;
use oak_scan::DbScan;
use url::Url;

use crate::infer::infer_scope_types;
use crate::infer::ExpressionKey;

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
    // The `local()` scope records the function as a nested root.
    assert_eq!(recorded(&db, local_scope, &function), (true, 0));
}
