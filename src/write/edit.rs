//! Hash edits: lines of a file replaced at anchors that must still match.

use std::collections::BTreeSet;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use rayon::prelude::*;

use super::place::{FileKey, Place, crossed};
use super::{
    Asked, Call, Diff, Echo, Hunk, Lines, Mismatch, Outcome, Said, Size, Span, WriteError,
    parse_check,
};
use crate::anchor::{Anchor, LineHash};
use crate::blast::{BlastQuery, blast_query, blast_within};
use crate::error::Error;
use crate::scope::package_of;
use crate::timeout::TimeLimit;
use crate::util::WriteOutcome;
use tilth_core::program::shown;
use tilth_core::{BloomFilterCache, WalkConfig};

/// The files hash edits are at work on, each for as long as its [`InFlight`]
/// lives.
static IN_FLIGHT: Mutex<BTreeSet<FileKey>> = Mutex::new(BTreeSet::new());

/// Tells the edits that wait for a file that one was let go.
static LET_GO: Condvar = Condvar::new();

/// A file that one hash edit has to itself, among those of this process.
///
/// A call names a file once, but nothing stops a second, concurrent
/// `apply_batch` call from landing on a file mid-edit.
/// Both would verify against the same snapshot and both would rename,
/// dropping one edit while telling both callers "Applied". Held across the
/// read → verify → write pass, this makes the loser read the winner's output
/// and either apply cleanly on top or report a hash mismatch.
///
/// Two tilth processes editing one file still race, which is why the write
/// itself re-checks the file's content immediately before the rename.
struct InFlight(FileKey);

impl InFlight {
    /// Waits until no other edit has the file at `place`.
    fn claim(place: &Place) -> Self {
        let file = place.key();
        let files = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        LET_GO
            .wait_while(files, |files| files.contains(&file))
            .unwrap_or_else(PoisonError::into_inner)
            .insert(file.clone());
        Self(file)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
        LET_GO.notify_all();
    }
}

/// Why a hash edit refuses a file that is not UTF-8.
const NOT_UTF8: &str = "holds bytes that are not UTF-8, which a hash edit would rewrite as U+FFFD; nothing was written";

/// A single edit operation targeting a line range by hash anchors.
#[derive(Debug, Clone)]
pub struct Edit {
    pub start: Anchor,
    pub end: Anchor,
    pub content: String,
}

impl Edit {
    /// The lines [`content`](Self::content) puts in place of the ones the
    /// edit replaces. A line break ends a line, in content as in a file, so
    /// a final one adds no empty line: `"}\n"` is the one line `}`, and
    /// `"}\n\n"` is `}` and an empty line. Empty content deletes.
    fn lines(&self) -> Vec<&str> {
        self.content.lines().collect()
    }

    /// Where the lines the edit replaces stand in a slice of the file's.
    const fn rows(&self) -> Range<usize> {
        self.start.line as usize - 1..self.end.line as usize
    }
}

/// One file's hash edits.
pub(super) struct FileEdits {
    /// What a failure calls the file.
    pub(super) path: PathBuf,
    /// The path as the call gave it.
    pub(super) given: String,
    /// The edits, or why they cannot be read.
    pub(super) edits: Result<Vec<Edit>, String>,
    pub(super) place: Place,
}

/// What edits did to a file.
#[derive(Debug)]
struct Edited {
    /// One per edit, in line order.
    hunks: Vec<Hunk>,
    /// The lines around each edit, in line order.
    context: Vec<Lines>,
    /// `None` when the edits leave every byte as it was, and so nothing was
    /// written.
    change: Option<Change>,
}

