//! `tilth_write` — batch file writes in three per-file modes:
//!
//! * `hash` (default) — replace lines at hash anchors from `tilth_read`,
//!   delegated to [`crate::write::edit::apply_batch`].
//! * `overwrite` — whole-file write from `content`. Create-only by default
//!   (atomic `O_CREAT|O_EXCL`); pass `overwrite: true` to replace an existing
//!   file. See [`crate::write::direct`] for the symlink guarantees.
//! * `append` — append `content`, creating the file if absent.
//!
//! Duplicate paths are rejected up front across **all** modes, so two entries
//! can never race a write against the same file.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tilth_core::canonical;

use serde_json::Value;

use crate::format::noun;
use crate::scope::{anchor_path, require_root};
use crate::timeout::TimeLimit;
use crate::write::direct::Overwrite;
use crate::write::edit::{WriteReport, SECTION_SEPARATOR};

use super::args::Args;
use super::definitions::{EDIT_TAKES, FILE_TAKES};
use tilth_core::index::bloom::BloomFilterCache;
use tilth_core::search::walk::WalkConfig;
use tilth_core::shown;

/// What an overwrite says when the file already holds its content, in the
/// words a hash edit that changes nothing uses.
const OVERWRITE_UNCHANGED: &str =
    "unchanged: the content is what the file holds; nothing was written";

/// Parse one `files[]` entry into a hash-mode edit task. Parse errors are
/// deferred onto the task so a malformed entry surfaces as a per-file failure
/// instead of aborting the whole batch.
pub(in crate::mcp) fn parse_file_edit(
    index: usize,
    val: &Value,
    path: PathBuf,
) -> crate::write::edit::FileEditTask {
    use crate::write::edit::FileEditTask;

    let Some(path_str) = val.get("path").and_then(|v| v.as_str()) else {
        return FileEditTask::ParseError {
            label: format!("files[{index}]"),
            msg: "missing 'path'".into(),
        };
    };
    let Some(edits_val) = val.get("edits").and_then(|v| v.as_array()) else {
        return FileEditTask::ParseError {
            label: path_str.to_string(),
            msg: "missing 'edits' array".into(),
        };
    };

    if edits_val.is_empty() {
        return FileEditTask::ParseError {
            label: path_str.to_string(),
            msg: "'edits' array is empty — omit this file or add at least one edit".into(),
        };
    }

    let mut edits = Vec::with_capacity(edits_val.len());
    for (i, e) in edits_val.iter().enumerate() {
        match parse_edit_entry(i, e) {
            Ok(edit) => edits.push(edit),
            Err(msg) => {
                return FileEditTask::ParseError {
                    label: path_str.to_string(),
                    msg,
                };
            }
        }
    }

    FileEditTask::Ready { path, edits }
}

/// Parse a single `edits[]` entry. Errors carry the edit index so the LLM
/// can fix exactly the right entry instead of guessing.
fn parse_edit_entry(i: usize, e: &Value) -> Result<crate::write::edit::Edit, String> {
    EDIT_TAKES
        .refuse_unknown(e)
        .map_err(|msg| format!("edit[{i}]: {msg}"))?;
    let start_str = e
        .get("start")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("edit[{i}]: missing 'start'"))?;
    let (start_line, start_hash) = crate::format::parse_anchor(start_str)
        .ok_or_else(|| format!("edit[{i}]: invalid start anchor '{start_str}'"))?;
    let end = Args::new(e)
        .and_then(|edit| edit.string("end"))
        .map_err(|msg| format!("edit[{i}]: {msg}"))?;
    let (end_line, end_hash) = match end {
        Some(end_str) => crate::format::parse_anchor(end_str)
            .ok_or_else(|| format!("edit[{i}]: invalid end anchor '{end_str}'"))?,
        None => (start_line, start_hash),
    };
    let content = e
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("edit[{i}]: missing 'content'"))?;
    Ok(crate::write::edit::Edit {
        start_line,
        start_hash,
        end_line,
        end_hash,
        content: content.to_string(),
    })
}

/// How a `files` entry writes its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Hash,
    Overwrite,
    Append,
}

/// The `mode` and `overwrite` of a `files` entry.
fn mode_of(entry: &Value) -> Result<(Mode, bool), String> {
    const MODES: [(&str, Mode); 6] = [
        ("hash", Mode::Hash),
        ("h", Mode::Hash),
        ("overwrite", Mode::Overwrite),
        ("w", Mode::Overwrite),
        ("append", Mode::Append),
        ("a", Mode::Append),
    ];
    let entry = Args::new(entry)?;
    let mode = entry.one_of("mode", &MODES)?.unwrap_or(Mode::Hash);
    Ok((mode, entry.boolean("overwrite")?.unwrap_or(false)))
}

/// What a `tilth_write` call asks for, read from its arguments. Each entry
/// of `files` is an object, read when its file is written, so a bad entry
/// fails that file alone.
pub(super) struct Request<'a> {
    files: &'a [Value],
    diff: bool,
    root: Option<&'a str>,
    scope: Option<&'a Path>,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            files: args
                .objects("files")?
                .ok_or("missing required parameter: files (array of {path, mode, ...})")?,
            diff: args.boolean("diff")?.unwrap_or(false),
            root: args.string("root")?,
            scope: args.string("scope")?.map(Path::new),
        })
    }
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

/// Returns true if `path` resolves under `scope` (canonical path containment).
/// For paths that don't yet exist, canonicalize the nearest existing ancestor
/// and append the remaining components.
fn path_within_scope(path: &Path, scope: &Path) -> bool {
    let Ok(scope_canon) = canonical::path(scope) else {
        return false;
    };
    let mut cursor: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        scope_canon.join(path)
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let resolved = loop {
        if let Ok(p) = canonical::path(&cursor) {
            break p;
        }
        match (cursor.file_name(), cursor.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                cursor = parent.to_path_buf();
            }
            _ => return false,
        }
    };
    let mut full = resolved;
    for component in tail.into_iter().rev() {
        full.push(component);
    }
    full.starts_with(&scope_canon)
}

