//! What the library itself raises: a query it cannot use, or a file it
//! cannot read.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Why this crate could not answer.
#[derive(Debug, Error)]
pub enum TilthError {
    /// The query is not usable: a walk's glob that does not parse.
    #[error("invalid query \"{query}\": {reason}")]
    InvalidQuery {
        /// The glob as given.
        query: String,
        /// Why it does not parse.
        reason: String,
    },
    /// The file or directory at `path` could not be read. `source.kind()`
    /// tells a missing one from one the process may not read.
    #[error("{}: {source}", crate::shown::path(path))]
    IoError {
        /// The file or directory.
        path: PathBuf,
        /// The system's error.
        source: io::Error,
    },
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::path::Path;

    use super::*;
    use crate::{BloomFilterCache, Walk, WalkConfig, analyze_deps};

    #[test]
    fn a_glob_that_does_not_parse_is_an_invalid_query() {
        let walk = Walk {
            glob: Some("*.{rs"),
            ..Walk::new(Path::new("."), WalkConfig::default())
        };
        let error = crate::search::walk::walk_builder(walk).unwrap_err();
        let said = "invalid query \"*.{rs\": invalid glob: ";
        assert!(error.to_string().starts_with(said), "{error}");
        assert!(error.source().is_none());
    }

    #[test]
    fn a_file_that_is_not_there_carries_the_system_s_error() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone.rs");
        let bloom = BloomFilterCache::new();
        let error = analyze_deps(&gone, dir.path(), &bloom, WalkConfig::default()).unwrap_err();
        let source = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(source.kind(), io::ErrorKind::NotFound);
        let words = format!("{}: {source}", crate::shown::path(&gone));
        assert_eq!(error.to_string(), words);
    }
}