/// Apply `edits` to the file at `place`: all of them, or none when any
/// anchor does not match the file as it is now. Every line not replaced
/// keeps its bytes, ending included ([`splice`]). An error calls the file
/// `path`.
fn apply_edits(path: &Path, place: &Place, edits: &[Edit]) -> Result<Edited, WriteError> {
    // Held until this file's replacement is renamed into place, so a
    // concurrent call verifies against the content this one leaves behind.
    let _in_flight = InFlight::claim(place);

    // Strict: the file is written back line by line, and the lossy text
    // would turn every byte that is not UTF-8 into U+FFFD.
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a hash edit writes the file back and must keep every byte"
    )]
    let content = tilth_core::program::source::read_to_string(place.file()).map_err(|e| {
        WriteError::Edit(match e.kind() {
            io::ErrorKind::InvalidData => Error::Io {
                path: path.to_path_buf(),
                source: io::Error::new(io::ErrorKind::InvalidData, NOT_UTF8),
            },
            _ => Error::from_io(path, e, || None),
        })
    })?;
    let lines = Line::split(&content);
    let mismatches: Vec<Mismatch> = edits.iter().filter_map(|e| mismatch(e, &lines)).collect();
    if !mismatches.is_empty() {
        return Err(WriteError::Mismatch(mismatches));
    }
    let mut by_line: Vec<&Edit> = edits.iter().collect();
    by_line.sort_by_key(|edit| edit.start.line);
    refuse_overlap(&by_line)?;

    let replaced: Vec<Lines> = by_line
        .iter()
        .map(|edit| numbered(&lines, edit.rows()))
        .collect();
    let output = splice(&content, lines, &by_line);
    let changed = output != content;
    if changed {
        // Only while the file still holds what the anchors were checked
        // against, so a writer this process cannot see (another tilth
        // process) costs the caller a retryable error instead of costing the
        // other writer its edit.
        let written = crate::util::atomic_write_bytes_if_unchanged(
            place.file(),
            output.as_bytes(),
            content.as_bytes(),
        );
        match written {
            Ok(WriteOutcome::Written) => {}
            Ok(WriteOutcome::Stale) => {
                return Err(WriteError::Changed(path.to_path_buf()));
            }
            Err(source) => {
                return Err(WriteError::Edit(Error::Io {
                    path: path.to_path_buf(),
                    source,
                }));
            }
        }
    }

    let new = Line::split(&output);
    let mut hunks = Vec::with_capacity(edits.len());
    let mut context = Vec::with_capacity(edits.len());
    // How far the edits before this one moved its lines.
    let mut offset: isize = 0;
    for (edit, old) in by_line.into_iter().zip(replaced) {
        let start = (edit.rows().start as isize + offset).max(0) as usize;
        let count = edit.lines().len();
        offset += count as isize - old.text.len() as isize;
        hunks.push(Hunk {
            old,
            new: numbered(&new, start..start + count),
        });
        let around = numbered(&new, start.saturating_sub(5)..start + count + 5);
        if !around.text.is_empty() {
            context.push(around);
        }
    }
    Ok(Edited {
        hunks,
        context,
        change: changed.then_some(Change {
            before: content,
            after: output,
        }),
    })
}

/// Why `edit` does not name lines of a file that holds `lines`, the first
/// reason alone.
fn mismatch(edit: &Edit, lines: &[Line]) -> Option<Mismatch> {
    let total = lines.len();
    let ends = [edit.start, edit.end];
    if let Some(end) = ends
        .iter()
        .find(|end| end.line < 1 || end.line as usize > total)
    {
        return Some(Mismatch::OutOfBounds {
            line: end.line,
            total,
        });
    }
    if edit.end.line < edit.start.line {
        return Some(Mismatch::Reversed {
            start: edit.start.line,
            end: edit.end.line,
        });
    }
    // An edit of one line is checked by its start anchor alone.
    let checked = if edit.end.line == edit.start.line {
        &ends[..1]
    } else {
        &ends
    };
    checked.iter().find_map(|&expected| {
        let at = expected.line as usize - 1;
        let got = LineHash::of(lines[at].text);
        (got != expected.hash).then(|| Mismatch::Stale {
            expected,
            got,
            near: numbered(lines, at.saturating_sub(2)..at + 3),
        })
    })
}

/// Refuse edits, given in line order, that share a line.
fn refuse_overlap(by_line: &[&Edit]) -> Result<(), WriteError> {
    let span = |edit: &Edit| (edit.start.line, edit.end.line);
    for pair in by_line.windows(2) {
        let (first, next) = (span(pair[0]), span(pair[1]));
        if first.1 >= next.0 {
            return Err(WriteError::Overlap { first, next });
        }
    }
    Ok(())
}

/// The lines of `lines` at the places `at`, counted from 0, with their
/// numbers. A place past the last line holds none.
fn numbered(lines: &[Line], at: Range<usize>) -> Lines {
    let held = lines.iter().skip(at.start).take(at.len());
    Lines::numbered(at.start as u32 + 1, held.map(|line| line.text))
}

/// A file's text before and after an edit.
#[derive(Debug)]
struct Change {
    before: String,
    after: String,
}

/// A line of a file: its text, as `str::lines` gives it and its anchor is
/// hashed over, and the bytes that end it: `"\n"`, `"\r\n"`, or `""` for a
/// last line with no break. A file may mix endings, so each line keeps its
/// own, and an edit writes every line it does not replace back byte for
/// byte.
#[derive(Debug)]
struct Line<'a> {
    text: &'a str,
    end: &'a str,
}

impl<'a> Line<'a> {
    /// `content` as lines. A lone `\r` ends no line: it stays in the text,
    /// as `str::lines` keeps it.
    fn split(content: &'a str) -> Vec<Self> {
        content
            .split_inclusive('\n')
            .map(|piece| {
                let body = piece
                    .strip_suffix('\n')
                    .map_or(piece, |body| body.strip_suffix('\r').unwrap_or(body));
                let (text, end) = piece.split_at(body.len());
                Line { text, end }
            })
            .collect()
    }

    /// The line break that lines put in place of `lines[idx]` end with: its
    /// own, or for a last line with none, that of the line before it, or
    /// `\n` in a file of one line.
    fn break_at(lines: &[Self], idx: usize) -> &'a str {
        lines
            .iter()
            .take(idx + 1)
            .rev()
            .map(|line| line.end)
            .find(|end| !end.is_empty())
            .unwrap_or("\n")
    }
}

