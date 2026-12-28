//! A global `source()` in a function body of a script writes the global
//! frame when the body runs. Each row reads `p` at `^` in the body of
//! `run()` and checks the type, the definitions goto finds, the edits of a
//! rename from the read and the edits of a rename from the first `p <-`.
//!
//! `set.R` binds `p <- 'b.R'`, `old.R` binds `p <- 'a.R'` and `fun.R` binds
//! `p` to a function. A local binding of `p` hides the global one for a
//! value read, while a bare call skips a local scalar and still reaches
//! the global function.

use biome_rowan::TextSize;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::goto_definition;
use oak_ide::rename;
use oak_semantic::SemanticModel;

use crate::support::edit_pairs;
use crate::support::place_in_workspace_scripts;
use crate::support::upsert;

/// `(tag, body of run(), type, goto, rename from the read, rename from the
/// first "p <-")`. Sites are `file:offset`, sorted. `-` means the program
/// has no `p <-`.
type Row = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

const ROWS: &[Row] = &[
    // An arm with a definite local adds nothing to the global fallback of
    // a value read, so the script's `p` can't reach the read.
    (
        "split",
        "if(k) p <- 'c.R' else source('set.R'); ^p",
        r#""b.R" | "c.R""#,
        "main.R:38,set.R:0",
        "main.R:38,main.R:71,set.R:0",
        "main.R:0",
    ),
    (
        "split-swapped",
        "if(k) source('set.R') else p <- 'c.R'; ^p",
        r#""b.R" | "c.R""#,
        "main.R:59,set.R:0",
        "main.R:59,main.R:71,set.R:0",
        "main.R:0",
    ),
    // Two independent conditions can leave both writes undone.
    (
        "separate",
        "if(k) p <- 'c.R'; if(j) source('set.R'); ^p",
        r#""b.R" | "c.R" | "x.R""#,
        "main.R:0,main.R:38,set.R:0",
        "main.R:0,main.R:38,main.R:73,set.R:0",
        "main.R:0,main.R:38,main.R:73,set.R:0",
    ),
    (
        "old-split",
        "source('old.R'); if(k) p <- 'c.R' else source('set.R'); ^p",
        r#""b.R" | "c.R""#,
        "main.R:43,set.R:0",
        "main.R:43,main.R:76,set.R:0",
        "main.R:43,main.R:76,set.R:0",
    ),
    (
        "hidden",
        "if(k) { p <- 'c.R'; source('old.R') } else source('set.R'); ^p",
        r#""b.R" | "c.R""#,
        "main.R:28,set.R:0",
        "main.R:28,main.R:80,set.R:0",
        "main.R:28,main.R:80,set.R:0",
    ),
    (
        "hidden-swapped",
        "if(k) source('set.R') else { p <- 'c.R'; source('old.R') }; ^p",
        r#""b.R" | "c.R""#,
        "main.R:49,set.R:0",
        "main.R:49,main.R:80,set.R:0",
        "main.R:49,main.R:80,set.R:0",
    ),
    // The bare call skips the local scalar and reaches either global.
    (
        "hidden-call",
        "if(k) { p <- 1; source('fun.R') } else source('set.R'); ^p()",
        "function()",
        "fun.R:0",
        "refused",
        "main.R:28",
    ),
    (
        "hidden-call-swapped",
        "if(k) source('set.R') else { p <- 1; source('fun.R') }; ^p()",
        "function()",
        "fun.R:0",
        "refused",
        "main.R:49",
    ),
    // Known approximation: on the first arm the local function masks the
    // global one, but the bare call's global view keeps both arms.
    (
        "hidden-closure",
        "if(k) { p <- function() 1L; source('fun.R') } else source('set.R'); ^p()",
        "function() | function()",
        "fun.R:0,main.R:28",
        "refused",
        "refused",
    ),
    (
        "local-block",
        "if(k) p <- 'c.R' else local({ source('set.R') }); ^p",
        r#""b.R" | "c.R""#,
        "main.R:26,set.R:0",
        "main.R:26,main.R:70,set.R:0",
        "main.R:26,main.R:70,set.R:0",
    ),
    // Known approximation: the local inside `local()` hides `old.R`'s
    // global `p` on the first arm, but only a local of the body itself
    // filters the global fallback.
    (
        "block-shadow",
        "local({ if(k) { p <- 'c.R'; source('old.R') } else source('set.R'); ^p })",
        r#""a.R" | "b.R" | "c.R""#,
        "main.R:36,old.R:0,set.R:0",
        "main.R:36,main.R:88,old.R:0,set.R:0",
        "main.R:36,main.R:88,old.R:0,set.R:0",
    ),
    (
        "block-escape",
        "local({ if(k) { p <- 'c.R'; source('old.R') } else source('set.R') }); ^p",
        r#""a.R" | "b.R""#,
        "old.R:0,set.R:0",
        "main.R:91,old.R:0,set.R:0",
        "main.R:36",
    ),
    (
        "incoming",
        "p <- 'c.R'; if(k) source('set.R'); ^p",
        r#""c.R""#,
        "main.R:20",
        "main.R:20,main.R:55",
        "main.R:20,main.R:55",
    ),
    (
        "loop-mask",
        "repeat { if(k) {p <- 'c.R'; source('old.R')} else source('set.R'); if(j) break }; ^p",
        r#""b.R" | "c.R""#,
        "main.R:36,set.R:0",
        "main.R:102,main.R:36,set.R:0",
        "main.R:102,main.R:36,set.R:0",
    ),
    (
        "loop-early",
        "repeat { ^p; if(k) {p <- 'c.R'; source('old.R')} else source('set.R'); if(j) break }",
        r#""b.R" | "c.R""#,
        "main.R:39,set.R:0",
        "main.R:29,main.R:39,set.R:0",
        "main.R:29,main.R:39,set.R:0",
    ),
    // A value read and a bare call start with the same global bindings.
    // An immediate `break` leaves `p` at `"x.R"`. On later exits, the local
    // `p` hides `old.R` from a value read, so only `set.R` can supply an import.
    (
        "loop-carry",
        "repeat { if(j) break; if(k) {p <- 'c.R'; base::source('old.R')} else base::source('set.R') }; ^p",
        r#""b.R" | "c.R" | "x.R""#,
        "main.R:0,main.R:61,set.R:0",
        "main.R:0,main.R:126,main.R:61,set.R:0",
        "main.R:0,main.R:126,main.R:61,set.R:0",
    ),
    // A bare call also reaches the import that the local scalar hides from
    // a value read.
    (
        "loop-carry-call",
        "repeat { if(j) break; if(k) {p <- 1; base::source('fun.R')} else base::source('set.R') }; ^p()",
        "function()",
        "fun.R:0",
        "refused",
        "main.R:49",
    ),
    (
        "loop-first",
        "while(k) { ^p; source('set.R') }",
        r#""b.R" | "x.R""#,
        "main.R:0,set.R:0",
        "main.R:0,main.R:43,set.R:0",
        "main.R:0,main.R:43,set.R:0",
    ),
    (
        "loop-kill",
        "repeat { source('old.R'); if(k) break; source('set.R') }; ^p",
        r#""a.R" | "b.R""#,
        "old.R:0,set.R:0",
        "main.R:78,old.R:0,set.R:0",
        "-",
    ),
    (
        "delayed",
        "child <- function() {source('set.R'); ^p}; source('old.R'); child()",
        r#""b.R""#,
        "set.R:0",
        "main.R:58,set.R:0",
        "-",
    ),
    (
        "private-then-other",
        "source('old.R', local=TRUE); child <- function(){ source('set.R'); ^p }",
        r#""a.R""#,
        "old.R:0",
        "main.R:87,old.R:0",
        "-",
    ),
    (
        "free",
        "source('set.R'); ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:37,set.R:0",
        "-",
    ),
    (
        "local",
        "p <- 'a.R'; source('set.R'); ^p",
        r#""a.R""#,
        "main.R:20",
        "main.R:20,main.R:49",
        "main.R:20,main.R:49",
    ),
    (
        "equal",
        "if(k) p <- 'b.R'; source('set.R'); ^p",
        r#""b.R""#,
        "main.R:26,set.R:0",
        "main.R:26,main.R:55,set.R:0",
        "main.R:26,main.R:55,set.R:0",
    ),
    (
        "maybe",
        "if(k) p <- 'c.R'; source('set.R'); ^p",
        r#""b.R" | "c.R""#,
        "main.R:26,set.R:0",
        "main.R:26,main.R:55,set.R:0",
        "main.R:26,main.R:55,set.R:0",
    ),
    (
        "later",
        "source('set.R'); p <- 'd.R'; ^p",
        r#""d.R""#,
        "main.R:37",
        "main.R:37,main.R:49",
        "main.R:37,main.R:49",
    ),
    (
        "private",
        "p <- 'a.R'; source('set.R', local=TRUE); ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:61,set.R:0",
        "main.R:20",
    ),
    (
        "private-then-global",
        "source('old.R', local=TRUE); source('set.R'); ^p",
        r#""a.R""#,
        "old.R:0",
        "main.R:66,old.R:0",
        "-",
    ),
    (
        "two-globals",
        "source('old.R'); source('set.R'); ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:54,set.R:0",
        "-",
    ),
    (
        "second-branch",
        "source('old.R'); if(k) source('set.R'); ^p",
        r#""a.R" | "b.R""#,
        "old.R:0,set.R:0",
        "main.R:60,old.R:0,set.R:0",
        "-",
    ),
    (
        "loop",
        "while(k) { ^p; source('set.R') }",
        r#""b.R""#,
        "set.R:0",
        "main.R:31,set.R:0",
        "-",
    ),
    (
        "loop2",
        "while(k) source('set.R'); ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:46,set.R:0",
        "-",
    ),
    (
        "eager",
        "p <- 'a.R'; local({source('set.R'); ^p})",
        r#""a.R""#,
        "main.R:20",
        "main.R:20,main.R:56",
        "main.R:20,main.R:56",
    ),
    (
        "escape",
        "local({source('set.R'); p}); ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:44,main.R:49,set.R:0",
        "-",
    ),
    (
        "deep",
        "p <- 'c.R'; child <- function() {source('set.R'); ^p}",
        r#""c.R""#,
        "main.R:20",
        "main.R:20,main.R:70",
        "main.R:20,main.R:70",
    ),
    // The parent's function hides the global string from the bare call.
    (
        "parent-function",
        "p <- function() 1L; child <- function() { source('set.R'); ^p() }",
        "function()",
        "main.R:20",
        "main.R:20,main.R:79",
        "main.R:20,main.R:79",
    ),
    (
        "late",
        "child <- function() {source('set.R'); ^p}; p <- 'c.R'; child()",
        r#""b.R" | "c.R""#,
        "main.R:62,set.R:0",
        "main.R:58,main.R:62,set.R:0",
        "main.R:58,main.R:62,set.R:0",
    ),
    // A helper defined in the body and entered at its call there writes
    // the global frame as the same `source()` in the body would.
    (
        "helper-split",
        "h <- function() source('set.R'); if(k) p <- 'c.R' else h(); ^p",
        r#""b.R" | "c.R""#,
        "main.R:71,set.R:0",
        "main.R:71,main.R:92,set.R:0",
        "main.R:0",
    ),
    (
        "helper-split-swapped",
        "h <- function() source('set.R'); if(k) h() else p <- 'c.R'; ^p",
        r#""b.R" | "c.R""#,
        "main.R:80,set.R:0",
        "main.R:80,main.R:92,set.R:0",
        "main.R:0",
    ),
    // Whether `h()` is an operand of `+` or the index in `x[h()] <- 2`,
    // the next read of `p` sees the global binding from `set.R`.
    (
        "helper-operand",
        "h <- function() { source('set.R'); 1 }; z <- 1 + h(); ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:86,set.R:0",
        "main.R:0",
    ),
    (
        "helper-replacement",
        "h <- function() { source('set.R'); 1 }; x <- 1; x[h()] <- 2; ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:93,set.R:0",
        "main.R:0",
    ),
    // On the arm without a local `p`, `h()` can replace the import from
    // `set.R` with the function from `fun.R`. On the other arm, the local
    // `p` hides both the import from `old.R` and any write by `h()`.
    (
        "helper-after-split",
        "h <- function() if(j) source('fun.R'); if(k) { p <- 'c.R'; source('old.R') } else source('set.R'); h(); ^p",
        r#""b.R" | "c.R" | function()"#,
        "fun.R:0,main.R:67,set.R:0",
        "fun.R:0,main.R:124,main.R:67,set.R:0",
        "fun.R:0,main.R:124,main.R:67,set.R:0",
    ),
    // The helper's import also reaches a bare call.
    (
        "helper-after-split-call",
        "h <- function() if(j) source('fun.R'); if(k) { p <- 1; source('old.R') } else source('set.R'); h(); ^p()",
        "function()",
        "fun.R:0",
        "refused",
        "main.R:67",
    ),
    (
        "helper-separate",
        "h <- function() if(j) source('set.R'); if(k) p <- 'c.R'; h(); ^p",
        r#""b.R" | "c.R" | "x.R""#,
        "main.R:0,main.R:77,set.R:0",
        "main.R:0,main.R:77,main.R:94,set.R:0",
        "main.R:0,main.R:77,main.R:94,set.R:0",
    ),
    // Known gap: the scan doesn't settle a bare `source` callee in a loop,
    // so its imports are possible writes. In R the loop exits only after
    // `old.R`, so the read gives "a.R".
    (
        "helper-loop",
        "h <- function() repeat { source('old.R'); if(j) break; source('set.R') }; h(); ^p",
        r#""a.R" | "b.R" | "x.R""#,
        "main.R:0,old.R:0,set.R:0",
        "main.R:0,main.R:111,old.R:0,set.R:0",
        "main.R:0,main.R:111,old.R:0,set.R:0",
    ),
    (
        "sibling",
        "other <- function() source('set.R'); ^p",
        "Unknown",
        "",
        "refused",
        "-",
    ),
    (
        "child-before",
        "child <- function() ^p; source('set.R')",
        r#""b.R""#,
        "set.R:0",
        "main.R:40,set.R:0",
        "-",
    ),
    (
        "child-after",
        "source('set.R'); child <- function() ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:57,set.R:0",
        "-",
    ),
    (
        "scalar",
        "p <- 1; source('fun.R'); ^p",
        "1",
        "main.R:20",
        "main.R:20,main.R:45",
        "main.R:20,main.R:45",
    ),
    (
        "skip-scalar",
        "p <- 1; source('fun.R'); ^p()",
        "function()",
        "fun.R:0",
        "fun.R:0,main.R:45",
        "main.R:20",
    ),
    (
        "shadow-call",
        "p <- function() 1L; source('fun.R'); ^p()",
        "function()",
        "main.R:20",
        "main.R:20,main.R:57",
        "main.R:20,main.R:57",
    ),
    (
        "outer-scalar",
        "p <- 1; local({ source('fun.R'); ^p })",
        "1",
        "main.R:20",
        "main.R:20,main.R:53",
        "main.R:20,main.R:53",
    ),
    (
        "global-previous",
        "source('set.R'); ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:49,set.R:0",
        "main.R:0",
    ),
    (
        "global-late",
        "source('set.R'); ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:37,set.R:0",
        "main.R:42",
    ),
    (
        "global-conditional",
        "if(k) source('set.R'); ^p",
        r#""b.R" | "x.R""#,
        "main.R:0,set.R:0",
        "main.R:0,main.R:55,set.R:0",
        "main.R:0,main.R:55,set.R:0",
    ),
    // The import replaces the script's function with a string, which a
    // bare call skips.
    (
        "global-skip",
        "source('set.R'); ^p()",
        "Unknown",
        "",
        "refused",
        "main.R:0",
    ),
    // The script's top level and another function don't see the import.
    (
        "global-escape",
        "source('set.R')",
        "Unknown",
        "",
        "refused",
        "-",
    ),
    (
        "global-sibling",
        "source('set.R')",
        "Unknown",
        "",
        "refused",
        "-",
    ),
    (
        "global-constant",
        "source('set.R'); ^p; p <- 'y.R'",
        r#""b.R""#,
        "set.R:0",
        "main.R:37,set.R:0",
        "main.R:40",
    ),
    (
        "return",
        "if(k){source('old.R'); return()}; source('set.R'); ^p",
        r#""b.R""#,
        "set.R:0",
        "main.R:71,set.R:0",
        "-",
    ),
];

