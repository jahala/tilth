//! Why a read, a search, `--deps` or a grok has no answer.
//!
//! What a caller can do about a failure is its variant: name something else
//! ([`NotFound`](Error::NotFound)), get permission, ask in a form tilth
//! takes, or look at the system's own error.

use std::ffi::OsStr;
use std::iter::once;
use std::path::{Path, PathBuf};
use std::{fs, io};

use thiserror::Error;
use tilth_core::program::scope::split_qualified;
use tilth_core::program::shown;
use tilth_core::{TilthError, UnreadSide};

use crate::exit::Exit;
use crate::format::{names_phrase, noun, skipped_notes, unread_definitions_note};
use crate::types::Skipped;

/// Why a query failed. Its `Display` is what the user reads.
#[derive(Debug, Error)]
pub enum Error {
    /// Nothing is at `path`, which may also be the name of a symbol.
    #[error("not found: {}{}", shown::path(path), did_you_mean(suggestion.as_deref()))]
    NotFound {
        path: PathBuf,
        suggestion: Option<String>,
    },
    /// No file a search read under `scope` defines `query`, but the `skipped`
    /// ones hold its name.
    #[error(
        "not found in the files searched: {query}\n> {}{}",
        skipped_lines(query, skipped, scope),
        suggestion.as_ref().map_or_else(String::new, |s| format!("\ndid you mean: {s}"))
    )]
    NotSearched {
        query: String,
        skipped: Box<Skipped>,
        scope: PathBuf,
        suggestion: Option<String>,
    },
    /// The file at `path` has no definition around `line`, but for one on the
    /// side of a merge conflict that was not read.
    #[error("no definition encloses line {line} of {}{}", shown::path(path), unread_line(unread.as_slice()))]
    NoDefinitionAt {
        path: PathBuf,
        line: u32,
        unread: Option<UnreadSide>,
    },
    /// The language of the file at `path` has no grammar, so where its
    /// definitions start and end is unknown.
    #[error(
        "tilth has no grammar for the language of {}, so it cannot tell where a definition \
         there starts and ends. A search finds the name.",
        shown::path(path)
    )]
    NoGrammar { path: PathBuf },
    #[error("{} [permission denied]", shown::path(path))]
    PermissionDenied { path: PathBuf },
    /// A directory is at `path`, where the command takes a file.
    #[error("{} is a directory, not a file", shown::path(path))]
    IsDirectory { path: PathBuf },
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
    /// Names joined as a regex joins them, where a list of names is taken.
    #[error("callers are found by name, and commas list several: `{names}`")]
    NamesAsPattern { names: String },
    #[error(
        "read as /pattern/flags, `{unknown}` is no flag: the flags are {}",
        known.chars().map(String::from).collect::<Vec<_>>().join(", ")
    )]
    UnknownFlag { unknown: char, known: &'static str },
    #[error(
        "a query written /pattern/ is a regex, while --kind symbol, --kind callers \
         and --callers look for a name"
    )]
    PatternForName,
    #[error("not a code file — grok needs source code")]
    NotCode,
    #[error(
        "file too large for grok ({bytes}B > {cap}B cap) — use tilth_search \"<symbol>\" for matches in this file"
    )]
    TooLarge { bytes: u64, cap: u64 },
    #[error(
        "binary or non-text file (null bytes in first 512B) — grok needs source; use tilth_search \"<symbol>\" for matches in this file"
    )]
    Binary,
}

/// Why a section names no lines.
#[derive(Debug, Error)]
pub enum SectionFault {
    #[error("at least one range is required")]
    Missing,
    #[error(
        "expected a line range \"start-end\" (e.g. \"45-89\"), a line number (e.g. \"45\") or a heading (e.g. \"## Architecture\")"
    )]
    Malformed,
    /// The file has no such heading; `closest` are the ones most like it.
    #[error("heading not found in file{}", closest_matches(closest))]
    NoHeading { closest: Vec<String> },
    #[error("starts past the end of the file, which has {lines} {}", noun(*lines, "line", "lines"))]
    PastEnd { lines: u32 },
}

