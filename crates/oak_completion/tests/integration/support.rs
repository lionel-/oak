//! Integration fixtures and assertions. `<|>` marks the cursor in snippets
//! and is removed before the code is parsed.

use std::path::Path;
use std::path::PathBuf;

use aether_lsp_utils::proto::PositionEncoding;
use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_completion::ArgumentsStatus;
use oak_completion::Candidate;
use oak_completion::Candidates;
use oak_completion::CompletionAnswer;
use oak_completion::CompletionContext;
use oak_completion::CompletionData;
use oak_completion::CompletionOptions;
use oak_completion::ContextKind;
use oak_completion::CursorFacts;
use oak_completion::DocumentedItem;
use oak_completion::EnclosingCall;
use oak_completion::GeneralContext;
use oak_completion::ItemBuilder;
use oak_completion::NameUsage;
use oak_completion::PipeSite;
use oak_completion::Reference;
use oak_completion::ResolveRequest;
use oak_completion::SubsetSite;
use oak_completion::TypedText;
use oak_completion::candidates;
use oak_completion::completions;
use oak_completion::find_item;
use oak_completion::recognize;
use oak_db::DbInputs;
use oak_db::File;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_ide::CallArgument;
use oak_ide::CallSite;
use oak_ide::CalleeTopic;
use oak_ide::DocumentingPackage;
use oak_scan::DbScan;
use oak_scan::ScanScheduler;
use tempfile::TempDir;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;
use url::Url;

const CURSOR: &str = "<|>";

pub fn context_at(code: &str) -> Option<CompletionContext> {
    recognize_at(code, None)
}

pub fn context_triggered_at(code: &str, trigger: char) -> Option<CompletionContext> {
    recognize_at(code, Some(trigger))
}

/// The answer at the cursor of `code`, alone in a fresh database.
pub fn complete(code: &str) -> CompletionAnswer {
    Fixture::new().complete("test.R", code)
}

pub fn labels(answer: &CompletionAnswer) -> Vec<&str> {
    answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .map(|item| item.label.as_str())
        .collect()
}

pub fn item<'a>(answer: &'a CompletionAnswer, label: &str) -> &'a CompletionItem {
    match answer
        .documented_items()
        .iter()
        .find(|entry| entry.item.label == label)
    {
        Some(entry) => &entry.item,
        None => panic!("no item {label:?} in {:?}", labels(answer)),
    }
}

/// The resolve request decoded from `item`'s [`CompletionData`].
pub fn resolve_request(item: &CompletionItem) -> Option<ResolveRequest> {
    let data: CompletionData = serde_json::from_value(item.data.clone().unwrap()).unwrap();
    data.resolve_request(&item.label)
}

/// The packages of the documentation target carried by the first item
/// labelled `label`, or `None` when it has no target.
pub fn documenting_packages(
    answer: &CompletionAnswer,
    label: &str,
) -> Option<Vec<DocumentingPackage>> {
    let found = answer
        .documented_items()
        .iter()
        .find(|documented| documented.item.label == label);
    match found {
        Some(documented) => documented
            .documentation
            .package()
            .map(|documentation| documentation.target.packages().to_vec()),
        None => panic!("no item {label:?} in {:?}", labels(answer)),
    }
}

/// An installed package for [Fixture::with_library()].
#[derive(Default)]
pub struct LibraryPackage<'a> {
    pub name: &'a str,
    pub namespace: &'a str,
    /// R files supplied as fetched package sources. An empty slice leaves
    /// sources unavailable.
    pub sources: &'a [(&'a str, &'a str)],
    /// Contents of `roxygen2-tags.yml`, installed beside `DESCRIPTION`.
    pub roxygen_tags: Option<&'a str>,
}

/// A database over a temporary directory, with installed packages under
/// `library/` and editor files under `project/`, so that relative file paths
/// resolve against `project/`.
///
/// Installed packages start with facts outstanding, so they remain
/// unsettled ([Package::is_pending()]) until [Fixture::settle()]. Completion
/// answers that consult an unsettled package are incomplete.
pub struct Fixture {
    pub db: OakDatabase,
    dir: TempDir,
}

impl Fixture {
    pub fn new() -> Self {
        Self::with_library(&[])
    }

    pub fn with_library(packages: &[LibraryPackage]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library");
        std::fs::create_dir_all(&library).unwrap();
        std::fs::create_dir_all(dir.path().join("project")).unwrap();

        for package in packages {
            let package_dir = library.join(package.name);
            write(
                &package_dir.join("DESCRIPTION"),
                &format!("Package: {}\nVersion: 1.0.0\n", package.name),
            );
            write(&package_dir.join("NAMESPACE"), package.namespace);
            // The library scanner lists a directory as an installed package
            // only when it has `Meta/package.rds`.
            write(&package_dir.join("Meta").join("package.rds"), "");
            if let Some(tags) = package.roxygen_tags {
                write(&package_dir.join("roxygen2-tags.yml"), tags);
            }
        }

        let mut db = OakDatabase::new();
        db.set_library_paths(&[library]);
        db.set_facts_may_be_computed(true);

        for package in packages
            .iter()
            .filter(|package| !package.sources.is_empty())
        {
            let sources = dir.path().join(format!("{}-sources", package.name));
            for (name, contents) in package.sources {
                write(&sources.join(name), contents);
            }
            let installed = db
                .default_environment()
                .package_by_name(&db, package.name)
                .unwrap();
            db.set_package_sources(installed, &sources);
        }

        Self { db, dir }
    }

