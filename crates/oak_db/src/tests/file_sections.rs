use biome_rowan::TextRange;
use biome_rowan::TextSize;

use crate::file_sections::section_title;
use crate::test_path::file_path;
use crate::tests::test_db::TestDb;
use crate::CommentSection;
use crate::File;
use crate::FileRevision;

fn sections(contents: &str) -> Vec<CommentSection> {
    let db = TestDb::new();
    let file = File::new(
        &db,
        file_path("a.R"),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    );
    file.top_level_sections(&db).clone()
}

fn section(title: &str, start: u32, end: u32) -> CommentSection {
    CommentSection {
        title: title.to_string(),
        range: TextRange::new(TextSize::from(start), TextSize::from(end)),
    }
}

#[test]
fn test_section_title_accepts_headings() {
    assert_eq!(section_title("# Section ----"), Some((1, "Section")));
    assert_eq!(
        section_title("## Sub section ===="),
        Some((2, "Sub section"))
    );
    assert_eq!(section_title("### Section ####"), Some((3, "Section")));
    assert_eq!(section_title("#Section----"), Some((1, "Section")));
    assert_eq!(section_title("#   Spaced   ------  "), Some((1, "Spaced")));
    assert_eq!(section_title("# a - b ----"), Some((1, "a - b")));
    assert_eq!(section_title("  ## Indented ----"), Some((2, "Indented")));
}

#[test]
fn test_section_title_rejects_non_headings() {
    assert_eq!(section_title("# Plain comment"), None);
    assert_eq!(section_title("# Short rule ---"), None);
    assert_eq!(section_title("# ----"), None);
    assert_eq!(section_title("########"), None);
    assert_eq!(section_title("## ----chunk-name----"), None);
    assert_eq!(section_title("## ---- chunk-name ----"), None);
    assert_eq!(
        section_title("#' # sample_n() -> slice_sample() ----"),
        None
    );
    assert_eq!(section_title("  #' Example ----"), None);
}

#[test]
fn test_top_level_sections_in_source_order() {
    let contents = "# First ----\nx <- 1\n\n## Second ====\nf <- function() 1\n# Last ----\n";
    assert_eq!(sections(contents), vec![
        section("First", 0, 12),
        section("Second", 21, 35),
        section("Last", 54, 65),
    ]);
}

#[test]
fn test_top_level_sections_skip_plain_comments() {
    let contents = "# Plain\n# Kept ----\n# ----\nx <- 1\n";
    assert_eq!(sections(contents), vec![section("Kept", 8, 19)]);
}

#[test]
fn test_roxygen_comments_are_not_sections() {
    let contents = "# Real ----\n#' # Example ----\nf <- function() 1\n";
    assert_eq!(sections(contents), vec![section("Real", 0, 11)]);
}

#[test]
fn test_nested_comments_are_not_top_level() {
    let contents = "\
f <- function() {
  # In body ----
  1
}
{
  # In block ----
}
g(
  # In arguments ----
  1
)
x <-
  # In binary ----
  1
";
    assert_eq!(sections(contents), vec![]);
}

#[test]
fn test_comment_after_code_is_not_a_section() {
    assert_eq!(sections("x <- 1 # After code ----\n"), vec![]);
    assert_eq!(sections("x <- 1; # After semicolon ----\n"), vec![]);
}

#[test]
fn test_section_without_trailing_newline() {
    assert_eq!(sections("x <- 1\n# End ----"), vec![section("End", 7, 17)]);
}

#[test]
fn test_section_after_byte_order_mark() {
    // U+FEFF takes three bytes.
    assert_eq!(sections("\u{FEFF}# Section ----\nx <- 1\n"), vec![section(
        "Section", 3, 17
    )]);
}