#[test]
fn test_reads_of_a_global_import_in_a_function_body() {
    let mut mismatches = Vec::new();
    for &(tag, body, ty, goto, rename_read, rename_local) in ROWS {
        let actual = answers(tag, body);
        let expected = (
            ty.to_string(),
            goto.to_string(),
            rename_read.to_string(),
            rename_local.to_string(),
        );
        if actual != expected {
            mismatches.push(format!("{tag}: {actual:?}"));
        }
    }
    assert_eq!(mismatches, Vec::<String>::new());
}

fn answers(tag: &str, body: &str) -> (String, String, String, String) {
    let mut db = OakDatabase::new();
    let start = match tag {
        "split" |
        "split-swapped" |
        "separate" |
        "helper-split" |
        "helper-split-swapped" |
        "helper-separate" |
        "helper-loop" |
        "helper-operand" |
        "helper-replacement" |
        "loop-carry" |
        "loop-first" |
        "global-previous" |
        "global-conditional" => "p <- 'x.R'; ",
        "global-skip" => "p <- function() 1L; ",
        _ => "",
    };
    let end = match tag {
        "global-late" => "; p <- 'x.R'",
        "global-escape" => "; ^p",
        "global-sibling" => "; other <- function() ^p",
        _ => "",
    };
    let code = format!("{start}run <- function() {{ {body} }}{end}");
    let offset = TextSize::from(code.find('^').unwrap() as u32);
    let code = code.replace('^', "");
    let main = upsert(&mut db, "main.R", &code);
    let set = upsert(&mut db, "set.R", "p <- 'b.R'");
    let old = upsert(&mut db, "old.R", "p <- 'a.R'");
    let fun = upsert(&mut db, "fun.R", "p <- function() 0L");
    let named = [
        (main, "main.R"),
        (set, "set.R"),
        (old, "old.R"),
        (fun, "fun.R"),
    ];
    place_in_workspace_scripts(&mut db, vec![main, set, old, fun]);

    let site = |file: File, offset: TextSize| {
        let Some((_, name)) = named.iter().find(|(named, _)| *named == file) else {
            panic!("Unexpected file");
        };
        format!("{name}:{}", usize::from(offset))
    };
    let rename_from = |offset: TextSize| match rename(&db, main, offset, "renamed") {
        Ok(edits) => {
            let mut sites: Vec<String> = edit_pairs(&edits)
                .into_iter()
                .map(|(file, range)| site(file, range.start()))
                .collect();
            sites.sort();
            sites.join(",")
        },
        Err(_) => String::from("refused"),
    };

    let mut ty: Vec<String> = SemanticModel::new(&db, main)
        .type_at(offset)
        .map(|ty| ty.display(&db).to_string())
        .unwrap_or_default()
        .split(" | ")
        .map(String::from)
        .collect();
    ty.sort();
    let mut goto: Vec<String> = goto_definition(&db, main, offset)
        .into_iter()
        .map(|target| site(target.file, target.focus_range.start()))
        .collect();
    goto.sort();
    let local = match code.find("p <-") {
        Some(start) => rename_from(TextSize::from(start as u32)),
        None => String::from("-"),
    };
    (ty.join(" | "), goto.join(","), rename_from(offset), local)
}

