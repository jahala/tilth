//! `tilth_write`: each file of a call written in one of three ways: hash
//! edits ([`edit`]), and overwrites and appends ([`direct`]). The request is
//! read whole before anything is written.

pub(crate) mod direct;
pub(crate) mod edit;
mod parse_check;
pub(crate) mod place;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tilth_core::error::TilthError;
use tilth_core::index::bloom::BloomFilterCache;
use tilth_core::search::walk::WalkConfig;
use tilth_core::{canonical, shown};

use self::direct::Overwrite;
use self::edit::{Edit, FileEditTask, WriteReport, SECTION_SEPARATOR};
use self::place::{cross_worktree_warning, Boundary};
use crate::format::noun;
use crate::timeout::TimeLimit;

/// What an overwrite says when the file already holds its content, in the
/// words a hash edit that changes nothing uses.
const OVERWRITE_UNCHANGED: &str =
    "unchanged: the content is what the file holds; nothing was written";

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
    /// Show the lines each write removed and added.
    pub(crate) diff: bool,
}

/// One file of a call.
pub(crate) struct Entry {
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

/// Write what `request` asks, and say what each file's write did. `Err` when
/// no file was written or already held what was asked.
///
/// Overwrites and appends land first, in the order given, each checked
/// against the boundary when its turn comes: an earlier one can make the
/// folder a later path goes through. Every hash edit is applied next, and
/// only then are callers searched, within `limit`.
pub(crate) fn write(
    request: Request,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig,
    limit: &TimeLimit,
) -> Result<String, String> {
    let Request { entries, call } = request;
    let mut hash_tasks: Vec<FileEditTask> = Vec::new();
    // The path each hash-mode file was given as, by resolved path.
    let mut hash_given: Vec<(PathBuf, String)> = Vec::new();
    let mut direct_results: Vec<WriteReport> = Vec::new();
    let mut done_any = false;
    let mut report = |result: Result<WriteReport, String>| {
        done_any |= result.is_ok();
        direct_results.push(result.unwrap_or_else(plain));
    };
    for entry in entries {
        let Entry { path, given, op } = match entry {
            Ok(entry) => entry,
            Err(Refused { label, reason }) => {
                report(Err(format!("## {label}\nerror: {reason}")));
                continue;
            }
        };
        let failed = |reason: String| format!("## {}\nerror: {reason}", shown::path(&path));
        if let Err(reason) = call.boundary.admit(&path) {
            report(Err(failed(reason)));
            continue;
        }
        match op {
            Ok(Op::Hash(Ok(edits))) => {
                hash_given.push((path.clone(), given));
                hash_tasks.push(FileEditTask::Ready { path, edits });
            }
            Ok(Op::Hash(Err(msg))) => {
                hash_tasks.push(FileEditTask::ParseError { label: given, msg });
            }
            Ok(Op::Overwrite { content, replace }) => {
                report(overwrite(&path, &given, &content, replace, &call).map_err(failed));
            }
            Ok(Op::Append { content }) => {
                report(append(&path, &given, &content, &call).map_err(failed));
            }
            Err(reason) => report(Err(failed(reason))),
        }
    }

    // Each piece of the response, after the text that comes before it.
    let mut pieces: Vec<(&str, WriteReport)> = Vec::new();
    // A hash task exists only once its path was let through, so there are
    // none without a boundary.
    if let (false, Ok(scope)) = (hash_tasks.is_empty(), call.boundary.dir()) {
        match edit::apply_batch(hash_tasks, bloom, walk, call.diff, scope, limit) {
            Ok(batch) => {
                done_any = true;
                let warns: String = batch
                    .applied
                    .iter()
                    .filter_map(|path| {
                        let (_, given) = hash_given.iter().find(|(p, _)| p == path)?;
                        crossed_worktree(given, path, &call)
                    })
                    .collect();
                for (i, section) in batch.sections.into_iter().enumerate() {
                    pieces.push((if i == 0 { "" } else { SECTION_SEPARATOR }, section));
                }
                pieces.push(("", plain(warns)));
            }
            // Every hash file failed: the direct writes may still have landed.
            Err(msg) => pieces.push(("", plain(msg))),
        }
    }
    let after_hash = !pieces.is_empty();
    for (i, result) in direct_results.into_iter().enumerate() {
        let before = if i > 0 || after_hash {
            SECTION_SEPARATOR
        } else {
            ""
        };
        pieces.push((before, result));
    }
    let response = within_cap(&pieces, crate::budget::DEFAULT_BUDGET);
    if done_any {
        Ok(response)
    } else {
        Err(response)
    }
}

/// The cross-worktree warning of a write that landed at `path`. Only a
/// relative path with no `root` can land somewhere the caller did not name.
fn crossed_worktree(given: &str, path: &Path, call: &Call) -> Option<String> {
    if Path::new(given).is_absolute() {
        return None;
    }
    cross_worktree_warning(path, call.server_root.as_deref()?)
}

/// Overwrite `path` with `content`: its section, or why it was not written.
fn overwrite(
    path: &Path,
    given: &str,
    content: &str,
    replace: bool,
    call: &Call,
) -> Result<WriteReport, String> {
    // The file's text before the write, read only for the diff: an absent
    // file reads as empty, a binary one as `None`.
    let before = call.diff.then(|| earlier_text(path)).flatten();
    let done = direct::write_overwrite(path, content, replace).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => TilthError::AlreadyExists {
            path: path.to_path_buf(),
        }
        .to_string(),
        _ => e.to_string(),
    })?;
    let line_count = content.lines().count();
    let size = format!(
        "{} {}, {line_count} {}",
        content.len(),
        noun(content.len(), "byte", "bytes"),
        noun(line_count, "line", "lines"),
    );
    let said = match done {
        Overwrite::Created => format!("created: {size}"),
        Overwrite::Replaced => format!("overwrote: {size}"),
        Overwrite::Unchanged => OVERWRITE_UNCHANGED.to_owned(),
    };
    let said = format!("## {}\n{said}\n", resolved_display(path));
    let mut echo = crate::format::hashlines(content, 1);
    if call.diff && done != Overwrite::Unchanged {
        echo.push_str(&render_text_diff(before.as_deref(), Some(content)));
    }
    let warn = crossed_worktree(given, path, call).unwrap_or_default();
    Ok(WriteReport {
        full: format!("{said}{echo}{warn}"),
        brief: Some(format!("{}{warn}", said.trim_end())),
    })
}

