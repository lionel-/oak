//! Ports of the tests in
//! `crates/ark/src/lsp/completions/sources/unique/string.rs`. Each test keeps
//! the name of the Ark test it ports.

use aether_path::FilePath;
use oak_completion::ContextKind;

use super::kind_at;
use crate::support::Fixture;
use crate::support::labels;

#[test]
fn test_not_string() {
    assert!(matches!(kind_at("<|>foo"), Some(ContextKind::General(_))));
}

// Ark uses the working directory for console input and the first workspace
// root for other files without an anchor. Oak takes the fallback directory
// from the host through `CompletionOptions::fallback_dir`.
#[test]
fn test_console_input_resolves_against_working_directory() {
    let mut fixture = Fixture::new();
    fixture.write("R/utils.R", "");
    let working_dir = fixture.project_dir();

    let path = FilePath::parse("inmemory:/repl-r-1").unwrap();
    let answer = fixture.complete_at_path(path, "source('R/<|>')", Some(&working_dir));
    assert_eq!(labels(&answer), vec!["utils.R"]);
}

// The fixture supplies the workspace root as the host's fallback directory.
#[test]
fn test_untitled_document_resolves_against_first_workspace_root() {
    let mut fixture = Fixture::new();
    fixture.write("R/utils.R", "");
    let root = fixture.project_dir();

    let path = FilePath::parse("untitled:Untitled-1").unwrap();
    let answer = fixture.complete_at_path(path.clone(), "source('R/<|>')", Some(&root));
    assert_eq!(labels(&answer), vec!["utils.R"]);

    // Without an anchor or fallback directory, relative paths yield no items.
    let answer = fixture.complete_at_path(path, "source('R/<|>')", None);
    assert_eq!(labels(&answer), Vec::<&str>::new());
}
