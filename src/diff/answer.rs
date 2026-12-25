//! What a diff answers, as data: what `answer` read, which `format` prints
//! without reading anything.

use super::change::FileOverlay;
use super::warnings::Warning;

#[derive(Debug)]
pub(crate) struct CommitSummary {
    pub hash: String,
    /// Seconds since the Unix epoch. `None` where git can read no date.
    pub timestamp: Option<i64>,
    pub message: String,
    pub author: String,
    pub overlays: Vec<FileOverlay>,
}

/// What a diff answers, before it is printed.
#[derive(Debug)]
pub(crate) enum Answer {
    Nothing(Nothing),
    Overview {
        label: String,
        files: Vec<FileOverlay>,
        warnings: Vec<Warning>,
        /// The changed symbols whose lines show below the overview, as
        /// indexes of a file and of its symbol.
        expanded: Vec<(usize, usize)>,
    },
    File {
        file: FileOverlay,
        warnings: Vec<Warning>,
    },
    Function {
        file: FileOverlay,
        function: Function,
        /// Whether the new file is on disk, so its lines can be read there.
        on_disk: bool,
    },
    Log {
        range: String,
        commits: Vec<CommitSummary>,
        /// Seconds since the Unix epoch that each commit's age counts to.
        now: i64,
    },
}

/// Why a diff has nothing to show.
#[derive(Debug)]
pub(crate) enum Nothing {
    Changes,
    /// No change under the scope, as the caller wrote it.
    InScope(String),
    /// No change holds the search term.
    Matching(String),
    Commits,
}

/// The symbol a `file:function` scope names, as an index into the file's
/// symbol changes.
#[derive(Debug)]
pub(crate) enum Function {
    Found(usize),
    NotFound(String),
    Ambiguous { name: String, matches: Vec<usize> },
}
