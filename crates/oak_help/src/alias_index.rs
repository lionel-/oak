use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;

/// The aliases an installed package documents, read from `help/AnIndex`.
///
/// Maps each alias to its Rd file stem, not the Rd `\name{}` value. For example,
/// `base`'s `Log.Rd` has `\name{log}`, but its aliases map to `Log`.
///
/// R writes `AnIndex` in the locale of the installing session. Under a non-UTF-8
/// locale, it escapes non-ASCII aliases: "cafe" with an acute accent on the "e"
/// is stored as `caf<U+00E9>`, and a lookup of the real alias misses. The index
/// is read as is, without trying to decode those escapes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AliasIndex {
    stems: HashMap<String, String>,
}

impl AliasIndex {
    /// Read the alias index of the installed package at `package_dir`.
    ///
    /// A package without `help/AnIndex`, such as `translations`, has an empty
    /// index.
    pub fn read(package_dir: &Path) -> anyhow::Result<Self> {
        let path = package_dir.join("help").join("AnIndex");

        let contents = match std::fs::read(&path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(anyhow::anyhow!(
                    "Can't read alias index '{path}': {err}",
                    path = path.display()
                ));
            },
        };

        Ok(Self::parse(&String::from_utf8_lossy(&contents)))
    }

    /// Parse the contents of an `AnIndex` file.
    ///
    /// Each line holds an alias and a stem separated by a tab, with no quoting.
    /// Lines without a tab are skipped. If an alias appears more than once,
    /// the first occurrence wins, as in R's help lookup.
    fn parse(contents: &str) -> Self {
        let mut stems = HashMap::new();

        for line in contents.lines() {
            let Some((alias, stem)) = line.split_once('\t') else {
                continue;
            };
            stems
                .entry(alias.to_string())
                .or_insert_with(|| stem.to_string());
        }

        Self { stems }
    }

    /// The Rd file stem for `alias`, or `None` if the alias is absent.
    pub fn stem(&self, alias: &str) -> Option<&str> {
        self.stems.get(alias).map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.stems.is_empty()
    }

    /// All distinct Rd file stems in lexicographic order.
    pub fn stems(&self) -> impl Iterator<Item = &str> {
        let mut stems: Vec<&str> = self.stems.values().map(String::as_str).collect();
        stems.sort_unstable();
        stems.dedup();
        stems.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::AliasIndex;

    #[test]
    fn test_parse_maps_aliases_to_stems() {
        let index = AliasIndex::parse("log\tLog\nexp\tLog\nmean\tmean\n");
        assert_eq!(index.stem("log"), Some("Log"));
        assert_eq!(index.stem("exp"), Some("Log"));
        assert_eq!(index.stem("mean"), Some("mean"));
        assert_eq!(index.stem("Log"), None);
        assert_eq!(index.stems().collect::<Vec<_>>(), vec!["Log", "mean"]);
    }

    #[test]
    fn test_parse_empty() {
        let index = AliasIndex::parse("");
        assert!(index.is_empty());
        assert_eq!(index.stems().count(), 0);
    }

    #[test]
    fn test_parse_keeps_na_alias() {
        // `read.delim()` defaults would turn the `NA` alias into a missing value.
        let index = AliasIndex::parse("NA\tNA\nNA_integer_\tNA\n");
        assert_eq!(index.stem("NA"), Some("NA"));
        assert_eq!(index.stem("NA_integer_"), Some("NA"));
    }

    #[test]
    fn test_parse_first_stem_wins_and_skips_malformed_lines() {
        let index = AliasIndex::parse("foo\tfirst\nmalformed\nfoo\tsecond\n");
        assert_eq!(index.stem("foo"), Some("first"));
        assert_eq!(index.stem("malformed"), None);
    }

    #[test]
    fn test_read_missing_help_directory() {
        let dir = TempDir::new().unwrap();
        let index = AliasIndex::read(dir.path()).unwrap();
        assert!(index.is_empty());
    }

    #[test]
    fn test_read_empty_index() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("help")).unwrap();
        std::fs::write(dir.path().join("help").join("AnIndex"), "").unwrap();

        let index = AliasIndex::read(dir.path()).unwrap();
        assert!(index.is_empty());
    }

    #[test]
    fn test_read_index() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("help")).unwrap();
        std::fs::write(
            dir.path().join("help").join("AnIndex"),
            "filter\tfilter\nfilter.data.frame\tfilter\n",
        )
        .unwrap();

        let index = AliasIndex::read(dir.path()).unwrap();
        assert_eq!(index.stem("filter.data.frame"), Some("filter"));
    }
}