/// The file `content`, whose lines are `lines`, with the lines of each of
/// `edits`, given in line order, put in place of those it replaces. The new
/// lines take the break of the first line they replace
/// ([`Line::break_at`]); the endings content sends between them are dropped,
/// as an agent on any platform sends `\n`.
///
/// The file keeps its byte-order mark, and whether it ends in a line break,
/// also when every line is deleted. An empty last line is the one exception:
/// only the break before it can show it, so a file with no final break then
/// ends in that one.
fn splice<'a>(content: &'a str, mut lines: Vec<Line<'a>>, edits: &[&'a Edit]) -> String {
    let ends_open = lines.last().is_none_or(|line| line.end.is_empty());
    let first_break = Line::break_at(&lines, 0);
    // Last first, so the line numbers of the edits still to apply hold.
    for edit in edits.iter().rev() {
        let rows = edit.rows();
        let end = Line::break_at(&lines, rows.start);
        let new = edit.lines().into_iter().map(|text| Line { text, end });
        lines.splice(rows, new);
    }
    match lines.last_mut() {
        Some(last) if ends_open => last.end = "",
        // With every line deleted, a file that ended in a line break holds
        // one empty line, as it always has.
        None if !ends_open => lines.push(Line {
            text: "",
            end: first_break,
        }),
        _ => {}
    }
    let text: String = lines
        .iter()
        .flat_map(|line| [line.text, line.end])
        .collect();
    // The mark is invisible in the line an agent reads, so content put in
    // place of the first line rarely holds it.
    let mark = &content[..content.len() - tilth_core::program::source::strip_bom(content).len()];
    if text.starts_with(mark) {
        text
    } else {
        format!("{mark}{text}")
    }
}

/// What `edits` replaced where, in line order.
fn spans(edits: &[Edit]) -> Vec<Span> {
    let mut spans: Vec<Span> = edits
        .iter()
        .map(|edit| Span {
            start: edit.start.line,
            end: edit.end.line,
            new: Size {
                bytes: edit.content.len(),
                lines: edit.lines().len(),
            },
        })
        .collect();
    spans.sort_by_key(|span| span.start);
    spans
}

/// Apply the hash edits of a call, each file on its own: one that fails
/// does not stop the others. The outcomes are in the order of `files`.
///
/// Every edit is applied before any caller is searched, and only that search
/// is bounded by `limit`: an edit that has landed is always reported, and a
/// search that runs out of time says its callers were not checked.
pub(super) fn apply_batch(
    files: &[FileEdits],
    call: &Call,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig,
    limit: &TimeLimit,
) -> Vec<Outcome> {
    let (mut outcomes, queries): (Vec<Outcome>, Vec<Option<BlastQuery>>) =
        files.par_iter().map(|file| apply_one(file, call)).unzip();
    for (outcome, found) in outcomes
        .iter_mut()
        .zip(blast_within(queries, bloom, walk, limit))
    {
        if let Outcome::Written { blast, .. } = outcome {
            *blast = found.map(Box::new);
        }
    }
    outcomes
}

/// Apply one file's edits. The outcome holds no callers yet: the query says
/// what to look for, when the edits touched a definition.
fn apply_one(file: &FileEdits, call: &Call) -> (Outcome, Option<BlastQuery>) {
    let FileEdits {
        path,
        given,
        edits,
        place,
    } = file;
    let edits = match edits {
        Ok(edits) => edits,
        Err(reason) => {
            let failed = Outcome::Failed {
                label: shown::path(given).to_string(),
                error: WriteError::Refused(reason.clone()),
            };
            return (failed, None);
        }
    };
    let Edited {
        hunks,
        context,
        change,
    } = match apply_edits(path, place, edits) {
        Ok(edited) => edited,
        Err(error) => return (Outcome::failed(path, error), None),
    };
    let landed = place.file();
    let crossed = crossed(given, landed, call);
    let Some(Change { before, after }) = change else {
        let unchanged = Outcome::Unchanged {
            path: landed.to_path_buf(),
            asked: Asked::Edits {
                final_break: edits.iter().any(|edit| edit.content.ends_with('\n')),
            },
            lines: context,
            crossed,
        };
        return (unchanged, None);
    };
    let outside = call.callers_in.as_deref();
    let scope = package_of(landed).map_or(outside, Ok);
    let name = place.telling_name();
    let query = blast_query(name, &before, &after, scope);
    let written = Outcome::Written {
        path: landed.to_path_buf(),
        said: Said::Edited(spans(edits)),
        echo: Echo {
            lines: context,
            diff: call.diff.then_some(Diff::Edits(hunks)),
        },
        parse: parse_check::check(name, &before, &after),
        blast: None,
        crossed,
    };
    (written, query)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests;
