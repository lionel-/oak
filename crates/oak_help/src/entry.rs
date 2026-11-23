use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::Path;
use std::path::PathBuf;

use crate::HelpCache;

pub(crate) const MANIFEST_FILENAME: &str = "manifest.tsv";

/// Cached help for one package build.
///
/// Borrows the [`crate::HelpCache`] it came from, whose shared lock on the
/// cache root keeps the entry files from being evicted while it lives.
#[derive(Debug, Clone)]
pub struct PackageHelp<'cache> {
    entry: Entry,
    cache: PhantomData<&'cache HelpCache>,
}

/// The cached result for one Rd file stem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Topic {
    /// The rendered HTML.
    Html(String),

    /// Rendering failed. The failure is reused until its cache entry is removed.
    Failed,

    /// No cached topic was found for this stem.
    Unknown,
}

impl<'cache> PackageHelp<'cache> {
    pub(crate) fn new(_cache: &'cache HelpCache, entry: Entry) -> Self {
        Self {
            entry,
            cache: PhantomData,
        }
    }

    /// Read the topic for an Rd file stem returned by [`crate::AliasIndex::stem()`].
    pub fn topic(&self, stem: &str) -> anyhow::Result<Topic> {
        match self.entry.status(stem) {
            None => Ok(Topic::Unknown),
            Some(Status::Html(file)) => {
                let path = self.entry.dir.join(file);
                let html = std::fs::read_to_string(&path).map_err(|err| {
                    anyhow::anyhow!(
                        "Can't read help topic '{path}': {err}",
                        path = path.display()
                    )
                })?;
                Ok(Topic::Html(html))
            },
            Some(Status::Failed(_)) => Ok(Topic::Failed),
        }
    }
}

/// A parsed help manifest and the directory containing its files, either
/// staged or cached.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    dir: PathBuf,
    topics: HashMap<String, Status>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    /// HTML file name relative to the entry directory.
    Html(String),

    Failed(String),
}

impl Entry {
    pub(crate) fn read(dir: PathBuf) -> anyhow::Result<Self> {
        let path = dir.join(MANIFEST_FILENAME);
        let contents = std::fs::read(&path).map_err(|err| {
            anyhow::anyhow!(
                "Can't read help manifest '{path}': {err}",
                path = path.display()
            )
        })?;
        let topics = parse_manifest(&String::from_utf8_lossy(&contents))?;
        Ok(Self { dir, topics })
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn statuses(&self) -> impl Iterator<Item = (&str, &Status)> {
        self.topics
            .iter()
            .map(|(stem, status)| (stem.as_str(), status))
    }

    pub(crate) fn status(&self, stem: &str) -> Option<&Status> {
        self.topics.get(stem)
    }
}

/// If topics in different `man/` subdirectories have the same stem, keep the
/// first manifest entry for that stem.
fn parse_manifest(contents: &str) -> anyhow::Result<HashMap<String, Status>> {
    let mut topics = HashMap::new();

    for line in contents.lines() {
        let mut fields = line.splitn(3, '\t');
        let kind = fields.next().unwrap_or_default();
        let stem = fields.next();
        let value = fields.next();

        let (stem, status) = match (kind, stem, value) {
            ("html", Some(stem), Some(file)) if is_generated_file_name(file) => {
                (stem, Status::Html(file.to_string()))
            },
            ("failed", Some(stem), Some(message)) => (stem, Status::Failed(message.to_string())),
            _ => return Err(anyhow::anyhow!("Malformed help manifest line: {line:?}")),
        };

        topics.entry(stem.to_string()).or_insert(status);
    }

    Ok(topics)
}

/// The render script names HTML files `<digits>.html`. Accepting only those
/// keeps a manifest from naming a path outside the entry directory.
fn is_generated_file_name(file: &str) -> bool {
    file.strip_suffix(".html").is_some_and(|number| {
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::entry::Status;
    use crate::entry::parse_manifest;

    #[test]
    fn test_parse_manifest() {
        let topics = parse_manifest("html\tfilter\t1.html\nfailed\tbroken\tboom: oops\n").unwrap();

        let expected = HashMap::from([
            (String::from("filter"), Status::Html(String::from("1.html"))),
            (
                String::from("broken"),
                Status::Failed(String::from("boom: oops")),
            ),
        ]);
        assert_eq!(topics, expected);
    }

    #[test]
    fn test_parse_manifest_empty() {
        assert!(parse_manifest("").unwrap().is_empty());
    }

    #[test]
    fn test_parse_manifest_first_stem_wins() {
        let topics = parse_manifest("html\tSignals\t1.html\nhtml\tSignals\t2.html\n").unwrap();
        assert_eq!(topics["Signals"], Status::Html(String::from("1.html")));
    }

    #[test]
    fn test_parse_manifest_rejects_malformed_lines() {
        assert!(parse_manifest("html\tfilter\n").is_err());
        assert!(parse_manifest("unknown\tfilter\t1.html\n").is_err());
        assert!(parse_manifest("html\tfilter\t../1.html\n").is_err());
        assert!(parse_manifest("html\tfilter\tfilter.html\n").is_err());
        assert!(parse_manifest("html\tfilter\t.html\n").is_err());
    }
}
