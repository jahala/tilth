//! One file, lines of it, or several files, each read once and printed to a
//! budget.
//!
//! [`answer`] does every read, by what the request asks for: `file` a file
//! whole or as its outline, `views` its signatures or its stripped text, and
//! `sections` lines of it. [`print`] writes what they found.

mod answer;
mod ends;
mod file;
mod fit;
mod headings;
mod open;
pub mod outline;
mod print;
mod related;
mod sections;
mod size;
mod stream;
#[cfg(test)]
pub(crate) mod tests;
mod views;

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::error::Error;
pub(crate) use answer::{Answer, Related};
use answer::{Batch, Body, FileAnswer};
use file::answer_file;
use related::related_units;
use sections::{answer_ranges, answer_section};
use tilth_core::program::cache::OutlineCache;

/// One read, as both doors ask it.
pub(crate) enum Request {
    /// One file, shown as `show` says.
    One {
        path: PathBuf,
        show: Show,
        /// Tokens the response may take; `None` prints it whole.
        budget: Option<u64>,
    },
    /// Up to 20 files in one `view`, which share `budget` fairly.
    Batch {
        paths: Vec<PathBuf>,
        view: View,
        budget: Option<u64>,
        /// When to stop reading further files, read from the clock by the door.
        deadline: Option<Instant>,
    },
}

/// What a read of one file shows.
pub(crate) enum Show {
    /// The whole file, and the "Related:" hint where it fits under what the
    /// view shows.
    View { view: View, related: Related },
    /// One line range or heading, whatever its size: its first lines that
    /// fit the budget.
    /// `anchors` prefixes each line with its hash anchor, for `tilth_write`.
    Section { range: String, anchors: bool },
    /// Up to 20 line ranges or headings, sharing the budget in the order given.
    Sections { ranges: Vec<String>, anchors: bool },
}

/// How a read shows a whole file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    /// The whole file when it is small or fits, else its outline. `anchors`
    /// prefixes each line of the whole file with its hash anchor.
    Auto { anchors: bool },
    /// The whole file when it is at most `cap` bytes, else its outline under
    /// a banner.
    Full { cap: u64, anchors: bool },
    /// A code file's declaration lines, with hash anchors.
    Signature,
    /// A code file without plain comments, debug logs and extra blank lines.
    Stripped,
}

/// The text that answers `request`, cut to its budget: [`answer`], then
/// [`print`].
pub(crate) fn read(request: &Request, cache: &OutlineCache) -> Result<String, Error> {
    answer(request, cache).map(|answer| print(&answer))
}

/// Answer `request`. Every read of the disk happens here, each file once;
/// none happens in [`print`].
pub(crate) fn answer<'r>(request: &'r Request, cache: &OutlineCache) -> Result<Answer<'r>, Error> {
    match request {
        Request::One { path, show, budget } => answer_one(path, show, *budget, cache),
        Request::Batch {
            paths,
            view,
            budget,
            deadline,
        } => Ok(Answer::Batch {
            batch: answer_batch(paths, *view, *budget, *deadline, cache),
            budget: *budget,
        }),
    }
}

/// The text of `answer`, cut to its budget.
pub(crate) fn print(answer: &Answer) -> String {
    match answer {
        Answer::One {
            file,
            units,
            related,
            budget,
        } => print::one(file, units, related, *budget),
        Answer::Batch { batch, budget } => print::batch(batch, *budget),
    }
}

/// Read one file once, into what `show` needs to print in `budget`.
fn answer_one<'r>(
    path: &Path,
    show: &'r Show,
    budget: Option<u64>,
    cache: &OutlineCache,
) -> Result<Answer<'r>, Error> {
    let lines = |file| Answer::One {
        file,
        units: Vec::new(),
        related: &Related::Off,
        budget,
    };
    match show {
        Show::View { view, related } => {
            let mut file = answer_view(path, *view, cache)?;
            let over = |budget| !print::fits(&file, budget);
            if file.is_small(*view) && budget.is_some_and(over) {
                file.add_outline(cache);
            }
            let room = |budget| print::takes_hint(&file, budget);
            let units = if *related != Related::Off && budget.is_none_or(room) {
                related_units(path, cache)
            } else {
                Vec::new()
            };
            Ok(Answer::One {
                file,
                units,
                related,
                budget,
            })
        }
        Show::Section { range, anchors } => answer_section(path, range, *anchors).map(lines),
        Show::Sections { ranges, anchors } => {
            let ranges: Vec<&str> = ranges.iter().map(String::as_str).collect();
            answer_ranges(path, &ranges, *anchors).map(lines)
        }
    }
}

/// Read each file of a batch once, until `deadline`, into what it needs to
/// print in any share of `budget`.
fn answer_batch(
    paths: &[PathBuf],
    view: View,
    budget: Option<u64>,
    deadline: Option<Instant>,
    cache: &OutlineCache,
) -> Batch {
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        // The deadline is checked between files, so a single massive file can
        // still exceed it. The per-request timeout (mcp::calls) catches
        // that case.
        if deadline.is_some_and(|end| Instant::now() > end) {
            break;
        }
        files.push(answer_view(path, view, cache).map_err(|e| (path.clone(), e)));
    }
    let unread = paths[files.len()..].to_vec();
    let mut batch = Batch { files, unread };
    let over = |budget| !print::batch_fits(&batch, budget);
    let small = |file: &FileAnswer| file.is_small(view);
    if batch.files.iter().flatten().any(small) && budget.is_some_and(over) {
        for file in batch.files.iter_mut().flatten() {
            file.add_outline(cache);
        }
    }
    batch
}

/// Read `path` once, into what `view` prints.
fn answer_view(path: &Path, view: View, cache: &OutlineCache) -> Result<FileAnswer, Error> {
    match view {
        View::Auto { anchors } => answer_file(path, None, anchors, cache),
        View::Full { cap, anchors } => answer_file(path, Some(cap), anchors, cache),
        View::Signature => views::signature(path, cache),
        View::Stripped => views::stripped(path, cache),
    }
}

impl FileAnswer {
    /// Whether the file shows whole in `view` for being small, so may need
    /// an outline to show where it does not fit. Only a smart view chooses.
    fn is_small(&self, view: View) -> bool {
        matches!((&self.body, view), (Body::Small { .. }, View::Auto { .. }))
    }
}
