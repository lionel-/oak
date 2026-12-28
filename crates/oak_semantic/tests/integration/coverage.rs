//! Snapshot coverage of inferred bindings and uses across supported rules.

use oak_db::OakDatabase;
use oak_semantic::print_types;

use crate::support::upsert;

/// Files are indexed in order, and types are printed for the last file.
struct Row {
    title: String,
    files: Vec<(&'static str, String)>,
}

impl Row {
    fn new(code: &str) -> Self {
        Self {
            title: code.replace('\n', "; "),
            files: vec![("test.R", format!("{code}\n"))],
        }
    }
}

fn print_rows(rows: Vec<Row>) -> String {
    let mut out = String::new();
    for row in rows {
        let mut db = OakDatabase::new();
        let mut printed = None;
        for (name, contents) in &row.files {
            printed = Some(upsert(&mut db, name, contents));
        }
        let Some(file) = printed else {
            panic!("a row has at least one file");
        };
        out.push_str(&format!("== {}\n{}\n", row.title, print_types(&db, file)));
    }
    out
}

#[test]
fn test_coverage() {
    let long_integers: Vec<String> = (1..=1000).map(|i| format!("{i}L")).collect();
    let long = Row {
        title: "x <- c(1L, 2L, ..., 1000L); x".to_string(),
        files: vec![(
            "test.R",
            format!("x <- c({})\nx\n", long_integers.join(", ")),
        )],
    };
    let import = Row {
        title: "source(\"defs.R\"); p, with p <- \"a.R\" in defs.R".to_string(),
        files: vec![
            ("defs.R", "p <- \"a.R\"\n".to_string()),
            ("script.R", "source(\"defs.R\")\np\n".to_string()),
        ],
    };

    let rows = vec![
        Row::new("a <- \"helpers.R\"\na"),
        Row::new("x <- c(\"a\", \"b\")\nx"),
        Row::new("x <- c(c(\"a\"), \"b\")\nx"),
        Row::new("x <- c(1, 2)\nx"),
        Row::new("x <- if (k) \"a\" else \"b\"\nx"),
        Row::new("x <- if (k) \"a\" else stop()\nx"),
        // `Unknown` is a union member, so the known arm stays visible, and
        // `c()` computes on the known members.
        Row::new("x <- if (k) \"a\" else f()\nx\ny <- c(x, \"b\")"),
        Row::new("x <- TRUE\nx"),
        Row::new("x <- 1L\nx"),
        Row::new("x <- 1\nx"),
        Row::new("x <- NULL\nx"),
        Row::new("x <- NA\nx"),
        Row::new("x <- c(\"a\", NA)\nx"),
        Row::new("x <- c(TRUE, 2L)\nx"),
        // Without an arithmetic rule, `1/3` and the call are `Unknown`.
        Row::new("x <- c(1/3, \"a\")\nx"),
        // Double-to-character conversion has no constant result, but the
        // storage and length rules still infer a vector type.
        Row::new("x <- c(0.5, \"a\")\nx"),
        // Alternative lengths prevent a literal result for `c(x)`.
        Row::new("x <- if (k) c(1, 2) else 3\nx\ny <- c(x)"),
        Row::new("x <- seq_len(1000)\nx"),
        long,
        Row::new("f <- function(p) p"),
        Row::new("x <- read.csv(\"d.csv\")\nx"),
        import,
        Row::new("x <- \"a\"\nf <- function() x\nx <- \"b\""),
        Row::new("for (i in 1:3) x <- x + 1"),
        // The index allows zero iterations even for `1:3`, so `x` keeps
        // its initial value as a union member.
        Row::new("x <- 1\nfor (i in 1:3) x <- x + 1\nx"),
        Row::new("x <- \"a\"\nx$b <- 1\nx"),
    ];

    insta::assert_snapshot!(print_rows(rows));
}