/// The directory every write of a call must land inside, given the call's
/// `scope` and its `base`: the call's `root`, else the server's root.
///
/// An explicit `scope` sets it, a relative one anchored under `base` the way
/// every tool anchors a scope (`anchor_path`). Without a `scope` it is `base`:
/// `root` names the caller's checkout, and the server's root in its place
/// would refuse every write there when the server runs for another directory.
/// With no `base`, an absolute `scope` still sets it; otherwise there is no
/// boundary, and the call's writes are refused with that cause ([`NO_ROOT`]).
///
/// [`NO_ROOT`]: crate::scope::NO_ROOT
fn write_boundary(scope: Option<&Path>, base: Option<&Path>) -> Result<PathBuf, String> {
    match scope {
        Some(scope) if scope.is_absolute() => Ok(scope.to_path_buf()),
        Some(scope) => anchor_path(scope, Some(require_root(base)?), "scope"),
        None => require_root(base).map(Path::to_path_buf),
    }
}

/// Resolve a write path: a relative `path_str` is anchored under `base` (the
/// call's `root`, else the server's root); absolute paths are used as-is.
fn resolve_write_path(path_str: &str, base: Option<&Path>) -> Result<PathBuf, String> {
    let p = PathBuf::from(path_str);
    if p.is_absolute() {
        return Ok(p);
    }
    Ok(require_root(base)?.join(p))
}

/// Walk up from `path` to the nearest directory containing a `.git` entry
/// (a directory for a normal clone, a file for a linked worktree's gitdir
/// pointer). Returns the containing directory, or `None` if none is found.
fn find_git_root(path: &Path) -> Option<PathBuf> {
    let start = if path.is_file() {
        path.parent()?.to_path_buf()
    } else {
        path.to_path_buf()
    };
    let mut dir = canonical::path(&start).unwrap_or(start);
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        dir = dir.parent()?.to_path_buf();
    }
}

/// Build a cross-worktree warning string. Called when a relative path write
/// (no `root` argument) resolves into a different git worktree than the
/// server's root. Returns `None` when no warning is needed.
fn cross_worktree_warning(path: &Path, server_root: &Path) -> Option<String> {
    // Callers pass only paths a write landed at. Only warn for those that
    // resolve into a git repo.
    let resolved = canonical::path(path).ok()?;
    let write_root = find_git_root(&resolved)?;
    let server_git_root = find_git_root(server_root)?;
    if write_root == server_git_root {
        return None;
    }
    Some(format!(
        "\n⚠️  cross-worktree write: resolved path is {} (git root: {}), \
         server root's git root: {}. Pass `root` or use an absolute path to \
         make the target explicit.",
        shown::path(&resolved),
        shown::path(&write_root),
        shown::path(&server_git_root),
    ))
}

/// Returns the resolved absolute path of `path` for success output, falling
/// back to `path` itself if canonicalize fails. Callers must only invoke
/// this after a successful write so the file exists.
fn resolved_display(path: &Path) -> String {
    shown::path(&canonical::path(path).unwrap_or_else(|_| path.to_path_buf())).to_string()
}

