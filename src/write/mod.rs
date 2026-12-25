//! `tilth_write`: the request the MCP door builds, [`write`], which does
//! every read and every write, and the printer, which reads nothing.

mod direct;
pub(crate) mod edit;
mod parse_check;
pub(crate) mod place;
pub(crate) mod print;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tilth_core::program::shown;
use tilth_core::{BloomFilterCache, WalkConfig};

use crate::anchor::{Anchor, LineHash};
use crate::error::Error;

use self::edit::{Edit, FileEdits};
use self::parse_check::ParseReport;
use self::place::{Boundary, Crossed, Named};
use crate::blast::Blast;
use crate::scope::ScopeError;
use crate::timeout::TimeLimit;

/// One `tilth_write` call.
pub(crate) struct Request {
    /// In the order of the call.
    pub(crate) entries: Vec<Result<Entry, Refused>>,
    pub(crate) call: Call,
}

/// What holds for every file of a call.
pub(crate) struct Call {
    pub(crate) boundary: Boundary,
    /// The server's root, when the call named no `root`: a relative path
    /// that lands in another worktree than it is warned about.
    pub(crate) server_root: Option<PathBuf>,
    /// The folder the callers of a file outside any package are searched in,
    /// or why there is none.
    pub(crate) callers_in: Result<PathBuf, ScopeError>,
    /// Show the lines each write removed and added.
    pub(crate) diff: bool,
}

/// One file of a call.
pub(crate) struct Entry {
    /// Absolute, and not resolved: what messages call the file.
    pub(crate) path: PathBuf,
    /// The path as the call gave it.
    pub(crate) given: String,
    /// What to do, or why that cannot be read.
    pub(crate) op: Result<Op, String>,
}

/// What an entry does to its file.
pub(crate) enum Op {
    /// Replace lines at hash anchors. Edits that cannot be read fail in
    /// their file's place among the hash edits.
    Hash(Result<Vec<Edit>, String>),
    /// Write the whole file. An existing one is refused unless `replace`.
    Overwrite { content: String, replace: bool },
    /// Add to the end of the file, or create it.
    Append { content: String },
}

/// An entry with no path to write to.
pub(crate) struct Refused {
    /// What the response calls it.
    pub(crate) label: String,
    pub(crate) reason: String,
}

/// What a call did, before it is printed. Each list is in the order of the
/// call.
pub(crate) struct Report {
    /// The files with hash edits.
    edits: Vec<Outcome>,
    /// The other files, and every entry refused before its edits were read.
    direct: Vec<Outcome>,
}

impl Report {
    /// Whether the call failed: no file was written or already held what
    /// was asked.
    pub(crate) fn is_error(&self) -> bool {
        self.edits
            .iter()
            .chain(&self.direct)
            .all(|outcome| matches!(outcome, Outcome::Failed { .. }))
    }
}

/// What became of one file.
#[derive(Debug)]
enum Outcome {
    Written {
        /// Where the write landed, resolved after it.
        path: PathBuf,
        said: Said,
        echo: Echo,
        parse: Option<ParseReport>,
        blast: Option<Box<Blast>>,
        crossed: Option<Crossed>,
    },
    /// The file already held what was asked, so nothing was written.
    Unchanged {
        path: PathBuf,
        asked: Asked,
        /// The lines asked for, as the file holds them.
        lines: Vec<Lines>,
        crossed: Option<Crossed>,
    },
    Failed {
        /// What the response calls the file.
        label: String,
        error: WriteError,
    },
}

impl Outcome {
    /// The write to `path` failed.
    fn failed(path: &Path, error: WriteError) -> Self {
        Self::Failed {
            label: shown::path(path).to_string(),
            error,
        }
    }

    const fn crossed(&self) -> Option<&Crossed> {
        match self {
            Self::Written { crossed, .. } | Self::Unchanged { crossed, .. } => crossed.as_ref(),
            Self::Failed { .. } => None,
        }
    }
}

/// What a write did to its file.
#[derive(Debug)]
enum Said {
    Created(Size),
    Replaced(Size),
    Appended {
        bytes: usize,
        /// `None` for a binary file, which has no lines to number.
        tail: Option<Tail>,
    },
    /// In line order.
    Edited(Vec<Span>),
}

/// The size of a whole file's content.
#[derive(Debug)]
struct Size {
    bytes: usize,
    lines: usize,
}

/// The lines at the end of a file that an append wrote, or wrote on to.
#[derive(Debug)]
struct Tail {
    lines: usize,
    /// The lines of the whole file.
    total: usize,
}