/// Append `content` to `path`: its section, or why it was not written.
fn append(path: &Path, given: &str, content: &str, call: &Call) -> Result<WriteReport, String> {
    // Read before the append, and the echo is made from it and `content`: a
    // read after it could see another writer's lines too, and every anchor
    // echoed would be numbered wrong.
    let before = earlier_text(path);
    direct::write_append(path, content).map_err(|e| e.to_string())?;
    let heading = format!("## {}\n", resolved_display(path));
    let (echo, said) = append_echo(before.as_deref(), content, call.diff);
    let warn = crossed_worktree(given, path, call).unwrap_or_default();
    Ok(WriteReport {
        full: format!("{heading}{echo}{warn}"),
        brief: Some(format!("{heading}{}{warn}", said.trim_end())),
    })
}

/// The line diff of a direct write, every line removed then every line
/// added. `None` is a binary side: its header says so, and it shows no lines.
fn render_text_diff(before: Option<&str>, after: Option<&str>) -> String {
    let binary = |text: Option<&str>| if text.is_some() { "" } else { " (binary)" };
    let mut out = format!(
        "── diff ──\n--- before{}\n+++ after{}\n",
        binary(before),
        binary(after)
    );
    for line in before.unwrap_or_default().lines() {
        let _ = writeln!(out, "- {line}");
    }
    for line in after.unwrap_or_default().lines() {
        let _ = writeln!(out, "+ {line}");
    }
    out
}

/// What an append of `content` reports, given the file's text `before` it
/// (`None` for a binary file). A text file echoes the appended region's
/// hashlines alone, so a log-shaped file does not balloon the response; a
/// binary file has no lines to number, so it echoes none.
///
/// Also returns the same without the echo: the line that says what was
/// appended where.
fn append_echo(before: Option<&str>, content: &str, show_diff: bool) -> (String, String) {
    let bytes = format!("{} {}", content.len(), noun(content.len(), "byte", "bytes"));
    let Some(before) = before else {
        let said = format!("append: {bytes} to a binary file, not echoed\n");
        let mut echo = said.clone();
        if show_diff {
            echo.push_str(&render_text_diff(None, None));
        }
        return (echo, said);
    };
    let after = format!("{before}{content}");
    // No trailing newline on the prior content means the first appended line
    // merges onto the last existing line, so the echoed region starts one
    // line earlier.
    let merged = !before.is_empty() && !before.ends_with('\n');
    let pre_count = before.lines().count();
    let after_lines: Vec<&str> = after.lines().collect();
    let total = after_lines.len();
    let start_idx = if merged {
        pre_count.saturating_sub(1)
    } else {
        pre_count
    }
    .min(total);
    let start_line = (start_idx + 1) as u32;
    let mut echo = format!(
        "append: {bytes} (echoing last {} of {total} {})\n{}",
        total - start_idx,
        noun(total, "line", "lines"),
        // The counted lines themselves: joined and split again, a final
        // empty line would be counted and not shown.
        crate::format::hashlines_of(after_lines[start_idx..].iter().copied(), start_line),
    );
    if show_diff {
        echo.push_str(&render_text_diff(Some(before), Some(&after)));
    }
    let said = if start_idx == total {
        format!("append: {bytes}, no new line of the file's {total}\n")
    } else {
        format!(
            "append: {bytes}, {} {}-{total} of {total}\n",
            noun(total - start_idx, "line", "lines"),
            start_idx + 1,
        )
    };
    (echo, said)
}