/// `(program, names of the marked occurrences of p, each marked read's
/// name, type and goto, groups of sites that rename together)`. `S` stands
/// for the body's global `source()`, written directly and inside `local()`.
/// A rename from any marked occurrence in a group edits exactly that group.
type ExecutionRow = (
    &'static str,
    &'static [&'static str],
    &'static [(&'static str, &'static str, &'static str)],
    &'static [&'static [&'static str]],
);

/// The import replaces the script's bindings only for a read in the
/// body's own execution. A function defined in the body may run after
/// later writes to the script, so the import adds to what it reads.
/// Writes with no definite point in the script's execution, such as
/// `<<-`, reach both.
const EXECUTION_ROWS: &[ExecutionRow] = &[
    (
        "run <- function() { S; function() ^p }; g <- run(); ^p <- 'x.R'; g()",
        &["read", "x"],
        &[("read", r#""b.R" | "x.R""#, "set,x")],
        &[&["read", "set", "x"]],
    ),
    // Keeping the script's earlier binding for a nested read is allowed.
    (
        "^p <- 'a.R'; run <- function() { S; function() ^p }; g <- run(); ^p <- 'x.R'; g()",
        &["a", "read", "x"],
        &[("read", r#""a.R" | "b.R" | "x.R""#, "a,set,x")],
        &[&["a", "read", "set", "x"]],
    ),
    (
        "run <- function() { S; function() ^p }; g <- run(); g()",
        &["read"],
        &[("read", r#""b.R""#, "set")],
        &[&["read", "set"]],
    ),
    (
        "run <- function() { S; function() ^p }; ^p <- 'x.R'; g <- run(); g()",
        &["read", "x"],
        &[("read", r#""b.R" | "x.R""#, "set,x")],
        &[&["read", "set", "x"]],
    ),
    // A read in the body's own execution follows the import.
    (
        "run <- function() { S; ^p }; run(); ^p <- 'x.R'",
        &["read", "x"],
        &[("read", r#""b.R""#, "set")],
        &[&["read", "set"], &["x"]],
    ),
    (
        "^p <- 'a.R'; run <- function() { S; ^p }; run()",
        &["a", "read"],
        &[("read", r#""b.R""#, "set")],
        &[&["a"], &["read", "set"]],
    ),
    // `<<-` writes the script's `p` with no definite point in the
    // script's execution, so it stays a candidate after the import.
    (
        "run <- function() { S; ^p <<- 'c.R'; ^p }; run()",
        &["c", "read"],
        &[("read", r#""b.R" | "c.R""#, "c,set")],
        &[&["c", "read", "set"]],
    ),
    (
        "^p <- 'x.R'; run <- function() { S; ^p <<- 'c.R'; ^p }; run()",
        &["x", "c", "read"],
        &[("read", r#""b.R" | "c.R""#, "c,set")],
        &[&["x"], &["c", "read", "set"]],
    ),
    // A split read takes no earlier binding of the script.
    (
        "^p <- 'x.R'; run <- function() { if (k) ^p <- 'c.R' else S; ^p }",
        &["x", "c", "read"],
        &[("read", r#""b.R" | "c.R""#, "c,set")],
        &[&["x"], &["c", "read", "set"]],
    ),
    // A helper's `<<-` after its import can still supply the caller's
    // read, even when an ordered write displaced it before the call.
    (
        "^p <- 'x.R'; f <- function() { S; ^p <<- 'a.R' }; f(); ^p",
        &["x", "a", "read"],
        &[("read", r#""a.R" | "b.R""#, "a,set")],
        &[&["x"], &["a", "read", "set"]],
    ),
    (
        "^p <- 'old.R'; f <- function() { S; ^p <<- 'a.R' }; ^p <- 'before.R'; f(); ^p",
        &["old", "a", "before", "read"],
        &[("read", r#""a.R" | "b.R""#, "a,set")],
        &[&["old"], &["before"], &["a", "read", "set"]],
    ),
    (
        "^p <- 'x.R'; f <- function() { S; if (k) ^p <<- 'a.R' }; f(); ^p",
        &["x", "a", "read"],
        &[("read", r#""a.R" | "b.R""#, "a,set")],
        &[&["x"], &["a", "read", "set"]],
    ),
    (
        "^p <- 'x.R'; g <- function() ^p <<- 'a.R'; S; g(); ^p",
        &["x", "a", "read"],
        &[("read", r#""a.R" | "b.R""#, "a,set")],
        &[&["x"], &["a", "read", "set"]],
    ),
    // So does a `<<-` in an ordinary argument that R forces at its call.
    (
        "^p <- 'x.R'; f <- function() { S; return(^p <<- 'a.R') }; f(); ^p",
        &["x", "a", "read"],
        &[("read", r#""a.R" | "b.R""#, "a,set")],
        &[&["x"], &["a", "read", "set"]],
    ),
    (
        "^p <- 'x.R'; f <- function() { S; force(^p <<- 'a.R') }; f(); ^p",
        &["x", "a", "read"],
        &[("read", r#""a.R" | "b.R""#, "a,set")],
        &[&["x"], &["a", "read", "set"]],
    ),
    (
        "^p <- 'x.R'; f <- function() { S; return({ ^p <<- 'a.R'; 1 }) }; f(); ^p",
        &["x", "a", "read"],
        &[("read", r#""a.R" | "b.R""#, "a,set")],
        &[&["x"], &["a", "read", "set"]],
    ),
    (
        "^p <- 'x.R'; f <- function() { S; print({ ^p <<- 'a.R' }) }; f(); ^p",
        &["x", "a", "read"],
        &[("read", r#""a.R" | "b.R""#, "a,set")],
        &[&["x"], &["a", "read", "set"]],
    ),
    // An import after the `<<-` replaces it at the caller's read.
    (
        "^p <- 'x.R'; f <- function() { ^p <<- 'a.R'; S }; f(); ^p",
        &["x", "a", "read"],
        &[("read", r#""b.R""#, "set")],
        &[&["x"], &["a"], &["read", "set"]],
    ),
    (
        "^p <- 'x.R'; f <- function() { force(^p <<- 'a.R'); S }; f(); ^p",
        &["x", "a", "read"],
        &[("read", r#""b.R""#, "set")],
        &[&["x"], &["a"], &["read", "set"]],
    ),
    // A helper called in an ordinary argument runs at the call, with or
    // without braces around it, and so does one called in an operand.
    (
        "^p <- 'a.R'; g <- function() S; print({ g() }); ^p",
        &["a", "read"],
        &[("read", r#""b.R""#, "set")],
        &[&["a"], &["read", "set"]],
    ),
    (
        "^p <- 'a.R'; g <- function() S; h <- function(x) force(x); h({ g() }); ^p",
        &["a", "read"],
        &[("read", r#""b.R""#, "set")],
        &[&["a"], &["read", "set"]],
    ),
    (
        "^p <- 'a.R'; g <- function() S; print((g())); ^p",
        &["a", "read"],
        &[("read", r#""b.R""#, "set")],
        &[&["a"], &["read", "set"]],
    ),
    (
        "^p <- 'a.R'; g <- function() { S; 1 }; h <- function(x) force(x); h(1 + g()); ^p",
        &["a", "read"],
        &[("read", r#""b.R""#, "set")],
        &[&["a"], &["read", "set"]],
    ),
    // Quoted code doesn't run.
    (
        "^p <- 'a.R'; g <- function() S; print(quote({ g() })); ^p",
        &["a", "read"],
        &[("read", r#""a.R""#, "a")],
        &[&["a", "read"], &["set"]],
    ),
];

#[test]
fn test_a_global_import_replaces_script_bindings_only_in_its_own_execution() {
    let mut mismatches = Vec::new();
    for &(template, names, reads, groups) in EXECUTION_ROWS {
        for source in ["source('set.R')", "local(source('set.R'))"] {
            let marked = template.replace('S', source);
            let actual = execution_answers(&marked, names);
            let mut expected = Vec::new();
            for &(read, ty, goto) in reads {
                expected.push(format!("{read}: {ty} goto {goto}"));
            }
            for group in groups {
                for name in group.iter() {
                    expected.push(format!("rename {name}: {}", group.join(",")));
                }
            }
            expected.sort();
            if actual != expected {
                mismatches.push((marked, actual));
            }
        }
    }
    assert_eq!(mismatches, Vec::<(String, Vec<String>)>::new());
}

/// Each marked read's type and goto and the rename from each marked
/// occurrence and from `set.R`'s `p`, with sites named after the marks
/// they fall on and `set` for `set.R`'s `p`.
fn execution_answers(marked: &str, names: &[&str]) -> Vec<String> {
    let mut offsets = Vec::new();
    let mut code = String::new();
    for (i, part) in marked.split('^').enumerate() {
        if i > 0 {
            offsets.push(code.len());
        }
        code.push_str(part);
    }
    assert_eq!(offsets.len(), names.len());

    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", &code);
    let set = upsert(&mut db, "set.R", "p <- 'b.R'");
    place_in_workspace_scripts(&mut db, vec![main, set]);

    let label = |file: File, offset: TextSize| {
        let offset = usize::from(offset);
        if file == set {
            return match offset {
                0 => String::from("set"),
                _ => format!("set.R:{offset}"),
            };
        }
        match offsets.iter().position(|&mark| mark == offset) {
            Some(i) => names[i].to_string(),
            None => format!("main.R:{offset}"),
        }
    };
    let labels = |sites: Vec<String>| {
        let mut sites = sites;
        sites.sort();
        sites.join(",")
    };

    let rename_from = |file: File, offset: TextSize| match rename(&db, file, offset, "renamed") {
        Ok(edits) => labels(
            edit_pairs(&edits)
                .into_iter()
                .map(|(file, range)| label(file, range.start()))
                .collect(),
        ),
        Err(_) => String::from("refused"),
    };

    let mut answers = vec![format!(
        "rename set: {}",
        rename_from(set, TextSize::from(0))
    )];
    for (&offset, &name) in offsets.iter().zip(names) {
        let offset = TextSize::from(offset as u32);
        answers.push(format!("rename {name}: {}", rename_from(main, offset)));
        if name != "read" {
            continue;
        }
        let mut ty: Vec<String> = SemanticModel::new(&db, main)
            .type_at(offset)
            .map(|ty| ty.display(&db).to_string())
            .unwrap_or_default()
            .split(" | ")
            .map(String::from)
            .collect();
        ty.sort();
        let goto = labels(
            goto_definition(&db, main, offset)
                .into_iter()
                .map(|target| label(target.file, target.focus_range.start()))
                .collect(),
        );
        answers.push(format!("{name}: {} goto {goto}", ty.join(" | ")));
    }
    answers.sort();
    answers
}

/// `(program, goto from the read, groups of sites that rename together)`.
/// The marks are the script's `y <- 42L` (`main`) and a read of `y`
/// (`read`). `a.R` binds `y <- 7L` (`a`). `sc.R` binds `source <-
/// identity`, or `source <- 1` where the row ends with `sc1.R`. `@` stands
/// for `run`'s definition. Its `child()` reads `y` unless the row marks a
/// read of its own. A row ending with `nearer` binds `source` in
/// `child()` first, and one ending with `no import` doesn't source `sc.R`.
type ShadowRow = (
    &'static str,
    &'static str,
    &'static [&'static [&'static str]],
);

const RUN: &str =
    "run <- function(k) { child <- function() { CALLEE source('a.R'); READ }; ARMS; TAIL }";

/// A global `source()` in `run()` can rebind `source` before `child()`
/// runs, even though it binds nothing in `run()`'s own frame. In R,
/// `run(TRUE)()` returns `42L` and `run(FALSE)()` returns `7L`. Whether
/// `run()` is called doesn't change the answers.
const SHADOW_ROWS: &[ShadowRow] = &[
    ("^y <- 42L; @", "a,main", &[&["a", "main", "read"]]),
    ("^y <- 42L; @; run(TRUE)", "a,main", &[&[
        "a", "main", "read",
    ]]),
    ("^y <- 42L; @; run(TRUE)()", "a,main", &[&[
        "a", "main", "read",
    ]]),
    // Without the import, the read follows `a.R`, called or not.
    ("^y <- 42L; @; no import", "a", &[&["main"], &["a", "read"]]),
    ("^y <- 42L; @; run(TRUE)(); no import", "a", &[
        &["main"],
        &["a", "read"],
    ]),
    // A bare call skips a scalar.
    ("^y <- 42L; @; sc1.R", "a", &[&["main"], &["a", "read"]]),
    // A nearer binding of `source` wins: `child()` calls its own function.
    ("^y <- 42L; @; nearer", "main", &[&["a"], &["main", "read"]]),
    // The import doesn't reach a sibling function or the script itself.
    (
        "^y <- 42L; @; other <- function() { source('a.R'); ^y }",
        "a",
        &[&["main"], &["a", "read"]],
    ),
    ("^y <- 42L; @; source('a.R'); ^y", "a", &[&["main"], &[
        "a", "read",
    ]]),
];

#[test]
fn test_a_global_import_in_a_body_can_rebind_a_callee_of_a_nested_function() {
    let mut mismatches = Vec::new();
    for &(row, goto, groups) in SHADOW_ROWS {
        let (row, sc) = match row.strip_suffix("; sc1.R") {
            Some(row) => (row, "source <- 1"),
            None => (row, "source <- identity"),
        };
        let (row, callee) = match row.strip_suffix("; nearer") {
            Some(row) => (row, "source <- function(file) NULL;"),
            None => (row, ""),
        };
        let (row, without_import) = match row.strip_suffix("; no import") {
            Some(row) => (row, true),
            None => (row, false),
        };
        let read = if row.matches('^').count() > 1 {
            "NULL"
        } else {
            "^y"
        };
        let mut expected = vec![format!("goto {goto}")];
        for group in groups {
            for name in group.iter() {
                expected.push(format!("rename {name}: {}", group.join(",")));
            }
        }
        expected.sort();
        for arms in [
            "if (k) base::source('sc.R') else NULL",
            "if (k) NULL else base::source('sc.R')",
        ] {
            let arms = if without_import { "NULL" } else { arms };
            for tail in ["child()", "child"] {
                let run = RUN
                    .replace("CALLEE", callee)
                    .replace("READ", read)
                    .replace("ARMS", arms)
                    .replace("TAIL", tail);
                let marked = row.replace('@', &run);
                let actual = shadow_answers(&marked, sc);
                if actual != expected {
                    mismatches.push((marked, actual));
                }
            }
        }
    }
    assert_eq!(mismatches, Vec::<(String, Vec<String>)>::new());
}

/// Goto from the last mark and the rename from each mark and from `a.R`'s
/// `y`, with sites named `main` for the first mark, `read` for the last
/// and `a` for `a.R`'s `y`.
fn shadow_answers(marked: &str, sc: &str) -> Vec<String> {
    let mut offsets = Vec::new();
    let mut code = String::new();
    for (i, part) in marked.split('^').enumerate() {
        if i > 0 {
            offsets.push(code.len());
        }
        code.push_str(part);
    }
    let (Some(&main_offset), Some(&read_offset)) = (offsets.first(), offsets.last()) else {
        panic!("Expected two marks");
    };

    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", &code);
    let a = upsert(&mut db, "a.R", "y <- 7L");
    let sc = upsert(&mut db, "sc.R", sc);
    place_in_workspace_scripts(&mut db, vec![main, a, sc]);

    let label = |file: File, offset: TextSize| {
        let offset = usize::from(offset);
        match (file == main, file == a, offset) {
            (true, _, offset) if offset == main_offset => String::from("main"),
            (true, _, offset) if offset == read_offset => String::from("read"),
            (_, true, 0) => String::from("a"),
            _ => format!("{offset}"),
        }
    };
    let labels = |sites: Vec<String>| {
        let mut sites = sites;
        sites.sort();
        sites.join(",")
    };
    let rename_from = |file: File, offset: usize| match rename(
        &db,
        file,
        TextSize::from(offset as u32),
        "renamed",
    ) {
        Ok(edits) => labels(
            edit_pairs(&edits)
                .into_iter()
                .map(|(file, range)| label(file, range.start()))
                .collect(),
        ),
        Err(_) => String::from("refused"),
    };

    let goto = labels(
        goto_definition(&db, main, TextSize::from(read_offset as u32))
            .into_iter()
            .map(|target| label(target.file, target.focus_range.start()))
            .collect(),
    );
    let mut answers = vec![
        format!("goto {goto}"),
        format!("rename a: {}", rename_from(a, 0)),
        format!("rename main: {}", rename_from(main, main_offset)),
        format!("rename read: {}", rename_from(main, read_offset)),
    ];
    answers.sort();
    answers
}