/// A quoted line for each kind of file in `skipped`, which hold `query`'s
/// name.
fn skipped_lines(query: &str, skipped: &Skipped, scope: &Path) -> String {
    let held = names_phrase([split_qualified(query).1]);
    skipped_notes(skipped, &held, scope).join("\n> ")
}

/// A quoted line on the unread `side`, if there is one, its file by name.
fn unread_line(side: &[UnreadSide]) -> String {
    let folder = side.first().and_then(|side| side.path.parent());
    folder
        .and_then(|folder| unread_definitions_note(side, folder))
        .map_or_else(String::new, |note| format!("\n> {note}"))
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
            // The second is a path that runs through a file.
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Self::NotFound {
                path,
                suggestion: suggest(),
            },
            io::ErrorKind::PermissionDenied => Self::PermissionDenied { path },
            _ => Self::Io { path, source },
        }
    }

    #[must_use]
    pub fn exit(&self) -> Exit {
        match self {
            Self::Io { .. } => Exit::Failed,
            Self::NotFound { .. } | Self::NotSearched { .. } | Self::NoDefinitionAt { .. } => {
                Exit::Missing
            }
            Self::InvalidSection { reason, .. } => reason.exit(),
            Self::InvalidQuery { reason, .. } => reason.exit(),
            Self::NoGrammar { .. } | Self::IsDirectory { .. } => Exit::Refused,
            Self::PermissionDenied { .. } => Exit::Denied,
        }
    }
}

impl QueryFault {
    fn exit(&self) -> Exit {
        match self {
            Self::Syntax(_)
            | Self::NoName
            | Self::TooManyNames { .. }
            | Self::NamesAsPattern { .. }
            | Self::UnknownFlag { .. }
            | Self::PatternForName
            | Self::NotCode
            | Self::TooLarge { .. }
            | Self::Binary => Exit::Refused,
        }
    }
}

impl SectionFault {
    fn exit(&self) -> Exit {
        match self {
            Self::Missing | Self::Malformed => Exit::Refused,
            Self::NoHeading { .. } | Self::PastEnd { .. } => Exit::Missing,
        }
    }
}

/// The error for an I/O failure on `path`, which the caller named: a read, a
/// diff, a grok and `--deps` all fail in these words, whichever step hit the
/// error. A missing path names a similar one.
pub(crate) fn path_error(path: &Path, source: io::Error) -> Error {
    Error::from_io(path, source, || meant(path))
}

/// What a caller that names the missing `path` probably means: lines of a
/// file, or a file of a similar name.
pub(crate) fn meant(path: &Path) -> Option<String> {
    lines_of_a_file(path).or_else(|| suggest_similar(path))
}

/// The read `path` asks for where it is a file with lines written after it, as
/// `main.rs:40-60` or, from a link, `main.rs#L40-L60`.
fn lines_of_a_file(path: &Path) -> Option<String> {
    let (file, lines) = path.file_name()?.to_str()?.rsplit_once([':', '#'])?;
    let lines = lines.replace('L', "");
    let is_range = lines.split('-').all(|line| line.parse::<u32>().is_ok());
    let is_file = is_range && path.with_file_name(file).is_file();
    is_file.then(|| format!("{} with section \"{lines}\"", shown::path(file)))
}

/// The name beside `path` most like its own, as [`shown::path`] prints it: at
/// most one edit away for every three characters, and three in all, so a short
/// name is not like every other. One written without an ending is also like
/// the names that have one.
pub(crate) fn suggest_similar(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let name = path.file_name()?.to_str()?;
    let entries = fs::read_dir(parent).ok()?;

    let letters = name.chars().count();
    // An edit for each letter would make any name of any other.
    let most = (letters / 3).clamp(1, 3).min(letters - 1);
    let has_ending = path.extension().is_some();
    let alike = entries.flatten().filter_map(|entry| {
        let candidate = entry.file_name();
        #[expect(
            clippy::disallowed_methods,
            reason = "by design: an edit distance needs text; the name prints through `shown::path`"
        )]
        let candidate = candidate.to_string_lossy().into_owned();
        let stem = Path::new(&candidate).file_stem().and_then(OsStr::to_str);
        let stem = stem.filter(|_| !has_ending);
        let distances = once(candidate.as_str()).chain(stem);
        let distance = distances.map(|like| edit_distance(name, like)).min()?;
        (distance <= most).then_some((distance, candidate))
    });
    let (_, name) = alike.min()?;
    Some(shown::path(&name).to_string())
}