    pub fn package(&self, name: &str) -> Package {
        self.db
            .default_environment()
            .package_by_name(&self.db, name)
            .unwrap()
    }

    /// Records fact coverage for the installed package `name` without
    /// supplying facts, which settles it. Stored stubs and lazy data names are
    /// kept, and export names become unknown.
    pub fn settle(&mut self, name: &str) {
        let package = self.package(name);
        self.db.merge_package_facts(package, Default::default());
    }

    /// Marks the default environment pending without scheduling or running
    /// library resolution.
    pub fn mark_libraries_pending(&mut self) {
        let default = self.db.default_environment();
        self.db.mark_environment_pending(default);
    }

    pub fn project_dir(&self) -> PathBuf {
        self.dir.path().join("project")
    }

    /// Writes `contents` at `path` under `project/`, without opening it.
    pub fn write(&self, path: &str, contents: &str) {
        write(&self.project_dir().join(path), contents);
    }

    /// Opens `contents` as the editor file `project/{name}`.
    pub fn open(&mut self, name: &str, contents: &str) -> File {
        let path = FilePath::from_path_buf(self.project_dir().join(name)).unwrap();
        self.db.upsert_editor(path, contents.to_string())
    }

    /// Opens `code` as `project/{name}` and completes at its cursor.
    pub fn complete(&mut self, name: &str, code: &str) -> CompletionAnswer {
        self.complete_with(name, code, None)
    }

    pub fn complete_triggered(
        &mut self,
        name: &str,
        code: &str,
        trigger: char,
    ) -> CompletionAnswer {
        self.complete_with(name, code, Some(trigger))
    }

    /// The candidates at the cursor of `code`, opened as `project/{name}`,
    /// before the answer is built.
    pub fn candidates(&mut self, name: &str, code: &str) -> Candidates {
        let (text, offset) = split_cursor(code);
        let file = self.open(name, &text);
        let Some(context) = recognize(&self.db, file, offset, None) else {
            panic!("nothing to complete in {code:?}");
        };
        candidates(&self.db, file, &context, &options())
    }

    /// The context at the cursor of `code`, opened as `project/{name}`.
    pub fn context(&mut self, name: &str, code: &str) -> Option<CompletionContext> {
        let (text, offset) = split_cursor(code);
        let file = self.open(name, &text);
        recognize(&self.db, file, offset, None)
    }

    /// The call enclosing the cursor of `code`, opened as `project/{name}`.
    pub fn enclosing_call(&mut self, name: &str, code: &str) -> Option<EnclosingCall> {
        self.candidates(name, code).call().cloned()
    }

    /// The candidates [`Candidates::supply_formals()`] adds for `formals` at
    /// the cursor of `code`, opened as `project/{name}`.
    pub fn supplied_formals(&mut self, name: &str, code: &str, formals: &[&str]) -> Vec<Candidate> {
        let (text, offset) = split_cursor(code);
        let file = self.open(name, &text);
        let Some(context) = recognize(&self.db, file, offset, None) else {
            panic!("nothing to complete in {code:?}");
        };
        let mut out = candidates(&self.db, file, &context, &options());
        let items = ItemBuilder::new(
            &context.cursor,
            file.line_index(&self.db),
            PositionEncoding::Utf8,
        );
        let formals: Vec<String> = formals.iter().map(|name| name.to_string()).collect();
        let before = out.candidates().len();
        out.supply_formals(&items, &formals);
        out.candidates()[before..].to_vec()
    }

    /// The item [`find_item()`] finds again at the cursor of `code`, opened as
    /// `project/{name}`.
    pub fn find_item(
        &mut self,
        name: &str,
        code: &str,
        label: &str,
        kind: Option<CompletionItemKind>,
    ) -> Option<DocumentedItem> {
        let (text, offset) = split_cursor(code);
        let file = self.open(name, &text);
        find_item(&self.db, file, offset, label, kind, &options())
    }

    /// The item a host builds for its own function `function` at the cursor of
    /// `code`, opened as `project/{name}`.
    pub fn host_function(
        &mut self,
        name: &str,
        code: &str,
        function: &str,
        data: CompletionData,
    ) -> CompletionItem {
        let (text, offset) = split_cursor(code);
        let file = self.open(name, &text);
        let Some(context) = recognize(&self.db, file, offset, None) else {
            panic!("nothing to complete in {code:?}");
        };
        let items = ItemBuilder::new(
            &context.cursor,
            file.line_index(&self.db),
            PositionEncoding::Utf8,
        );
        items.function(function, None, data).unwrap()
    }

