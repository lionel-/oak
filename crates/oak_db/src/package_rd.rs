//! Saved Rd files of workspace packages and topic lookup by alias.
//!
//! `oak_scan` records the path and revision of each Rd topic directly under a
//! workspace package's `man/` and of each local macro file under `man/macros/`
//! or `help/macros/`, for hosts that opt in to indexing them. Contents are
//! read lazily from disk as raw bytes, even when an editor buffer is open for
//! the file, because help describes the saved documentation.
//!
//! The first read of an indexed file records a digest of its bytes next to
//! the aliases parsed from them. Bytes evicted from the cache and read again
//! are served only if they match that digest, so a topic selected by alias
//! always comes with the bytes that declared the alias.

use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::io;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use aether_path::FilePath;
use rustc_hash::FxHashMap;
use salsa::Setter;

use crate::file_revision::report_untracked_if_zero;
use crate::FileRevision;
use crate::Package;
use crate::SourceDb;

/// A saved Rd file as listed from disk: its path and the revision `oak_scan`
/// recorded for it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RdFile {
    pub path: FilePath,
    pub revision: FileRevision,
}

/// An Rd file indexed in a package by [`Package::set_rd_files()`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IndexedRdFile {
    file: RdFile,
    /// Assigned when the file enters the package's list with this path and
    /// revision, and kept while later listings report both unchanged. A file
    /// that is removed and listed again gets a new observation, so it is read
    /// again even if its mtime was restored.
    observation: u64,
}

/// The saved Rd topic selected for a symbol by [`Package::rd_topic()`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RdTopicLookup {
    Found(RdTopic),
    /// No indexed topic has the alias or the file name.
    NotFound,
    /// The selected file can't be read, or no longer has the bytes that were
    /// indexed. This happens after a save or deletion that the watcher hasn't
    /// reported yet. Lookup selects again once the watcher update is
    /// processed. Other packages shouldn't be searched in the meantime.
    Unavailable,
}

/// A selected topic with the bytes its aliases were parsed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdTopic {
    pub path: FilePath,
    pub bytes: Arc<[u8]>,
}

impl IndexedRdFile {
    pub fn path(&self) -> &FilePath {
        &self.file.path
    }

    pub fn file(&self) -> &RdFile {
        &self.file
    }

    /// The bytes first read for this file since it was indexed. `None` when
    /// the file can't be read, or when the bytes were evicted from the cache
    /// and the file now has other contents.
    ///
    /// An edit that preserves the file's mtime, without an observed removal,
    /// keeps the file's index entry. The previous bytes then stay in use while
    /// cached, and the file becomes unavailable once they are evicted, until a
    /// listing reports a new mtime or the file's removal.
    pub fn bytes(&self, db: &dyn SourceDb) -> Option<Arc<[u8]>> {
        let key = self.key(db);
        let contents = rd_contents(db, key).as_ref()?;
        let bytes = rd_bytes(db, key).clone()?;
        (digest(&bytes) == contents.digest).then_some(bytes)
    }

    /// The literal top-level aliases of the file, parsed once per index entry.
    /// See [`oak_package_metadata::rd::aliases()`].
    fn aliases<'db>(&self, db: &'db dyn SourceDb) -> &'db [String] {
        rd_contents(db, self.key(db))
            .as_ref()
            .map_or(&[], |contents| contents.aliases.as_slice())
    }

    fn key<'db>(&self, db: &'db dyn SourceDb) -> RdKey<'db> {
        RdKey::new(
            db,
            self.file.path.clone(),
            self.file.revision,
            self.observation,
        )
    }
}

/// Keys the per-file queries by value, so a rescan or watcher update that
/// keeps a file's index entry reuses its cached reads and aliases.
#[salsa::interned(debug)]
struct RdKey<'db> {
    #[returns(ref)]
    path: FilePath,
    revision: FileRevision,
    observation: u64,
}

/// `lru` bounds the bytes kept for a package whose aliases were all parsed.
/// Evicting a value keeps its dependency record, so [`rd_contents()`] stays
/// valid without a re-read.
#[salsa::tracked(lru = 128)]
fn rd_bytes<'db>(db: &'db dyn SourceDb, rd: RdKey<'db>) -> Option<Arc<[u8]>> {
    report_untracked_if_zero(db, *rd.revision(db));

    let path = rd.path(db).as_path()?;
    match db.read(path) {
        Ok(bytes) => Some(Arc::from(bytes)),
        // A deletion that the watcher hasn't reported yet.
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            log::error!("Failed to read `{path}`: {err:?}");
            None
        },
    }
}

/// The aliases and digest of the same read of a file.
#[derive(Debug, PartialEq, Eq)]
struct RdContents {
    aliases: Vec<String>,
    digest: u64,
}

#[salsa::tracked(returns(ref))]
fn rd_contents<'db>(db: &'db dyn SourceDb, rd: RdKey<'db>) -> Option<RdContents> {
    let bytes = rd_bytes(db, rd).clone()?;
    Some(RdContents {
        aliases: oak_package_metadata::rd::aliases(&bytes),
        digest: digest(&bytes),
    })
}