/// Levenshtein distance over Unicode scalar values.
///
/// Wraps `strsim::levenshtein`, which iterates `.chars()` so a single CJK
/// or emoji glyph counts as one edit unit (not 3-4 bytes). Used by both
/// filename suggestion (`suggest_similar`) and heading suggestion
/// (`read::headings::closest`).
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    strsim::levenshtein(a, b)
}

/// The library's failures, a file it could not read worded as a read's.
impl From<TilthError> for Error {
    fn from(error: TilthError) -> Self {
        match error {
            TilthError::InvalidQuery { query, reason } => Self::InvalidQuery {
                query,
                reason: QueryFault::Syntax(reason),
            },
            TilthError::IoError { path, source } => path_error(&path, source),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use tilth_core::program::cache::OutlineCache;
    use tilth_core::{BloomFilterCache, Walk, WalkConfig};

    use super::*;
    use crate::config::Config;
    use crate::scope::Scope;
    use crate::search::Names;
    use crate::{Flags, deps, grok, read};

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

    /// Check each error's words, and that it ends a command line with `exit`.
    fn assert_says(exit: Exit, rows: impl IntoIterator<Item = (Error, String)>) {
        for (error, words) in rows {
            assert_eq!((error.to_string(), error.exit()), (words, exit));
            assert_eq!(error.source().is_some(), matches!(error, Error::Io { .. }));
        }
    }

    #[test]
    fn what_is_not_there_is_missing() {
        let project = Project::new();
        let gone = deps::Request {
            path: project.path("gone.rs"),
            scope: project.dir.path().to_path_buf(),
            fallback: None,
            full: false,
            budget: None,
        };
        let (mian, main) = (project.shown("./mian.rs"), project.shown("main.rs"));
        assert_says(
            Exit::Missing,
            [
                (
                    project.query("./mian.rs", None),
                    format!("not found: {mian} — did you mean: main.rs"),
                ),
                (
                    project.grok("nothing", CAP),
                    "not found: nothing".to_owned(),
                ),
                // A usage in a language without a grammar, and no definition.
                (project.grok("build", CAP), "not found: build".to_owned()),
                (
                    project.grok("main.rs:9", CAP),
                    format!("no definition encloses line 9 of {main}"),
                ),
                (
                    deps::deps(&gone, &BloomFilterCache::new(), WalkConfig::default()).unwrap_err(),
                    format!("not found: {}", project.shown("gone.rs")),
                ),
            ],
        );
    }

    #[test]
    fn a_query_tilth_cannot_answer_is_refused() {
        let project = Project::new();
        let regex = grep_regex::RegexMatcher::new("(").unwrap_err();
        let glob = globset::Glob::new("*.{rs").unwrap_err();
        let file = |file| format!("invalid query \"{}\"", project.shown(file));
        let no_grammar = format!(
            "tilth has no grammar for the language of {}, so it cannot tell where a definition \
             there starts and ends. A search finds the name.",
            project.shown("Dockerfile")
        );
        let by_line = project.shown("Dockerfile") + ":2";
        let folder = deps::Request {
            path: project.dir.path().to_path_buf(),
            scope: project.dir.path().to_path_buf(),
            fallback: None,
            full: false,
            budget: None,
        };
        let search = "use tilth_search \"<symbol>\" for matches in this file";
        assert_says(
            Exit::Refused,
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
                (project.grok(&by_line, CAP), no_grammar),
                (
                    deps::deps(&folder, &BloomFilterCache::new(), WalkConfig::default())
                        .unwrap_err(),
                    format!("{} is a directory, not a file", shown::path(&folder.path)),
                ),
            ],
        );
    }

    #[test]
    fn a_section_that_names_no_lines_is_refused_or_missing() {
        let project = Project::new();
        let no_ranges = read::Request::One {
            path: project.path("main.rs"),
            show: read::Show::Sections {
                ranges: Vec::new(),
                anchors: false,
            },
            budget: None,
        };
        let says = |(error, words): (Error, &str)| (error, format!("invalid section {words}"));
        let malformed = [
            (
                read::read(&no_ranges, &OutlineCache::new()).unwrap_err(),
                "\"\": at least one range is required",
            ),
            (
                project.query("main.rs", Some("2-1")),
                "\"2-1\": expected a line range \"start-end\" (e.g. \"45-89\"), a line number \
                 (e.g. \"45\") or a heading (e.g. \"## Architecture\")",
            ),
        ];
        assert_says(Exit::Refused, malformed.map(says));
        let absent = [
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
        assert_says(Exit::Missing, absent.map(says));
    }

    /// A name is like another when few of its letters differ, or only its
    /// missing ending; the first by name of two as like.
    #[test]
    fn a_similar_name_differs_in_few_of_its_letters() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["b.md", "go.mod", "reader.rs", "render.py", "render.rs"] {
            fs::write(dir.path().join(file), "").unwrap();
        }
        for (name, similar) in [
            ("raeder.rs", Some("reader.rs")),
            ("reader", Some("reader.rs")),
            ("rendr", Some("render.py")),
            ("go.mdo", Some("go.mod")),
            ("a.md", Some("b.md")),
            // Three edits from `b.md`, and nothing like it.
            ("a.rs", None),
            ("x", None),
            ("writer.rs", None),
        ] {
            let found = suggest_similar(&dir.path().join(name));
            assert_eq!(found.as_deref(), similar, "{name}");
        }
    }

    /// A missing path, or one that runs through a file, is `NotFound` with
    /// the suggestion, asked for only then; a refused one is
    /// `PermissionDenied`; any other failure keeps its I/O error.
    #[test]
    fn an_io_error_maps_by_its_kind() {
        let path = Path::new("src/mian.rs");
        let suggest = || Some("src/main.rs".to_string());
        let error = |kind| io::Error::from(kind);

        for kind in [io::ErrorKind::NotFound, io::ErrorKind::NotADirectory] {
            let missing = Error::from_io(path, error(kind), suggest);
            assert_eq!(
                missing.to_string(),
                "not found: src/mian.rs — did you mean: src/main.rs"
            );
        }
        let missing = Error::from_io(path, error(io::ErrorKind::NotFound), || None);
        assert_eq!(missing.to_string(), "not found: src/mian.rs");

        let unasked = || -> Option<String> { panic!("a suggestion for a path that exists") };
        let denied = Error::from_io(path, error(io::ErrorKind::PermissionDenied), unasked);
        assert_eq!(denied.to_string(), "src/mian.rs [permission denied]");
        assert_eq!(denied.exit(), Exit::Denied);
        let other = Error::from_io(path, error(io::ErrorKind::InvalidData), unasked);
        assert_eq!(other.to_string(), "src/mian.rs: invalid data");
        assert_eq!(other.exit(), Exit::Failed);
    }

    /// Filename and heading suggestion rely on Unicode-scalar-level edit
    /// distance, not byte-level — locks in the contract `strsim::levenshtein`
    /// provides via its char-iterating wrapper. If `strsim` ever switches
    /// to a byte-level distance, this test fails loudly.
    /// A missing path with lines after a file's name is a read of those lines.
    #[test]
    fn a_path_with_lines_after_it_means_a_section_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        let meant = |name: &str| meant(&dir.path().join(name));
        for (name, lines) in [
            ("main.rs#4-9", "4-9"),
            ("main.rs:4-9", "4-9"),
            ("main.rs:4", "4"),
            ("main.rs#L4-L9", "4-9"),
        ] {
            let read = format!("main.rs with section \"{lines}\"");
            assert_eq!(meant(name), Some(read), "{name}");
        }
        assert_eq!(meant("none.rs#4-9"), None);
        assert_eq!(meant("main.rs#usage"), None);
        assert_eq!(meant("mian.rs"), Some("main.rs".to_owned()));
    }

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
