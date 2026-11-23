//! Quoting R names for insertion. The same rules as `harp::syntax`, which Oak
//! can't depend on because `harp` talks to R.

use std::sync::LazyLock;

use regex::Regex;

/// Syntactic R identifiers, without the reserved word and dot-digit checks.
/// Matches the identifier characters of R's `gram.y`.
static RE_SYNTACTIC_IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| {
    match Regex::new(r"^[\p{L}\p{Nl}.][\p{L}\p{Nl}\p{Mn}\p{Mc}\p{Nd}\p{Pc}.]*$") {
        Ok(regex) => regex,
        Err(err) => panic!("Invalid identifier regex: {err:?}"),
    }
});

/// Reserved words from R's `gram.y`, which always need backquotes. Sorted in
/// byte order for `binary_search()`.
pub(crate) const RESERVED_WORDS: &[&str] = &[
    "FALSE",
    "Inf",
    "NA",
    "NA_character_",
    "NA_complex_",
    "NA_integer_",
    "NA_real_",
    "NULL",
    "NaN",
    "TRUE",
    "break",
    "else",
    "for",
    "function",
    "if",
    "in",
    "next",
    "repeat",
    "while",
];

pub(crate) fn is_reserved_word(name: &str) -> bool {
    RESERVED_WORDS.binary_search(&name).is_ok()
}

/// Whether `name` needs no backquotes under the identifier rules shared with
/// `harp::syntax`. Reserved words and dot-digit prefixes require quoting.
pub fn is_valid_symbol(name: &str) -> bool {
    if name.is_empty() || is_reserved_word(name) {
        return false;
    }

    if !RE_SYNTACTIC_IDENTIFIER.is_match(name) {
        return false;
    }

    // `.0` and `.1e5` parse as numbers.
    let mut chars = name.chars();
    !(chars.next() == Some('.') && chars.next().is_some_and(|second| second.is_ascii_digit()))
}

pub fn sym_quote_invalid(name: &str) -> String {
    if is_valid_symbol(name) {
        name.to_string()
    } else {
        sym_quote(name)
    }
}

pub fn sym_quote(name: &str) -> String {
    format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
}

#[cfg(test)]
mod tests {
    use super::RESERVED_WORDS;
    use super::is_reserved_word;
    use super::is_valid_symbol;
    use super::sym_quote;
    use super::sym_quote_invalid;

    #[test]
    fn test_reserved_words_are_sorted() {
        let mut sorted = RESERVED_WORDS.to_vec();
        sorted.sort();
        assert_eq!(RESERVED_WORDS, sorted.as_slice());
    }

    #[test]
    fn test_reserved_words_are_invalid() {
        for word in RESERVED_WORDS {
            assert!(!is_valid_symbol(word));
            assert!(is_reserved_word(word));
        }
    }

    #[test]
    fn test_valid_symbols() {
        for name in [
            ".", "a", "Z", ".foo", "._1", "bar", "baz_baz", "quux.", "hunoz_", "...",
        ] {
            assert!(is_valid_symbol(name));
        }
    }

    #[test]
    fn test_invalid_symbols() {
        for name in ["", "1", ".1", "~", "!", "_", "_foo", "1foo"] {
            assert!(!is_valid_symbol(name));
        }
        for name in [".fo!o", "b&ar", "baz <- _baz", "~quux.", "h~unoz_"] {
            assert!(!is_valid_symbol(name));
        }
    }

    #[test]
    fn test_sym_quote() {
        assert_eq!(sym_quote("a b"), "`a b`");
        assert_eq!(sym_quote("a`b"), r"`a\`b`");
        assert_eq!(sym_quote(r"a\b"), r"`a\\b`");
        assert_eq!(sym_quote_invalid("ab"), "ab");
        assert_eq!(sym_quote_invalid("%>%"), "`%>%`");
    }
}