#[expect(clippy::too_many_lines, reason = "split by responsibility in #315")]
pub(in crate::mcp) fn tool_write(
    args: &Value,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig,
    server_root: Option<&Path>,
    limit: &TimeLimit,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?;
    let files_val = request.files;
    if files_val.len() > 20 {
        return Err(format!(
            "batch write limited to 20 files (got {})",
            files_val.len()
        ));
    }

    // Up-front duplicate-path rejection across ALL modes. hash mode also
    // re-checks inside apply_batch as a defense-in-depth guarantee, but
    // overwrite/append are written inline and would otherwise escape that
    // check — two entries must never race a write against the same file.
    {
        use std::collections::HashSet;
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for f in files_val {
            if let Some(path_str) = f.get("path").and_then(|v| v.as_str()) {
                if !seen.insert(crate::write::edit::normalize_path_key(Path::new(path_str))) {
                    return Err(format!(
                        "duplicate file path in batch: {path_str} — each path may appear at most once per call"
                    ));
                }
            }
        }
    }

    let show_diff = request.diff;

    // Optional per-call anchor root. When provided it must be absolute;
    // relative file paths in this call are anchored to it instead of the
    // server's root.
    let root: Option<PathBuf> = match request.root {
        Some(r) => {
            let p = PathBuf::from(r);
            if !p.is_absolute() {
                return Err(format!("'root' must be an absolute path (got: {r})"));
            }
            Some(p)
        }
        None => None,
    };

    // A relative path or scope is anchored under `root` when supplied, else
    // under the server's root.
    let base = root.as_deref().or(server_root);
    // Containment root for the scope guard. This is the write sandbox
    // boundary, NOT a path-resolution channel: it never anchors file paths.
    let scope_arg = request.scope;
    let scope_root = write_boundary(scope_arg, base);
    // Canonicalize the scope once for the overwrite/append containment check.
    // Fail closed on canonicalize failure: an unresolvable scope refuses
    // writes rather than silently disabling the guard.
    let scope_canon: Result<PathBuf, String> =
        scope_root.and_then(|scope| canonical::path(&scope).map_err(|e| e.to_string()));
    // The cross-worktree warning for a write that landed at `path`: only a
    // relative path with no `root` can land somewhere the caller did not
    // name, so only those are checked, against the server's root.
    let crossed_worktree = |path_str: &str, path: &Path| -> Option<String> {
        if root.is_some() || Path::new(path_str).is_absolute() {
            return None;
        }
        cross_worktree_warning(path, server_root?)
    };
    // A refusal names the parameter that moves the boundary: an explicit
    // `scope` sets it, otherwise `root` does.
    let widen_hint = if scope_arg.is_some() {
        "pass a scope that contains this path"
    } else {
        "pass root: <dir containing this path> to write outside it"
    };

    let mut hash_tasks: Vec<crate::write::edit::FileEditTask> = Vec::new();
    // The path each hash-mode file was given as, by resolved path, so the
    // cross-worktree warning can fire after apply_batch.
    let mut hash_given: Vec<(PathBuf, &str)> = Vec::new();
    let mut direct_results: Vec<WriteReport> = Vec::new();
    // Whether a file was written, or already held what was asked: a call
    // in which none was is an error.
    let mut done_any = false;

    for (i, f) in files_val.iter().enumerate() {
        let given_path = f.get("path").and_then(|v| v.as_str());
        if let Err(e) = FILE_TAKES.refuse_unknown(f) {
            let label =
                given_path.map_or_else(|| format!("files[{i}]"), |p| shown::path(p).to_string());
            direct_results.push(plain(format!("## {label}\nerror: {e}")));
            continue;
        }
        let Some(path_str) = given_path else {
            direct_results.push(plain(format!("## files[{i}]\nerror: missing 'path'")));
            continue;
        };
        // A relative path is anchored under `root` when supplied; absolute
        // paths are used as-is. With no `root`, a relative path falls back to
        // the server's root, and a cross-worktree warning fires below if it
        // resolves into a different git worktree than the server's root.
        let path = match resolve_write_path(path_str, base) {
            Ok(path) => path,
            Err(e) => {
                direct_results.push(plain(format!("## {path_str}\nerror: {e}")));
                continue;
            }
        };

        // Scope guard for ALL modes. hash mode delegates to apply_batch, which
        // computes a package_root only for blast-radius reporting — it does NOT
        // enforce write containment, so a `../../etc/passwd` hash entry would
        // otherwise traverse out of scope exactly like a direct write. Run the
        // canonical-containment check uniformly before dispatching any mode.
        match scope_canon.as_ref() {
            Ok(root) => {
                if !path_within_scope(&path, root) {
                    direct_results.push(plain(format!(
                        "## {}\nerror: refusing write outside scope ({}); {widen_hint}",
                        shown::path(&path),
                        shown::path(root)
                    )));
                    continue;
                }
            }
            Err(e) => {
                direct_results.push(plain(format!(
                    "## {}\nerror: scope unresolvable ({e}); refusing write",
                    shown::path(&path),
                )));
                continue;
            }
        }

        let (mode, overwrite) = match mode_of(f) {
            Ok(read) => read,
            Err(e) => {
                direct_results.push(plain(format!("## {}\nerror: {e}", shown::path(&path))));
                continue;
            }
        };
        match mode {
            Mode::Hash => {
                hash_given.push((path.clone(), path_str));
                hash_tasks.push(parse_file_edit(i, f, path));
            }
            Mode::Overwrite => {
                let Some(content) = f.get("content").and_then(|v| v.as_str()) else {
                    direct_results.push(plain(format!(
                        "## {}\nerror: 'content' must be a string",
                        shown::path(&path)
                    )));
                    continue;
                };
                // The file's text before the write, read only for the diff:
                // an absent file reads as empty, a binary one as `None`.
                let before = show_diff.then(|| earlier_text(&path)).flatten();
                match crate::write::direct::write_overwrite(&path, content, overwrite) {
                    Ok(done) => {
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
                        let said = format!("## {}\n{said}\n", resolved_display(&path));
                        let mut echo = crate::format::hashlines(content, 1);
                        if show_diff && done != Overwrite::Unchanged {
                            echo.push_str(&render_text_diff(before.as_deref(), Some(content)));
                        }
                        // Warn when a relative path (no `root`) crosses a worktree boundary.
                        let warn = crossed_worktree(path_str, &path).unwrap_or_default();
                        done_any = true;
                        direct_results.push(WriteReport {
                            full: format!("{said}{echo}{warn}"),
                            brief: Some(format!("{}{warn}", said.trim_end())),
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        direct_results.push(plain(format!(
                            "## {}\nerror: {}",
                            shown::path(&path),
                            tilth_core::error::TilthError::AlreadyExists { path: path.clone() }
                        )));
                    }
                    Err(e) => {
                        direct_results
                            .push(plain(format!("## {}\nerror: {e}", shown::path(&path))));
                    }
                }
            }
            Mode::Append => {
                let Some(content) = f.get("content").and_then(|v| v.as_str()) else {
                    direct_results.push(plain(format!(
                        "## {}\nerror: 'content' must be a string",
                        shown::path(&path)
                    )));
                    continue;
                };
                // Snapshot the file BEFORE appending. The echo is computed from
                // `before + content` (both known here), never from a post-write
                // re-read: re-reading would race a concurrent appender, whose
                // extra lines inflate the count and mis-number the echoed hash
                // anchors — the agent then hash-edits against wrong line numbers.
                let before = earlier_text(&path);
                match crate::write::direct::write_append(&path, content) {
                    Ok(()) => {
                        let heading = format!("## {}\n", resolved_display(&path));
                        let (echo, said) = append_echo(before.as_deref(), content, show_diff);
                        // Warn when a relative path (no `root`) crosses a worktree boundary.
                        let warn = crossed_worktree(path_str, &path).unwrap_or_default();
                        done_any = true;
                        direct_results.push(WriteReport {
                            full: format!("{heading}{echo}{warn}"),
                            brief: Some(format!("{heading}{}{warn}", said.trim_end())),
                        });
                    }
                    Err(e) => {
                        direct_results
                            .push(plain(format!("## {}\nerror: {e}", shown::path(&path))));
                    }
                }
            }
        }
    }

    // Each piece of the response, after the text that comes before it.
    let mut pieces: Vec<(&str, WriteReport)> = Vec::new();
    // A hash task exists only once its path passed the containment check
    // against `scope_canon`, so there are none unless that resolved.
    if let (false, Ok(scope)) = (hash_tasks.is_empty(), &scope_canon) {
        match crate::write::edit::apply_batch(hash_tasks, bloom, walk, show_diff, scope, limit) {
            Ok(batch) => {
                done_any = true;
                // Cross-worktree warning for the hash-mode relative paths whose
                // edits applied.
                let warns: String = batch
                    .applied
                    .iter()
                    .filter_map(|path| {
                        let given = hash_given.iter().find(|(p, _)| p == path);
                        given.and_then(|(_, s)| crossed_worktree(s, path))
                    })
                    .collect();
                for (i, section) in batch.sections.into_iter().enumerate() {
                    pieces.push((if i == 0 { "" } else { SECTION_SEPARATOR }, section));
                }
                pieces.push(("", plain(warns)));
            }
            // apply_batch returns Err only when every hash file failed: its
            // sections go in with the direct writes', which may have landed.
            Err(msg) => pieces.push(("", plain(msg))),
        }
    }
    if !direct_results.is_empty() {
        let after_hash = pieces.iter().any(|(_, piece)| !piece.full.is_empty());
        for (i, result) in direct_results.into_iter().enumerate() {
            let before = if i > 0 || after_hash {
                SECTION_SEPARATOR
            } else {
                ""
            };
            pieces.push((before, result));
        }
    }
    let response = within_cap(&pieces, crate::budget::DEFAULT_BUDGET);
    // One rule for every way a file fails: the call is an error when every
    // file failed, and otherwise its sections name each failure.
    if done_any {
        Ok(response)
    } else {
        Err(response)
    }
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
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests set up and read the files they check directly"
)]
mod tests {
    use super::*;

    /// A time limit no blast walk in these tests comes near.
    fn no_limit() -> TimeLimit {
        TimeLimit::starting_now(
            Arc::new(crate::timeout::ThreadTracker::new()),
            std::time::Duration::from_secs(3600),
        )
    }

    fn fresh_bloom() -> Arc<BloomFilterCache> {
        Arc::new(BloomFilterCache::new())
    }

    #[test]
    fn parse_file_edit_rejects_empty_edits_array() {
        let val = serde_json::json!({ "path": "noop.txt", "edits": [] });
        match parse_file_edit(0, &val, PathBuf::from("noop.txt")) {
            crate::write::edit::FileEditTask::ParseError { label, msg } => {
                assert_eq!(label, "noop.txt");
                assert!(msg.contains("empty"), "unexpected msg: {msg}");
            }
            crate::write::edit::FileEditTask::Ready { .. } => {
                panic!("empty edits array should produce a ParseError, not Ready");
            }
        }
    }

    /// An entry's `mode` and `overwrite` take their own types: absent, they
    /// are a hash edit that replaces nothing, and the string `"true"` is no
    /// boolean, so it is refused rather than coerced.
    #[test]
    fn mode_of_takes_strict_types() {
        let read = |entry: Value| mode_of(&entry);
        assert_eq!(read(serde_json::json!({})), Ok((Mode::Hash, false)));
        assert_eq!(
            read(serde_json::json!({ "mode": "w", "overwrite": true })),
            Ok((Mode::Overwrite, true))
        );
        assert_eq!(
            read(serde_json::json!({ "overwrite": "true" })),
            Err("overwrite must be a boolean, got \"true\"".to_string())
        );
        assert_eq!(
            read(serde_json::json!({ "mode": 5 })),
            Err("mode must be one of hash, h, overwrite, w, append, a, got 5".to_string())
        );
    }

    #[test]
    fn overwrite_creates_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("new.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "fn main(){}\n"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert!(out.contains("created"), "expected 'created' verb: {out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "fn main(){}\n");
    }

    #[test]
    fn overwrite_existing_without_flag_errors_and_preserves() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("exists.rs");
        std::fs::write(&p, "original").unwrap();
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "new"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("already exists") && out.contains("overwrite: true"),
            "expected create-only guard message: {out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "original",
            "create-only must not clobber"
        );
    }

    #[test]
    fn overwrite_existing_with_flag_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("exists.rs");
        std::fs::write(&p, "original").unwrap();
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "replaced", "overwrite": true}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert!(
            out.contains("overwrote"),
            "expected 'overwrote' verb: {out}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "replaced");
    }

    /// An overwrite with the bytes the file already holds said "overwrote"
    /// and replaced the file. It says the file is unchanged, as a hash edit
    /// that changes nothing does, and leaves the file and its modification
    /// time alone. Without `overwrite: true` it is still refused.
    #[test]
    fn overwrite_with_the_same_bytes_leaves_the_file_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("same.txt");
        std::fs::write(&p, "same\n").unwrap();
        let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1 << 30);
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(then)
            .unwrap();
        let write = |overwrite: bool| {
            let args = serde_json::json!({
                "scope": dir.path(),
                "files": [{"path": p, "mode": "overwrite", "content": "same\n", "overwrite": overwrite}],
            });
            tool_write(
                &args,
                &fresh_bloom(),
                WalkConfig::default(),
                None,
                &no_limit(),
            )
        };

        let out = write(true).unwrap();
        let said = out.lines().nth(1).unwrap();
        assert!(
            said.starts_with("unchanged: ") && said.ends_with("; nothing was written"),
            "{out}"
        );
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), then);

        let out = write(false).unwrap_err();
        assert!(out.contains("already exists"), "{out}");
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), then);
    }

    #[test]
    fn append_creates_and_echoes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app.log");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "append", "content": "line1\n"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert!(out.contains("append"), "expected 'append' summary: {out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "line1\n");
    }

    /// #422: a write echoes what it wrote, however large. Over the default
    /// cap the echoes of the largest files go, every byte is still written,
    /// and each file's section says what was written where. A small file
    /// keeps its echo.
    #[test]
    fn write_over_the_cap_writes_everything_and_says_what() {
        let dir = tempfile::tempdir().unwrap();
        let mut content = String::new();
        for i in 0..20_000 {
            let _ = writeln!(content, "generated line {i}");
        }
        let lines = content.lines().count();
        let [new, log, edited, small] =
            ["new.txt", "app.log", "edit.txt", "small.txt"].map(|f| dir.path().join(f));
        std::fs::write(&log, "first\n").unwrap();
        std::fs::write(&edited, "keep\nreplace me\n").unwrap();
        let anchor = format!("2:{:03x}", crate::format::line_hash(b"replace me"));
        let path = |p: &Path| p.to_str().unwrap().to_string();
        let args = serde_json::json!({
            "scope": path(dir.path()),
            "diff": true,
            "files": [
                {"path": path(&new), "mode": "overwrite", "content": content},
                {"path": path(&log), "mode": "append", "content": content},
                {"path": path(&edited), "edits": [{"start": anchor, "content": content}]},
                {"path": path(&small), "mode": "overwrite", "content": "tiny\n"},
            ],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();

        assert_eq!(std::fs::read_to_string(&new).unwrap(), content);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("first\n{content}")
        );
        assert_eq!(
            std::fs::read_to_string(&edited).unwrap(),
            format!("keep\n{content}")
        );
        assert_eq!(std::fs::read_to_string(&small).unwrap(), "tiny\n");

        assert!(
            crate::fit::fits(&out, crate::budget::DEFAULT_BUDGET),
            "~{} tokens",
            crate::types::estimate_tokens(out.len() as u64)
        );
        let bytes = content.len();
        for said in [
            format!("created: {bytes} bytes, {lines} lines"),
            format!(
                "append: {bytes} bytes, lines 2-{} of {}",
                lines + 1,
                lines + 1
            ),
            format!("edited: L2 replaced with {lines} lines, {bytes} bytes"),
            "created: 5 bytes, 1 line".to_string(),
        ] {
            assert!(
                out.lines().any(|l| l == said),
                "missing {said:?} in {out:.600}"
            );
        }
        assert!(!out.contains("\n\n\n"), "{out:.600}");
        assert!(
            out.contains("|tiny\n"),
            "the small file keeps its echo: {out:.600}"
        );
        assert!(
            out.lines().any(|l| l.starts_with("... truncated: ")),
            "no note: {out:.600}"
        );
    }

    #[test]
    fn duplicate_path_rejected_up_front() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("dup.rs");
        let ps = p.to_str().unwrap();
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [
                {"path": ps, "mode": "overwrite", "content": "a"},
                {"path": ps, "mode": "overwrite", "content": "b"},
            ],
        });
        let err = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect_err("duplicate paths must be rejected");
        assert!(err.contains("duplicate file path"), "unexpected err: {err}");
        // Nothing written: the batch is refused before any file op.
        assert!(!p.exists(), "no file should be created on a rejected batch");
    }

    #[test]
    fn unknown_mode_errors_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "bogus", "content": "x"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains(
                "error: mode must be one of hash, h, overwrite, w, append, a, got \"bogus\""
            ),
            "expected unknown-mode error: {out}"
        );
    }

    #[test]
    fn mixed_batch_direct_success_survives_hash_failure() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok.rs");
        let missing = dir.path().join("missing.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [
                {"path": ok.to_str().unwrap(), "mode": "overwrite", "content": "fn ok(){}\n"},
                {"path": missing.to_str().unwrap(), "mode": "hash",
                 "edits": [{"start": "1:000", "content": "x"}]},
            ],
        });
        // hash task fails (file absent) but the overwrite succeeds, so the
        // call returns Ok with both sections rather than hard-failing.
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert!(
            out.contains("created"),
            "direct write should report success: {out}"
        );
        assert!(
            out.contains("missing.rs"),
            "hash failure should be surfaced: {out}"
        );
        assert_eq!(std::fs::read_to_string(&ok).unwrap(), "fn ok(){}\n");
    }

    #[test]
    fn refuses_write_outside_scope() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let p = outside.path().join("escape.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "x"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("outside scope"),
            "expected scope refusal: {out}"
        );
        assert!(!p.exists(), "out-of-scope path must not be written");
    }

    /// #515: a file as `scope` bounds the call's writes to that file. Its
    /// sibling is outside it, as a path outside a directory scope is.
    #[test]
    fn file_scope_allows_writing_that_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        let sibling = dir.path().join("b.rs");
        std::fs::write(&file, "fn a() {}\n").unwrap();
        let args = serde_json::json!({
            "scope": file.to_str().unwrap(),
            "files": [
                {"path": file.to_str().unwrap(), "mode": "overwrite", "overwrite": true, "content": "fn a2() {}\n"},
                {"path": sibling.to_str().unwrap(), "mode": "overwrite", "content": "fn b() {}\n"},
            ],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn a2() {}\n");
        assert!(out.contains("outside scope"), "{out}");
        assert!(!sibling.exists(), "a write outside the file scope landed");
    }

    #[test]
    fn refuses_hash_write_outside_scope() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let p = outside.path().join("secret.rs");
        std::fs::write(&p, "secret\n").unwrap();
        // hash mode must honor the scope guard too — apply_batch does not
        // enforce containment, so a path traversing out of scope would write
        // an arbitrary existing file if the guard skipped hash entries.
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "hash",
                       "edits": [{"start": "1:000", "content": "hacked"}]}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("outside scope"),
            "hash mode must honor the scope guard: {out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "secret\n",
            "out-of-scope file must be untouched"
        );
    }

    #[test]
    fn refusal_outside_launch_folder_names_root() {
        // #319: with neither `scope` nor `root`, the boundary is the server's
        // root. An absolute path outside it is refused, and the refusal must
        // name the parameter that moves the boundary.
        let server_root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let p = outside.path().join("probe.txt");
        let args = serde_json::json!({
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "probe\n"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(server_root.path()),
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("refusing write outside scope")
                && out.contains("pass root: <dir containing this path>"),
            "refusal must say to pass root: {out}"
        );
        assert!(!p.exists(), "out-of-scope path must not be written");

        // Following the advice writes the file.
        let args = serde_json::json!({
            "root": outside.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "probe\n"}],
        });
        tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "probe\n");
    }

    #[test]
    fn refusal_outside_explicit_scope_names_scope() {
        // An explicit `scope` wins over `root` as the boundary, so the advice
        // for it is a wider scope, not a root.
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let p = outside.path().join("escape.rs");
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "x"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("pass a scope that contains this path"),
            "refusal under an explicit scope must say to widen it: {out}"
        );
    }

    /// Writes `src/x.rs` and `other/x.rs` in one call with `scope: "src"`,
    /// and checks that the call writes `dir/src/x.rs` and refuses
    /// `dir/other/x.rs`, `dir` being where the call should anchor `src`.
    /// `src` exists under the server's root too, so a boundary anchored
    /// there refuses the first write as outside scope.
    fn assert_src_scope_is_anchored_in(dir: &Path, root: Option<&Path>, server_root: &Path) {
        for d in [server_root, dir] {
            std::fs::create_dir_all(d.join("src")).unwrap();
        }
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let mut args = serde_json::json!({
            "scope": "src",
            "files": [
                {"path": "src/x.rs", "mode": "overwrite", "content": "inside\n"},
                {"path": "other/x.rs", "mode": "overwrite", "content": "outside\n"},
            ],
        });
        if let Some(root) = root {
            args["root"] = root.to_str().unwrap().into();
        }
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(server_root),
            &no_limit(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("src/x.rs")).ok(),
            Some("inside\n".to_string()),
            "{out}"
        );
        assert!(out.contains("refusing write outside scope"), "{out}");
        assert!(!dir.join("other/x.rs").exists(), "{out}");
    }

    /// #409: a relative `scope` is anchored under the call's `root`, as every
    /// other tool anchors it, not under the server's root.
    #[test]
    fn relative_scope_is_anchored_under_root() {
        let server_root = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        assert_src_scope_is_anchored_in(root.path(), Some(root.path()), server_root.path());
    }

    #[test]
    fn relative_scope_without_root_is_anchored_under_the_server_root() {
        let server_root = tempfile::tempdir().unwrap();
        assert_src_scope_is_anchored_in(server_root.path(), None, server_root.path());
    }

    /// A relative `root` is refused for the whole call before the scope is
    /// read, so a relative scope never gets anchored under it.
    #[test]
    fn relative_scope_with_relative_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.rs");
        let args = serde_json::json!({
            "root": "relative/root",
            "scope": "src",
            "files": [{"path": p.to_str().unwrap(), "mode": "overwrite", "content": "x\n"}],
        });
        let err = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(dir.path()),
            &no_limit(),
        )
        .unwrap_err();
        assert!(err.contains("must be an absolute path"), "{err}");
        assert!(!p.exists());
    }

    /// The boundary as a value, one row of #409's table per assertion.
    #[test]
    fn write_boundary_rows() {
        let scope = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let (scope, base) = (scope.path(), base.path());
        let src = Path::new("src");
        // An absolute scope is used as given, with or without a base.
        assert_eq!(
            write_boundary(Some(scope), Some(base)),
            Ok(scope.to_path_buf())
        );
        assert_eq!(write_boundary(Some(scope), None), Ok(scope.to_path_buf()));
        // A relative scope is anchored under the base.
        assert_eq!(write_boundary(Some(src), Some(base)), Ok(base.join("src")));
        // With no base it is refused for that cause, as every tool refuses
        // a call that needs a root the server does not have.
        assert_eq!(
            write_boundary(Some(src), None),
            Err(crate::scope::NO_ROOT.to_string())
        );
        // Without a scope the boundary is the base, and with no base there is none.
        assert_eq!(write_boundary(None, Some(base)), Ok(base.to_path_buf()));
        assert_eq!(
            write_boundary(None, None),
            Err(crate::scope::NO_ROOT.to_string())
        );
    }

    #[test]
    fn append_echoes_appended_region_with_correct_line_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("multi.log");
        std::fs::write(&p, "a\nb\nc\n").unwrap();
        let args = serde_json::json!({
            "scope": dir.path().to_str().unwrap(),
            "files": [{"path": p.to_str().unwrap(), "mode": "append", "content": "d\n"}],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap();
        // 3 pre-existing lines → the appended line is numbered 4, and only it is
        // echoed. Anchors come from before+content, not a post-write re-read.
        assert!(
            out.contains("echoing last 1 of 4 lines"),
            "echo summary should reflect pre-append count: {out}"
        );
        assert!(
            out.contains("4:"),
            "appended line should be hashlined as line 4: {out}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "a\nb\nc\nd\n");
    }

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

    /// One `tilth_write` call with `diff: true` on the files in `dir`.
    fn write_with_diff(dir: &Path, files: &Value) -> String {
        let args = serde_json::json!({
            "scope": dir.to_str().unwrap(),
            "diff": true,
            "files": files,
        });
        tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap()
    }

    /// A file that is not UTF-8 is text by the one rule, so an append
    /// numbers its lines from the file's real line count and the diff shows
    /// its earlier lines, each Latin-1 byte as U+FFFD. The file keeps its
    /// bytes.
    #[test]
    fn append_to_latin1_file_numbers_from_its_line_count() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("notes.txt");
        std::fs::write(&p, b"one\ncaf\xe9\nthree\n").unwrap();
        let out = write_with_diff(
            dir.path(),
            &serde_json::json!([{"path": p.to_str().unwrap(), "mode": "append", "content": "four\n"}]),
        );
        assert!(out.contains("echoing last 1 of 4 lines"), "{out}");
        assert!(out.contains("\n4:"), "the appended line is line 4: {out}");
        assert!(
            out.contains("- one\n- caf\u{fffd}\n- three\n+ one\n+ caf\u{fffd}\n"),
            "{out}"
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"one\ncaf\xe9\nthree\nfour\n");
    }

    /// An append onto a Latin-1 line with no newline echoes the merged line
    /// as text, and writes only the appended bytes after the file's own.
    #[test]
    fn append_merging_onto_latin1_line_keeps_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("notes.txt");
        std::fs::write(&p, b"one\ncaf\xe9").unwrap();
        let out = write_with_diff(
            dir.path(),
            &serde_json::json!([{"path": p.to_str().unwrap(), "mode": "append", "content": "s\n"}]),
        );
        assert!(out.contains("echoing last 1 of 2 lines"), "{out}");
        assert!(out.contains("|caf\u{fffd}s\n"), "{out}");
        assert_eq!(std::fs::read(&p).unwrap(), b"one\ncaf\xe9s\n");
    }

    /// An overwrite's diff shows a Latin-1 file's earlier lines, and the file
    /// then holds exactly the new content.
    #[test]
    fn overwrite_diff_of_latin1_file_shows_its_old_lines() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("notes.txt");
        std::fs::write(&p, b"old caf\xe9\nold two\n").unwrap();
        let out = write_with_diff(
            dir.path(),
            &serde_json::json!([{
                "path": p.to_str().unwrap(), "mode": "overwrite", "overwrite": true, "content": "new\n",
            }]),
        );
        assert!(
            out.contains("--- before\n+++ after\n- old caf\u{fffd}\n- old two\n+ new\n"),
            "{out}"
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"new\n");
    }

    /// A binary file has no text by the one rule: an append to one echoes
    /// no lines, and a diff names the binary side instead of showing it as
    /// empty. The file keeps its bytes.
    #[test]
    fn writes_to_binary_file_show_no_text_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("blob.bin");
        let ovr = dir.path().join("old.bin");
        std::fs::write(&app, b"\x89PNG\0\xff\n").unwrap();
        std::fs::write(&ovr, b"\x89PNG\0\xff\n").unwrap();
        let out = write_with_diff(
            dir.path(),
            &serde_json::json!([
                {"path": app.to_str().unwrap(), "mode": "append", "content": "tail\n"},
                {"path": ovr.to_str().unwrap(), "mode": "overwrite", "overwrite": true, "content": "text\n"},
            ]),
        );
        assert!(
            out.contains(
                "append: 5 bytes to a binary file, not echoed\n── diff ──\n--- before (binary)\n+++ after (binary)\n"
            ),
            "{out}"
        );
        assert!(
            out.contains("--- before (binary)\n+++ after\n+ text\n"),
            "{out}"
        );
        assert_eq!(std::fs::read(&app).unwrap(), b"\x89PNG\0\xff\ntail\n");
        assert_eq!(std::fs::read(&ovr).unwrap(), b"text\n");
    }

    // -- root parameter tests (issue #73) --

    #[test]
    fn root_param_anchors_relative_path_to_root_not_server_root() {
        // A relative path + explicit `root` must land under `root`, not the server root.
        let root_dir = tempfile::tempdir().unwrap();
        let root_path = root_dir.path();
        let args = serde_json::json!({
            "root": root_path.to_str().unwrap(),
            "files": [{
                "path": "relative/file.txt",
                "mode": "overwrite",
                "content": "hello root\n",
            }],
            "scope": root_path.to_str().unwrap(),
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect("create succeeds");
        let expected = root_path.join("relative/file.txt");
        assert!(
            expected.exists(),
            "file must be created under root: {}",
            expected.display()
        );
        assert_eq!(std::fs::read_to_string(&expected).unwrap(), "hello root\n");
        // Output must echo the resolved absolute path.
        let abs_str = canonical::path(&expected).unwrap();
        assert!(
            out.contains(&shown::path(&abs_str).to_string()),
            "output must echo resolved absolute path; got: {out}"
        );
    }

    #[test]
    fn root_param_absolute_path_unaffected_by_root() {
        // An absolute path must be used as-is regardless of `root`.
        let root_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("abs.txt");
        let args = serde_json::json!({
            "root": root_dir.path().to_str().unwrap(),
            "files": [{
                "path": target.to_str().unwrap(),
                "mode": "overwrite",
                "content": "absolute\n",
            }],
            "scope": target_dir.path().to_str().unwrap(),
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect("create succeeds");
        assert!(
            target.exists(),
            "absolute path file must exist at its own location: {}",
            target.display()
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "absolute\n");
        // The absolute path must not be placed under root.
        assert!(
            !root_dir.path().join("abs.txt").exists(),
            "absolute path must not be placed under root"
        );
        // The output header must contain the target's absolute path.
        let abs_str = canonical::path(&target).unwrap();
        assert!(
            out.contains(&shown::path(&abs_str).to_string()),
            "output must echo resolved absolute path; got: {out}"
        );
    }

    #[test]
    fn result_contains_resolved_absolute_path() {
        // overwrite success output must include the resolved absolute path.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("check.txt");
        let args = serde_json::json!({
            "files": [{
                "path": p.to_str().unwrap(),
                "mode": "overwrite",
                "content": "content\n",
            }],
            "scope": dir.path().to_str().unwrap(),
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect("create succeeds");
        let abs_path = canonical::path(&p).unwrap();
        assert!(
            out.contains(&shown::path(&abs_path).to_string()),
            "output must echo resolved absolute path; got: {out}"
        );
    }

    #[test]
    fn root_relative_rejects_non_absolute_root() {
        // A relative `root` value must be rejected.
        let args = serde_json::json!({
            "root": "relative/root",
            "files": [{
                "path": "file.txt",
                "mode": "overwrite",
                "content": "x",
            }],
        });
        let err = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect_err("relative root must be rejected");
        assert!(
            err.contains("must be an absolute path"),
            "error must mention absolute path requirement; got: {err}"
        );
    }

    #[test]
    fn root_only_no_scope_write_succeeds_into_root() {
        // KNOWN HIGH (review on #158): `root` reaches path resolution
        // (resolve_write_path) but NOT the containment guard — `scope_root`
        // fell back to the server's directory whenever `scope` was omitted,
        // ignoring `root` entirely. Headline scenario: the server's root is
        // one directory (dirA), the caller passes `root` = a DIFFERENT
        // directory (dirB) plus a relative path under dirB, and supplies NO
        // `scope`. Before the fix, `scope_root` defaulted to dirA, the write
        // resolved into dirB (correctly, via resolve_write_path), and
        // `path_within_scope(dirB_path, dirA)` refused it — a false-positive
        // containment failure for a legitimate root-anchored write.
        let dir_a = tempfile::tempdir().expect("dirA tempdir");
        let dir_b = tempfile::tempdir().expect("dirB tempdir");

        let args = serde_json::json!({
            "root": dir_b.path().to_str().unwrap(),
            "files": [{
                "path": "nested/file.txt",
                "mode": "overwrite",
                "content": "root-only write\n",
            }],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(dir_a.path()),
            &no_limit(),
        )
        .expect("root-only write (no scope) must succeed into root, not refuse");
        assert!(
            !out.contains("error: refusing write outside scope"),
            "root-only write must not be refused by the containment guard: {out}"
        );
        assert!(
            !out.contains("error: scope unresolvable"),
            "root-only write must not hit the scope-unresolvable branch: {out}"
        );

        let expected = dir_b.path().join("nested/file.txt");
        assert!(
            expected.exists(),
            "file must land under root (dirB), not under the server's root (dirA): {}",
            expected.display()
        );
        assert_eq!(
            std::fs::read_to_string(&expected).unwrap(),
            "root-only write\n"
        );
    }

    /// A relative path with no `root` lands under the server's root, never
    /// under the process's working directory.
    #[test]
    fn relative_path_without_root_lands_under_the_server_root() {
        let server_root = tempfile::tempdir().unwrap();
        let args = serde_json::json!({
            "files": [{ "path": "nested/new.txt", "mode": "overwrite", "content": "x\n" }],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            Some(server_root.path()),
            &no_limit(),
        )
        .unwrap();
        assert!(out.contains("created"), "{out}");
        assert!(server_root.path().join("nested/new.txt").exists());
    }

    /// With no root anywhere, a relative path has nowhere to land, and the
    /// result says why instead of writing under the process's directory.
    #[test]
    fn relative_path_without_any_root_is_refused() {
        let args = serde_json::json!({
            "files": [{ "path": "tilth-no-root-probe.txt", "mode": "overwrite", "content": "x\n" }],
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .unwrap_err();
        assert!(
            out.contains("## tilth-no-root-probe.txt") && out.contains(crate::scope::NO_ROOT),
            "{out}"
        );
        assert!(!Path::new("tilth-no-root-probe.txt").exists());
    }

    #[test]
    fn cross_worktree_warning_fires_for_different_git_roots() {
        // Two fake worktrees (each with a .git dir): write path git root differs
        // from the server root's git root.
        let server_wt = tempfile::tempdir().unwrap();
        let write_wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(server_wt.path().join(".git")).unwrap();
        std::fs::create_dir(write_wt.path().join(".git")).unwrap();

        let target = write_wt.path().join("target.txt");
        // target doesn't exist yet, so canonicalize fails → None.
        assert!(
            cross_worktree_warning(&target, server_wt.path()).is_none(),
            "no warning before the file is written (canonicalize fails)"
        );
        std::fs::write(&target, "x").unwrap();
        let warn = cross_worktree_warning(&target, server_wt.path());
        assert!(
            warn.is_some(),
            "cross-worktree warning must fire when write and server root are in different git roots"
        );
        assert!(
            warn.unwrap().contains("cross-worktree"),
            "warning must mention cross-worktree"
        );
    }

    #[test]
    fn cross_worktree_warning_no_false_positive_for_same_root() {
        // Both paths under the same git root — no warning.
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt.path().join(".git")).unwrap();
        let subdir = wt.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        let target = subdir.join("file.txt");
        std::fs::write(&target, "x").unwrap();

        assert!(
            cross_worktree_warning(&target, wt.path()).is_none(),
            "no cross-worktree warning for a write within the same git root"
        );
    }

    #[test]
    fn cross_worktree_warning_fires_for_git_file_worktree() {
        // A linked worktree has a `.git` FILE (gitdir pointer), not a directory.
        // find_git_root uses `.exists()`, which is true for files too — confirm.
        let server_wt = tempfile::tempdir().unwrap();
        let write_wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(server_wt.path().join(".git")).unwrap();
        std::fs::write(
            write_wt.path().join(".git"),
            "gitdir: /some/other/.git/worktrees/issue-foo\n",
        )
        .unwrap();

        let target = write_wt.path().join("target.txt");
        std::fs::write(&target, "x").unwrap();

        let warn = cross_worktree_warning(&target, server_wt.path());
        assert!(
            warn.is_some(),
            "cross-worktree warning must fire for a .git-file linked worktree"
        );
        assert!(
            warn.unwrap().contains("cross-worktree"),
            "warning must mention cross-worktree"
        );
    }

    // -- hash-mode root tests (issue #73) --

    #[test]
    fn hash_mode_root_anchors_relative_path() {
        // hash-mode relative path + explicit `root` → file lands under root,
        // output echoes the resolved absolute path.
        let root_dir = tempfile::tempdir().unwrap();
        let root_path = root_dir.path();
        let subdir = root_path.join("src");
        std::fs::create_dir(&subdir).unwrap();
        let content = "line one\nline two\n";
        let target = subdir.join("edit_me.rs");
        std::fs::write(&target, content).unwrap();

        let h = crate::format::line_hash(b"line one");
        let anchor = format!("1:{h:03x}");

        let args = serde_json::json!({
            "root": root_path.to_str().unwrap(),
            "scope": root_path.to_str().unwrap(),
            "files": [{
                "path": "src/edit_me.rs",
                "mode": "hash",
                "edits": [{
                    "start": anchor,
                    "end": anchor,
                    "content": "line ONE"
                }]
            }]
        });
        let out = tool_write(
            &args,
            &fresh_bloom(),
            WalkConfig::default(),
            None,
            &no_limit(),
        )
        .expect("hash edit succeeds");

        assert!(
            target.exists(),
            "file must remain under root: {}",
            target.display()
        );
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(
            written.contains("line ONE"),
            "edit must have applied: {written}"
        );
        let abs = canonical::path(&target).unwrap();
        assert!(
            out.contains(&shown::path(&abs).to_string()),
            "output must echo resolved absolute path; got: {out}"
        );
    }

    #[test]
    fn hash_mode_cross_worktree_warning_fires() {
        // The hash-mode branch calls cross_worktree_warning over the tracked
        // relative paths. Exercise the helper directly (triggering it through
        // tool_write needs a relative path that traverses git roots, which is
        // environment-dependent).
        let wt1 = tempfile::tempdir().unwrap();
        let wt2 = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt1.path().join(".git")).unwrap();
        std::fs::create_dir(wt2.path().join(".git")).unwrap();

        let target = wt2.path().join("file.rs");
        std::fs::write(&target, "x\n").unwrap();

        let warn = cross_worktree_warning(&target, wt1.path());
        assert!(
            warn.is_some(),
            "hash-mode cross-worktree warning must fire when write lands in a different git root"
        );
        let warn_str = warn.unwrap();
        assert!(
            warn_str.contains("cross-worktree write"),
            "warning text must mention cross-worktree write: {warn_str}"
        );
        assert!(
            warn_str.contains("Pass `root`"),
            "warning must suggest passing root: {warn_str}"
        );
    }

    #[test]
    fn hash_mode_no_warning_for_in_tree_write() {
        // hash-mode write within the same git root as the server root → no warning.
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt.path().join(".git")).unwrap();
        let target = wt.path().join("inplace.rs");
        std::fs::write(&target, "x\n").unwrap();

        assert!(
            cross_worktree_warning(&target, wt.path()).is_none(),
            "no cross-worktree warning expected for an in-tree hash-mode write"
        );
    }

    /// A hash edit over several lines whose start anchor, end anchor or both
    /// are stale fails the call at the first stale line and writes nothing.
    #[test]
    fn hash_mode_refuses_a_stale_anchor_at_either_end_of_a_range() {
        let text = "a\nb\nc\nd\n";
        let anchor =
            |line: usize, text: &[u8]| format!("{line}:{:03x}", crate::format::line_hash(text));
        for (case, start, end, named) in [
            ("start", anchor(2, b"stale"), anchor(3, b"c"), 2),
            ("end", anchor(2, b"b"), anchor(3, b"stale"), 3),
            ("both", anchor(2, b"stale"), anchor(3, b"stale"), 2),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("f.txt");
            std::fs::write(&path, text).unwrap();
            let args = serde_json::json!({
                "scope": dir.path().to_str().unwrap(),
                "files": [{"path": path.to_str().unwrap(), "mode": "hash",
                           "edits": [{"start": start, "end": end, "content": "X"}]}],
            });
            let out = tool_write(
                &args,
                &fresh_bloom(),
                WalkConfig::default(),
                None,
                &no_limit(),
            )
            .unwrap_err();
            assert!(
                out.contains(&format!("Hash mismatch at line {named} (")),
                "{case}: {out}"
            );
            assert_eq!(out.matches("Hash mismatch").count(), 1, "{case}: {out}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{case}");
        }
    }
}