fn digest(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Indexed Rd files. Hosts that don't opt in leave both lists empty, as do
/// library packages.
impl Package {
    /// Rd topics directly under `man/`, sorted like pkgload's `rd_files()`:
    /// see [`sort_topics()`].
    pub fn rd_topics<Db: ?Sized + salsa::Database>(self, db: &Db) -> &[IndexedRdFile] {
        self.rd_topic_files(db)
    }

    /// Local Rd macro files under `man/macros/` and `help/macros/`, sorted by
    /// path.
    pub fn rd_macros<Db: ?Sized + salsa::Database>(self, db: &Db) -> &[IndexedRdFile] {
        self.rd_macro_files(db)
    }

    /// Replace the indexed topics and local macro files with those listed from
    /// disk, sorting them and keeping one entry per path. A file listed with
    /// the path and revision of a current entry keeps that entry, and its
    /// cached reads. Other files get new entries.
    ///
    /// Unchanged lists aren't written, because Salsa advances the revision on
    /// every input write. Call it only through `oak_scan`, whose classifier
    /// decides which files belong in each list.
    pub fn set_rd_files<Db: ?Sized + salsa::Database>(
        self,
        db: &mut Db,
        topics: Vec<RdFile>,
        macros: Vec<RdFile>,
    ) {
        let topics = index_files(self.rd_topic_files(db), sort_topics(topics));
        if topics != *self.rd_topic_files(db) {
            self.set_rd_topic_files(db).to(topics);
        }
        let macros = index_files(self.rd_macro_files(db), sort_macros(macros));
        if macros != *self.rd_macro_files(db) {
            self.set_rd_macro_files(db).to(macros);
        }
    }

    /// The Rd topic documenting `topic`, looked up like pkgload's `dev_help()`
    /// for a symbol. The last topic in [`Self::rd_topics()`] order with a
    /// literal top-level `\alias{topic}` wins. Without one, the topic file
    /// named exactly `<topic>.Rd` is selected.
    ///
    /// The first call after the topic list changes reads and parses every
    /// topic whose entry isn't already cached. Later calls read at most the
    /// selected file, when its bytes were evicted.
    pub fn rd_topic(self, db: &dyn SourceDb, topic: &str) -> RdTopicLookup {
        let topics = self.rd_topics(db);
        let selected = match self.rd_alias_index(db).get(topic) {
            Some(&position) => topics.get(position),
            None => {
                let file_name = format!("{topic}.Rd");
                topics
                    .iter()
                    .find(|file| file.path().file_name().as_deref() == Some(file_name.as_str()))
            },
        };
        let Some(file) = selected else {
            return RdTopicLookup::NotFound;
        };
        match file.bytes(db) {
            Some(bytes) => RdTopicLookup::Found(RdTopic {
                path: file.path().clone(),
                bytes,
            }),
            None => RdTopicLookup::Unavailable,
        }
    }
}

#[salsa::tracked]
impl Package {
    /// Each alias mapped to the position in [`Self::rd_topics()`] of the last
    /// topic declaring it.
    #[salsa::tracked(returns(ref))]
    fn rd_alias_index(self, db: &dyn SourceDb) -> FxHashMap<String, usize> {
        let mut index = FxHashMap::default();
        for (position, file) in self.rd_topics(db).iter().enumerate() {
            for alias in file.aliases(db) {
                index.insert(alias.clone(), position);
            }
        }
        index
    }
}

/// Source of [`IndexedRdFile::observation`]. Process-wide, so observations are
/// never reused.
static NEXT_OBSERVATION: AtomicU64 = AtomicU64::new(1);

/// Index sorted `files`, reusing the entries of `current` with the same path
/// and revision.
fn index_files(current: &[IndexedRdFile], files: Vec<RdFile>) -> Vec<IndexedRdFile> {
    let current: FxHashMap<&RdFile, u64> = current
        .iter()
        .map(|entry| (&entry.file, entry.observation))
        .collect();
    files
        .into_iter()
        .map(|file| {
            let observation = current
                .get(&file)
                .copied()
                .unwrap_or_else(|| NEXT_OBSERVATION.fetch_add(1, Ordering::Relaxed));
            IndexedRdFile { file, observation }
        })
        .collect()
}

/// Sort topics like pkgload's `rd_files()`, which orders by `tolower()` of the
/// name and then by name, with `LC_COLLATE=C`. Names compare as UTF-8 bytes,
/// lowercased with Unicode's simple mapping as `tolower()` does in a UTF-8
/// `LC_CTYPE`. In other locales R lowercases only ASCII, so the order can
/// differ for names outside R's portable set `[A-Za-z0-9._-]`. Paths break
/// remaining ties, and duplicate paths are dropped.
fn sort_topics(mut files: Vec<RdFile>) -> Vec<RdFile> {
    files.sort_by_cached_key(|file| {
        let name = file.path.file_name().unwrap_or_default().into_owned();
        let folded: String = name
            .chars()
            .flat_map(|char| char.to_lowercase().take(1))
            .collect();
        let path = file.path.as_path().map(|path| path.to_path_buf());
        (folded, name, path)
    });
    files.dedup_by(|a, b| a.path == b.path);
    files
}

fn sort_macros(mut files: Vec<RdFile>) -> Vec<RdFile> {
    files.sort_by_cached_key(|file| file.path.as_path().map(|path| path.to_path_buf()));
    files.dedup_by(|a, b| a.path == b.path);
    files
}
