//! Why a read, a search or a grok has no answer.
//!
//! What a caller can do about a failure is its variant: name something else
//! ([`NotFound`](Error::NotFound)), get permission, ask in a form tilth
//! takes, or look at the system's own error.

use std::path::{Path, PathBuf};
use std::{fs, io};

use thiserror::Error;
use tilth_core::{shown, TilthError};

use crate::format::noun;

/// Why a query failed. Its `Display` is what the user reads.
#[derive(Debug, Error)]
pub enum Error {
    /// Nothing is at `path`, which may also be the name of a symbol.
    #[error("not found: {}{}", shown::path(path), did_you_mean(suggestion.as_deref()))]
    NotFound {
        path: PathBuf,
        suggestion: Option<String>,
    },
    /// The file at `path` has no definition around `line`.
    #[error(
        "not found: {} — did you mean: no definition encloses line {line}",
        shown::path(path)
    )]
    NoDefinitionAt { path: PathBuf, line: u32 },
    /// `name` is defined in a file whose language has no grammar, so the lines
    /// of the definition are unknown.
    #[error(
        "parse error in {}: definition match for `{name}` had no def_range",
        shown::path(path)
    )]
    NoGrammar { path: PathBuf, name: String },
    #[error("{} [permission denied]", shown::path(path))]
    PermissionDenied { path: PathBuf },
    #[error("invalid query \"{query}\": {reason}")]
    InvalidQuery { query: String, reason: QueryFault },
    /// A `section` that names no lines of the file.
    #[error("invalid section \"{section}\": {reason}")]
    InvalidSection {
        section: String,
        reason: SectionFault,
    },
    #[error("{}: {source}", shown::path(path))]
    Io { path: PathBuf, source: io::Error },
}

/// Why a query cannot be answered as it was asked.
#[derive(Debug, Error)]
pub enum QueryFault {
    /// It is no regex or glob, in the words of that syntax's parser.
    #[error("{0}")]
    Syntax(String),
    #[error("names no symbol")]
    NoName,
    #[error("a search takes at most {most} names, got {given}")]
    TooManyNames { most: usize, given: usize },
    #[error("not a code file — grok needs source code")]
    NotCode,
    #[error("file too large for grok ({bytes}B > {cap}B cap) — use tilth_search \"<symbol>\" for matches in this file")]
    TooLarge { bytes: u64, cap: u64 },
    #[error("binary or non-text file (null bytes in first 512B) — grok needs source; use tilth_search \"<symbol>\" for matches in this file")]
    Binary,
}

/// Why a section names no lines.
#[derive(Debug, Error)]
pub enum SectionFault {
    #[error("at least one range is required")]
    Missing,
    #[error("expected a line range \"start-end\" (e.g. \"45-89\"), a line number (e.g. \"45\") or a heading (e.g. \"## Architecture\")")]
    Malformed,
    /// The file has no such heading; `closest` are the ones most like it.
    #[error("heading not found in file{}", closest_matches(closest))]
    NoHeading { closest: Vec<String> },
    #[error("starts past the end of the file, which has {lines} {}", noun(*lines, "line", "lines"))]
    PastEnd { lines: usize },
}

fn did_you_mean(suggestion: Option<&str>) -> String {
    suggestion.map_or_else(String::new, |s| format!(" — did you mean: {s}"))
}

fn closest_matches(headings: &[String]) -> String {
    if headings.is_empty() {
        String::new()
    } else {
        format!(". Closest matches:\n  {}", headings.join("\n  "))
    }
}

impl Error {
    /// The error for an I/O failure on `path`: the one mapping from an I/O
    /// error's kind to what tilth reports. `suggest` names a similar path,
    /// and is called only when `path` is missing.
    pub(crate) fn from_io(
        path: &Path,
        source: io::Error,
        suggest: impl FnOnce() -> Option<String>,
    ) -> Self {
        let path = path.to_path_buf();
        match source.kind() {
            io::ErrorKind::NotFound => Self::NotFound {
                path,
                suggestion: suggest(),
            },
            io::ErrorKind::PermissionDenied => Self::PermissionDenied { path },
            _ => Self::Io { path, source },
        }
    }

    /// The code a command line that failed so ends with.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::NotFound { .. } | Self::NoDefinitionAt { .. } | Self::Io { .. } => 2,
            Self::InvalidQuery { .. } | Self::InvalidSection { .. } | Self::NoGrammar { .. } => 3,
            Self::PermissionDenied { .. } => 4,
        }
    }
}

/// The error a read reports for an I/O failure on `path`, so a read fails
/// the same way whichever step hit the error, as does a file that a diff
/// compares. A missing path names a similar one.
pub(crate) fn path_error(path: &Path, source: io::Error) -> Error {
    Error::from_io(path, source, || suggest_similar(path))
}