/// The lines one edit replaced, by their numbers before the edits, and the
/// size of what it put there.
#[derive(Debug)]
struct Span {
    start: u32,
    end: u32,
    new: Size,
}

/// What a file that is unchanged was asked to hold.
#[derive(Debug)]
enum Asked {
    /// An overwrite's content.
    Content,
    Edits {
        /// Some edit's content ends in a line break, which may have been
        /// meant to add an empty line.
        final_break: bool,
    },
}

/// What was written, for the next call's anchors. A response over its
/// budget leaves it out.
#[derive(Debug)]
struct Echo {
    lines: Vec<Lines>,
    /// `None` when the call did not ask for one.
    diff: Option<Diff>,
}

/// Consecutive lines of a file, without their breaks.
#[derive(Debug)]
struct Lines {
    /// The number of the first.
    first: u32,
    text: Vec<String>,
}

impl Lines {
    /// `text`, whose first line is number `first`.
    fn numbered<'a>(first: u32, text: impl Iterator<Item = &'a str>) -> Self {
        Self {
            first,
            text: text.map(str::to_owned).collect(),
        }
    }
}

/// The lines a write removed and added.
#[derive(Debug)]
enum Diff {
    Edits(Vec<Hunk>),
    /// The whole text before and after; `None` is a binary file.
    Whole {
        before: Option<String>,
        after: Option<String>,
    },
}

/// The lines one edit removed, by their numbers before the edits, and the
/// ones it added, by their numbers after.
#[derive(Debug)]
struct Hunk {
    old: Lines,
    new: Lines,
}

/// Why a file was not written.
#[derive(Debug)]
enum WriteError {
    /// The entry could not be read.
    Refused(String),
    /// The path lands outside the call's boundary, `dir`.
    Outside {
        dir: PathBuf,
        by_scope: bool,
    },
    /// Another entry of the call names the same file: `files[index]`, which
    /// calls it `given`.
    Repeats {
        index: usize,
        given: String,
    },
    /// The call has no boundary, and why.
    NoBoundary(String),
    /// Something is at the path, and the call did not say to replace it.
    Exists(PathBuf),
    Io(io::Error),
    /// Anchors that do not match the file.
    Mismatch(Vec<Mismatch>),
    /// Two edits, given by their first and last line, share a line.
    Overlap {
        first: (u32, u32),
        next: (u32, u32),
    },
    /// The file changed between the check of its anchors and the write.
    Changed(PathBuf),
    /// The file an edit is for could not be read or replaced.
    Edit(Error),
}

/// Why one edit's anchors do not name lines of the file.
#[derive(Debug)]
enum Mismatch {
    OutOfBounds {
        line: u32,
        total: usize,
    },
    Reversed {
        start: u32,
        end: u32,
    },
    Stale {
        expected: Anchor,
        got: LineHash,
        /// The lines around it as they are now.
        near: Lines,
    },
}

/// Write what `request` asks, and report what became of each file.
///
/// Overwrites and appends land first, in the order given, each path
/// resolved and checked against the boundary when its turn comes: an earlier
/// one can make the folder a later path goes through. Every hash edit is
/// applied next, and only then are callers searched, within `limit`. The
/// entries of a file the call names twice are all refused.
pub(crate) fn write(
    request: Request,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig,
    limit: &TimeLimit,
) -> Report {
    let Request { entries, call } = request;
    let mut edits = Vec::new();
    let mut direct = Vec::new();
    let named = Named::by(&entries);
    for (index, entry) in entries.into_iter().enumerate() {
        let Entry { path, given, op } = match entry {
            Ok(entry) => entry,
            Err(Refused { label, reason }) => {
                direct.push(Outcome::Failed {
                    label,
                    error: WriteError::Refused(reason),
                });
                continue;
            }
        };
        let admitted = call.boundary.admit(&path);
        let place = match admitted.and_then(|place| named.once(index, place)) {
            Ok(place) => place,
            Err(error) => {
                direct.push(Outcome::failed(&path, error));
                continue;
            }
        };
        match op {
            Ok(Op::Hash(read)) => edits.push(FileEdits {
                path,
                given,
                edits: read,
                place,
            }),
            Ok(Op::Overwrite { content, replace }) => {
                direct.push(direct::overwrite(
                    &path, &given, &place, &content, replace, &call,
                ));
            }
            Ok(Op::Append { content }) => {
                direct.push(direct::append(&path, &given, &place, &content, &call));
            }
            Err(reason) => {
                direct.push(Outcome::failed(&path, WriteError::Refused(reason)));
            }
        }
    }
    Report {
        edits: edit::apply_batch(&edits, &call, bloom, walk, limit),
        direct,
    }
}
