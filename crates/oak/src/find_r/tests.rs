use std::path::PathBuf;

use super::FoundR;
use super::RSource;
use super::find_r;

#[test]
fn test_option_wins_even_when_missing() {
    let configured = PathBuf::from("/does/not/exist/R");
    assert_eq!(
        find_r(Some(configured.clone())),
        Some(FoundR {
            path: configured,
            source: RSource::Option,
        })
    );
}