/// Suggest a similar file name from the parent directory (edit distance),
/// as [`shown::path`] prints it.
pub(crate) fn suggest_similar(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let name = path.file_name()?.to_str()?;
    let entries = fs::read_dir(parent).ok()?;

    let mut best: Option<(usize, String)> = None;
    for entry in entries.flatten() {
        let candidate = entry.file_name();
        #[expect(
            clippy::disallowed_methods,
            reason = "by design: an edit distance needs text; the name prints through `shown::path`"
        )]
        let candidate = candidate.to_string_lossy();
        let dist = edit_distance(name, &candidate);
        if dist <= 3 {
            match &best {
                Some((d, _)) if dist < *d => best = Some((dist, candidate.into_owned())),
                None => best = Some((dist, candidate.into_owned())),
                _ => {}
            }
        }
    }
    best.map(|(_, name)| shown::path(&name).to_string())
}

/// Levenshtein distance over Unicode scalar values.
///
/// Wraps `strsim::levenshtein`, which iterates `.chars()` so a single CJK
/// or emoji glyph counts as one edit unit (not 3-4 bytes). Used by both
/// filename suggestion (`suggest_similar`) and heading suggestion
/// (`suggest_headings`).
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    strsim::levenshtein(a, b)
}

/// The library's failures. An I/O error stays one, whatever its kind: only
/// `--deps` meets one, and it reports a missing file in the system's words.
impl From<TilthError> for Error {
    fn from(error: TilthError) -> Self {
        match error {
            TilthError::InvalidQuery { query, reason } => Self::InvalidQuery {
                query,
                reason: QueryFault::Syntax(reason),
            },
            TilthError::IoError { path, source } => Self::Io { path, source },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use tilth_core::cache::OutlineCache;
    use tilth_core::{BloomFilterCache, Walk, WalkConfig};

    use super::*;
    use crate::config::Config;
    use crate::scope::Scope;
    use crate::search::Names;
    use crate::{deps, grok, read, Flags};

    /// The size cap of a grok, well over any file here.
    const CAP: u64 = 1 << 20;

    /// A folder whose files each make some query fail.
    struct Project {
        dir: tempfile::TempDir,
    }

    impl Project {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            for (file, text) in [
                ("main.rs", "fn main() {}\n"),
                ("nul.rs", "fn nul() {}\0"),
                ("notes.md", "# Setup\n\n## Use\n"),
                ("Dockerfile", "FROM scratch\nfunction build() {\n"),
            ] {
                fs::write(dir.path().join(file), text).unwrap();
            }
            Self { dir }
        }

        fn path(&self, file: &str) -> PathBuf {
            self.dir.path().join(file)
        }

        /// `file` as a message names it.
        fn shown(&self, file: &str) -> String {
            shown::path(&self.path(file)).to_string()
        }

        fn query(&self, query: &str, section: Option<&str>) -> Error {
            let walk = Walk::new(self.dir.path(), WalkConfig::default());
            let flags = Flags {
                section,
                ..Flags::default()
            };
            crate::run(query, walk, flags, &OutlineCache::new()).unwrap_err()
        }

        fn grok(&self, target: &str, full_size_cap: u64) -> Error {
            let request = grok::Request {
                target: target.to_owned(),
                scope: Scope::Dir(self.dir.path().to_path_buf()),
                fallback: None,
                full: false,
                budget: None,
            };
            let config = Config {
                full_size_cap,
                ..Config::default()
            };
            grok::grok(&request, &BloomFilterCache::new(), config.walk, &config).unwrap_err()
        }
    }

    /// Check each error's words, and that it ends a command line with `code`.
    fn assert_says(code: u8, rows: impl IntoIterator<Item = (Error, String)>) {
        for (error, words) in rows {
            assert_eq!((error.to_string(), error.exit_code()), (words, code));
            assert_eq!(error.source().is_some(), matches!(error, Error::Io { .. }));
        }
    }

    #[test]
    fn what_is_not_there_exits_2() {
        let project = Project::new();
        let gone = deps::Request {
            path: project.path("gone.rs"),
            scope: project.dir.path().to_path_buf(),
            fallback: None,
            full: false,
            budget: None,
        };
        let no_file = fs::metadata(&gone.path).unwrap_err();
        let (mian, main) = (project.shown("./mian.rs"), project.shown("main.rs"));
        assert_says(
            2,
            [
                (
                    project.query("./mian.rs", None),
                    format!("not found: {mian} — did you mean: main.rs"),
                ),
                (
                    project.grok("nothing", CAP),
                    "not found: nothing".to_owned(),
                ),
                (
                    project.grok("main.rs:9", CAP),
                    format!("not found: {main} — did you mean: no definition encloses line 9"),
                ),
                (
                    deps::deps(&gone, &BloomFilterCache::new(), WalkConfig::default()).unwrap_err(),
                    format!("{}: {no_file}", project.shown("gone.rs")),
                ),
            ],
        );
    }

    #[test]
    fn a_query_tilth_cannot_answer_exits_3() {
        let project = Project::new();
        let regex = grep_regex::RegexMatcher::new("(").unwrap_err();
        let glob = globset::Glob::new("*.{rs").unwrap_err();
        let file = |file| format!("invalid query \"{}\"", project.shown(file));
        let search = "use tilth_search \"<symbol>\" for matches in this file";
        assert_says(
            3,
            [
                (
                    project.query("/(/", None),
                    format!("invalid query \"(\": {regex}"),
                ),
                (
                    project.query("*.{rs", None),
                    format!("invalid query \"*.{{rs\": {glob}"),
                ),
                (
                    Names::parse(",").unwrap_err(),
                    "invalid query \",\": names no symbol".to_owned(),
                ),
                (
                    project.query("a,b,c,d,e,f", None),
                    "invalid query \"a,b,c,d,e,f\": a search takes at most 5 names, got 6"
                        .to_owned(),
                ),
                (
                    project.grok("notes.md:1", CAP),
                    file("notes.md") + ": not a code file — grok needs source code",
                ),
                (
                    project.grok("main.rs:1", 4),
                    file("main.rs") + ": file too large for grok (13B > 4B cap) — " + search,
                ),
                (
                    project.grok("nul.rs:1", CAP),
                    file("nul.rs")
                        + ": binary or non-text file (null bytes in first 512B) — grok needs source; "
                        + search,
                ),
                (
                    project.grok("build", CAP),
                    format!(
                        "parse error in {}: definition match for `build` had no def_range",
                        project.shown("Dockerfile")
                    ),
                ),
            ],
        );
    }

    #[test]
    fn a_section_that_names_no_lines_exits_3() {
        let project = Project::new();
        let no_ranges = read::Request::One {
            path: project.path("main.rs"),
            show: read::Show::Sections {
                ranges: Vec::new(),
                anchors: false,
            },
            budget: None,
        };
        let rows = [
            (
                read::read(&no_ranges, &OutlineCache::new()).unwrap_err(),
                "\"\": at least one range is required",
            ),
            (
                project.query("main.rs", Some("2-1")),
                "\"2-1\": expected a line range \"start-end\" (e.g. \"45-89\"), a line number \
                 (e.g. \"45\") or a heading (e.g. \"## Architecture\")",
            ),
            (
                project.query("main.rs", Some("## Setup")),
                "\"## Setup\": heading not found in file",
            ),
            (
                project.query("notes.md", Some("# Setpu")),
                "\"# Setpu\": heading not found in file. Closest matches:\n  # Setup\n  ## Use",
            ),
            (
                project.query("main.rs", Some("5")),
                "\"5\": starts past the end of the file, which has 1 line",
            ),
        ];
        assert_says(
            3,
            rows.map(|(error, words)| (error, format!("invalid section {words}"))),
        );
    }

    /// A missing path is `NotFound` with the suggestion, asked for only
    /// then; a refused one is `PermissionDenied`; any other failure keeps
    /// its I/O error.
    #[test]
    fn an_io_error_maps_by_its_kind() {
        let path = Path::new("src/mian.rs");
        let suggest = || Some("src/main.rs".to_string());
        let error = |kind| io::Error::from(kind);

        let missing = Error::from_io(path, error(io::ErrorKind::NotFound), suggest);
        assert_eq!(
            missing.to_string(),
            "not found: src/mian.rs — did you mean: src/main.rs"
        );
        let missing = Error::from_io(path, error(io::ErrorKind::NotFound), || None);
        assert_eq!(missing.to_string(), "not found: src/mian.rs");

        let unasked = || -> Option<String> { panic!("a suggestion for a path that exists") };
        let denied = Error::from_io(path, error(io::ErrorKind::PermissionDenied), unasked);
        assert_eq!(denied.to_string(), "src/mian.rs [permission denied]");
        assert_eq!(denied.exit_code(), 4);
        let other = Error::from_io(path, error(io::ErrorKind::InvalidData), unasked);
        assert_eq!(other.to_string(), "src/mian.rs: invalid data");
        assert_eq!(other.exit_code(), 2);
    }

    /// Filename and heading suggestion rely on Unicode-scalar-level edit
    /// distance, not byte-level — locks in the contract `strsim::levenshtein`
    /// provides via its char-iterating wrapper. If `strsim` ever switches
    /// to a byte-level distance, this test fails loudly.
    #[test]
    fn edit_distance_is_unicode_aware() {
        // 设置 (Settings) and 設定 (Configuration) — different chars,
        // each one Unicode scalar. Distance should be 2, not 6.
        assert_eq!(edit_distance("设置", "設定"), 2);
        // emoji single-scalar: 🦀 vs 🐙 = distance 1.
        assert_eq!(edit_distance("🦀", "🐙"), 1);
        // ASCII baseline still works.
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }
}