/// The text of the file at `path` before a write, by the one rule of
/// [`tilth_core::source::into_text`], for the echo and the diff alone:
/// `None` for a binary file. A file that is absent or cannot be read has
/// no earlier text, so it reads as empty.
fn earlier_text(path: &Path) -> Option<String> {
    tilth_core::source::read(path)
        .map_or_else(|_| Some(String::new()), tilth_core::source::into_text)
}

/// Returns the resolved absolute path of `path` for success output, falling
/// back to `path` itself if canonicalize fails. Callers must only invoke
/// this after a successful write so the file exists.
fn resolved_display(path: &Path) -> String {
    shown::path(&canonical::path(path).unwrap_or_else(|_| path.to_path_buf())).to_string()
}

/// A piece with no echo to leave out, such as a failure or a warning.
const fn plain(full: String) -> WriteReport {
    WriteReport { full, brief: None }
}

/// The response the `pieces` make, each after the text before it. Over
/// `budget`, the largest pieces show their brief form, which leaves out
/// the echo of what was written, until the response fits, and the last
/// line says so. What a write did is never left out: a response whose
/// brief forms alone run over the budget goes out whole.
fn within_cap(pieces: &[(&str, WriteReport)], budget: u64) -> String {
    let render = |brief: &[bool]| {
        let mut out = String::new();
        for ((before, piece), &brief) in pieces.iter().zip(brief) {
            out.push_str(before);
            out.push_str(
                piece
                    .brief
                    .as_ref()
                    .filter(|_| brief)
                    .unwrap_or(&piece.full),
            );
        }
        out
    };
    let mut brief = vec![false; pieces.len()];
    let full = render(&brief);
    if crate::fit::fits(&full, budget) {
        return full;
    }
    let mut largest: Vec<usize> = (0..pieces.len())
        .filter(|&i| pieces[i].1.brief.is_some())
        .collect();
    largest.sort_by_key(|&i| std::cmp::Reverse(pieces[i].1.full.len()));
    let mut out = full;
    for (shortened, i) in largest.into_iter().enumerate() {
        brief[i] = true;
        let files = shortened + 1;
        let note = crate::fit::left_out(
            &format!("the echo of {files} {}", noun(files, "file", "files")),
            budget,
            "Read a file with tilth_read for its anchors.",
        );
        let shown = render(&brief);
        // One blank line before the note, whether or not the last section
        // ends in a newline.
        let gap = if shown.ends_with('\n') { "\n" } else { "\n\n" };
        out = format!("{shown}{gap}{note}");
        if crate::fit::fits(&out, budget) {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The echo counted an empty last line and did not show it, so the
    /// caller had no anchor for it: the tail was joined with `\n` and split
    /// again, which drops a final empty line. Every counted line is shown.
    #[test]
    fn append_echo_shows_an_empty_last_line() {
        let anchors = |echo: &str| -> Vec<(usize, u16)> {
            echo.lines()
                .skip(1)
                .map(|line| crate::format::parse_anchor(line.split('|').next().unwrap()).unwrap())
                .collect()
        };
        let empty = crate::format::line_hash(b"");
        let (echo, _) = append_echo(Some("line1\n"), "line2\n\n", false);
        assert!(
            echo.starts_with("append: 7 bytes (echoing last 2 of 3 lines)\n"),
            "{echo}"
        );
        assert_eq!(
            anchors(&echo),
            [(2, crate::format::line_hash(b"line2")), (3, empty)]
        );
        // Onto a last line with no break, the merged line comes first.
        let (echo, _) = append_echo(Some("a"), "b\n\n", false);
        assert_eq!(
            anchors(&echo),
            [(1, crate::format::line_hash(b"ab")), (2, empty)]
        );
    }
}