    /// Opens `code` as the editor file at `path`, which may be a virtual
    /// path such as console input, and completes at its cursor, with
    /// `fallback_dir` for a file without an anchor directory.
    pub fn complete_at_path(
        &mut self,
        path: FilePath,
        code: &str,
        fallback_dir: Option<&Path>,
    ) -> CompletionAnswer {
        let (text, offset) = split_cursor(code);
        let file = self.db.upsert_editor(path, text);
        let options = CompletionOptions {
            fallback_dir,
            ..options()
        };
        completions(&self.db, file, offset, None, &options)
    }

    /// Scans `project/` as the only workspace root until no requests remain.
    /// A `DESCRIPTION` there identifies a workspace package.
    pub fn scan_workspace(&mut self) {
        let mut scheduler = ScanScheduler::new();
        let root = self.project_dir();
        let mut requests = scheduler.set_workspace_paths(&mut self.db, &[root]);
        while let Some(request) = requests.pop() {
            let completed = request.run();
            requests.extend(scheduler.apply_scan_completed(&mut self.db, completed));
        }
    }

    fn complete_with(&mut self, name: &str, code: &str, trigger: Option<char>) -> CompletionAnswer {
        let (text, offset) = split_cursor(code);
        let file = self.open(name, &text);
        completions(&self.db, file, offset, trigger, &options())
    }
}

fn options() -> CompletionOptions<'static> {
    CompletionOptions {
        position_encoding: PositionEncoding::Utf8,
        fallback_dir: None,
    }
}

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn recognize_at(code: &str, trigger: Option<char>) -> Option<CompletionContext> {
    let (text, offset) = split_cursor(code);
    let mut db = OakDatabase::new();
    let file = db.upsert_editor(FilePath::from_url(&file_url()), text);
    recognize(&db, file, offset, trigger)
}

fn split_cursor(code: &str) -> (String, TextSize) {
    let Some(offset) = code.find(CURSOR) else {
        panic!("no cursor in {code:?}");
    };
    let text = code.replacen(CURSOR, "", 1);
    (text, TextSize::from(offset as u32))
}

fn file_url() -> Url {
    // `Url::to_file_path()` on Windows requires a drive letter.
    if cfg!(windows) {
        Url::parse("file:///C:/project/R/test.R").unwrap()
    } else {
        Url::parse("file:///project/R/test.R").unwrap()
    }
}

pub fn context(
    kind: ContextKind,
    at: u32,
    typed: Option<TypedText>,
    name: NameUsage,
) -> Option<CompletionContext> {
    Some(CompletionContext {
        callee_unsettled: false,
        kind,
        cursor: CursorFacts {
            offset: offset(at),
            typed,
            name,
        },
    })
}

pub fn range(start: u32, end: u32) -> TextRange {
    TextRange::new(TextSize::from(start), TextSize::from(end))
}

pub fn offset(offset: u32) -> TextSize {
    TextSize::from(offset)
}

pub fn typed(start: u32, text: &str) -> Option<TypedText> {
    quoted_typed(start, text, text)
}

/// Typed text `text` of a backquoted name, which spells `name`.
pub fn quoted_typed(start: u32, text: &str, name: &str) -> Option<TypedText> {
    Some(TypedText {
        range: range(start, start + text.len() as u32),
        text: text.to_string(),
        name: name.to_string(),
    })
}

pub fn no_name(at: u32, reference: Reference) -> NameUsage {
    NameUsage {
        text: String::new(),
        range: range(at, at),
        reference,
        arguments: ArgumentsStatus::Absent,
        cursor_at_end: true,
    }
}

pub fn name(
    text: &str,
    start: u32,
    reference: Reference,
    arguments: ArgumentsStatus,
    cursor_at_end: bool,
) -> NameUsage {
    NameUsage {
        text: text.to_string(),
        range: range(start, start + text.len() as u32),
        reference,
        arguments,
        cursor_at_end,
    }
}

/// The usage of the existing backquoted name `text`, written over
/// `start..end` with its backquotes.
pub fn quoted_name(
    text: &str,
    start: u32,
    end: u32,
    reference: Reference,
    cursor_at_end: bool,
) -> NameUsage {
    NameUsage {
        text: text.to_string(),
        range: range(start, end),
        reference,
        arguments: ArgumentsStatus::Absent,
        cursor_at_end,
    }
}

pub fn general(
    call: Option<CallSite>,
    subset: Option<SubsetSite>,
    pipe: Option<PipeSite>,
    names: bool,
) -> ContextKind {
    ContextKind::General(GeneralContext {
        call,
        subset,
        pipe,
        names,
    })
}

pub fn pipe(root: &str, call_receives_root: bool) -> Option<PipeSite> {
    Some(PipeSite {
        root: root.to_string(),
        call_receives_root,
    })
}

pub fn argument(name: Option<&str>, value: Option<&str>, start: u32, end: u32) -> CallArgument {
    CallArgument {
        name: name.map(str::to_string),
        value: value.map(str::to_string),
        range: range(start, end),
    }
}

/// The topic [`oak_ide::call_site()`] parses from a bare callee `name`.
pub fn bare_topic(name: &str) -> Option<CalleeTopic> {
    Some(CalleeTopic {
        name: name.to_string(),
        written_package: None,
    })
}
