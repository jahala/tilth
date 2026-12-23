use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use tilth_core::canonical;

use dashmap::DashMap;
use rayon::prelude::*;

use crate::format;
use crate::search::blast::{Blast, BlastQuery};
use crate::timeout::TimeLimit;
use crate::util::WriteOutcome;
use tilth_core::error::TilthError;
use tilth_core::index::bloom::BloomFilterCache;
use tilth_core::search::walk::WalkConfig;
use tilth_core::shown;

/// One write guard per file, keyed by [`normalize_path_key`].
///
/// [`detect_duplicate_paths`] only sees one batch, so it cannot stop a
/// second, concurrent `apply_batch` call from landing on a file mid-edit.
/// Both would verify against the same snapshot and both would rename,
/// dropping one edit while telling both callers "Applied". Holding this
/// guard across the read → verify → write pass makes the loser read the
/// winner's output and either apply cleanly on top or report a hash
/// mismatch.
///
/// Guards are per process. Two tilth processes editing one file still race,
/// which is why the write itself re-checks the file's content immediately
/// before the rename.
///
/// Entries are never removed: a file edited once costs a key and an `Arc` for
/// the process lifetime, and evicting one would race a caller that already
/// cloned it.
static IN_FLIGHT: LazyLock<DashMap<PathBuf, Arc<Mutex<()>>>> = LazyLock::new(DashMap::new);

fn file_guard(path: &Path) -> Arc<Mutex<()>> {
    Arc::clone(&IN_FLIGHT.entry(normalize_path_key(path)).or_default())
}

/// Why a hash edit refuses a file that is not UTF-8.
const NOT_UTF8: &str =
    "holds bytes that are not UTF-8, which a hash edit would rewrite as U+FFFD; nothing was written";

/// What a file's section says when its edits leave every byte as it was.
const UNCHANGED: &str = "unchanged: the edits leave the file as it was; nothing was written";

/// What [`UNCHANGED`] adds when an edit's content ends in a line break,
/// which ends its last line rather than adding an empty one.
const FINAL_BREAK: &str = "a final \\n in content ends its last line; \\n\\n adds an empty line";

/// A single edit operation targeting a line range by hash anchors.
#[derive(Debug, Clone)]
pub struct Edit {
    pub start_line: usize,
    pub start_hash: u16,
    pub end_line: usize,
    pub end_hash: u16,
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
}

/// One file's worth of work for a batch `tilth_write` (hash mode). Parse errors are deferred
/// onto the task so a malformed entry surfaces as a per-file failure instead of
/// aborting the whole batch.
#[derive(Debug)]
pub enum FileEditTask {
    Ready { path: PathBuf, edits: Vec<Edit> },
    ParseError { label: String, msg: String },
}

/// Per-edit diff: old lines removed vs new lines added.
#[derive(Debug)]
struct EditDiff {
    /// Original line number (pre-edit) for `-` lines.
    old_start: usize,
    /// Adjusted line number (post-edit) for `+` lines.
    new_start: usize,
    old_lines: Vec<String>,
    new_lines: Vec<String>,
}

/// Result of applying edits to a file. Internal — callers go through
/// [`apply_batch`], which renders the per-file outcome to a Markdown section.
#[derive(Debug)]
enum EditResult {
    /// All edits applied successfully.
    Applied {
        /// Compact diff showing `-`/`+` lines per edit site.
        diff: String,
        /// Hashlined context around edit sites (existing behavior).
        context: String,
        /// Rendered `── parse ──` block when the edit introduced new
        /// tree-sitter `ERROR`/`MISSING` nodes; `None` otherwise.
        parse: Option<String>,
        /// The file's text before and after the edits. `None` for an empty
        /// list of edits, which reads nothing.
        change: Option<Change>,
    },
    /// The edits leave every byte as it was, so nothing was written.
    Unchanged {
        /// Hashlined context around edit sites, as [`Self::Applied`] has.
        context: String,
    },
    /// One or more hashes didn't match current content.
    HashMismatch(String),
}

/// Apply a batch of edits to a file.
///
/// 1. Read file into lines
/// 2. Verify ALL hashes before applying ANY edit (fail-fast)
/// 3. Splice replacements, last first: every line not replaced keeps its
///    bytes, ending included ([`splice`])
/// 4. Write file, unless the edits leave every byte as it was
/// 5. Return hashlined context around edit sites
#[expect(clippy::too_many_lines, reason = "split by responsibility in #315")]
fn apply_edits(path: &Path, edits: &[Edit]) -> Result<EditResult, TilthError> {
    if edits.is_empty() {
        return Ok(EditResult::Applied {
            diff: String::new(),
            context: String::new(),
            parse: None,
            change: None,
        });
    }

    // Held until this file's replacement is renamed into place, so a
    // concurrent call verifies against the content this one leaves behind.
    let guard = file_guard(path);
    let _in_flight = guard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Read file
    // Strict: the file is written back line by line, and the lossy text
    // would turn every byte that is not UTF-8 into U+FFFD.
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a hash edit writes the file back and must keep every byte"
    )]
    let content = tilth_core::source::read_to_string(path).map_err(|e| match e.kind() {
        io::ErrorKind::InvalidData => TilthError::IoError {
            path: path.to_path_buf(),
            source: io::Error::new(io::ErrorKind::InvalidData, NOT_UTF8),
        },
        _ => TilthError::from_io(path, e, || None),
    })?;

    let lines = Line::split(&content);
    let total = lines.len();
    let lines_noun = format::noun(total, "line", "lines");

    // Phase 1: Verify all hashes
    let mut mismatches: Vec<String> = Vec::new();

    for edit in edits {
        // Bounds check
        if edit.start_line < 1 || edit.start_line > total {
            mismatches.push(format!(
                "Line {} out of bounds (file has {total} {lines_noun})",
                edit.start_line
            ));
            continue;
        }
        if edit.end_line < 1 || edit.end_line > total {
            mismatches.push(format!(
                "Line {} out of bounds (file has {total} {lines_noun})",
                edit.end_line
            ));
            continue;
        }
        if edit.end_line < edit.start_line {
            mismatches.push(format!(
                "Invalid range: {}-{} (end < start)",
                edit.start_line, edit.end_line
            ));
            continue;
        }

        // Verify start hash
        let start_idx = edit.start_line - 1;
        let start_actual_hash = format::line_hash(lines[start_idx].text.as_bytes());
        if start_actual_hash != edit.start_hash {
            let context_start = start_idx.saturating_sub(2);
            let context_end = (start_idx + 3).min(total);
            let hashlined = format::hashlines_of(
                lines[context_start..context_end].iter().map(Line::text),
                (context_start + 1) as u32,
            );
            mismatches.push(format!(
                "Hash mismatch at line {} (expected {:03x}, got {:03x}):\n{}",
                edit.start_line, edit.start_hash, start_actual_hash, hashlined
            ));
            continue;
        }

        // Verify end hash if different line
        if edit.end_line != edit.start_line {
            let end_idx = edit.end_line - 1;
            let end_actual_hash = format::line_hash(lines[end_idx].text.as_bytes());
            if end_actual_hash != edit.end_hash {
                let context_start = end_idx.saturating_sub(2);
                let context_end = (end_idx + 3).min(total);
                let hashlined = format::hashlines_of(
                    lines[context_start..context_end].iter().map(Line::text),
                    (context_start + 1) as u32,
                );
                mismatches.push(format!(
                    "Hash mismatch at line {} (expected {:03x}, got {:03x}):\n{}",
                    edit.end_line, edit.end_hash, end_actual_hash, hashlined
                ));
            }
        }
    }

    if !mismatches.is_empty() {
        return Ok(EditResult::HashMismatch(mismatches.join("\n\n")));
    }

    // Check for overlapping ranges
    let mut range_check: Vec<(usize, usize)> =
        edits.iter().map(|e| (e.start_line, e.end_line)).collect();
    range_check.sort_by_key(|&(s, _)| s);
    for pair in range_check.windows(2) {
        if pair[0].1 >= pair[1].0 {
            return Err(TilthError::InvalidQuery {
                query: format!(
                    "lines {}-{} and {}-{}",
                    pair[0].0, pair[0].1, pair[1].0, pair[1].1
                ),
                reason: "overlapping edit ranges in batch".into(),
            });
        }
    }

    // Capture old lines for each edit before applying (for diff output).
    // Ordered by edit index so we can zip with edits later.
    let old_snapshots: Vec<Vec<String>> = edits
        .iter()
        .map(|edit| {
            let start_idx = edit.start_line - 1;
            let end_idx = edit.end_line;
            lines[start_idx..end_idx]
                .iter()
                .map(|line| line.text.to_string())
                .collect()
        })
        .collect();

    // Phase 2: Apply edits, every line they do not replace kept as it was
    let owned = splice(&content, lines, edits);

    // Phase 3: Write file
    let output: String = owned
        .iter()
        .flat_map(|line| [line.text(), line.end])
        .collect();

    // Write atomically: temp file in the same directory, then rename so a
    // crash or full-disk mid-write never corrupts the original. Permissions
    // on the temp are set to match the original before rename. The rename is
    // conditional on the file still holding what Phase 1 verified, so a writer
    // this process cannot see (another tilth process) costs the caller a
    // retryable error instead of costing the other writer its edit.
    let changed = output != content;
    if changed {
        let outcome = crate::util::atomic_write_bytes_if_unchanged(
            path,
            output.as_bytes(),
            content.as_bytes(),
        )
        .map_err(|e| TilthError::IoError {
            path: path.to_path_buf(),
            source: e,
        })?;
        if outcome == WriteOutcome::Stale {
            return Err(TilthError::ConcurrentModification {
                path: path.to_path_buf(),
            });
        }
    }

    // Phase 4: Build diffs and context around each edit site.
    // Process edits in start_line order. Track cumulative offset since
    // earlier edits shift later line numbers.
    let mut ctx_order: Vec<usize> = (0..edits.len()).collect();
    ctx_order.sort_by_key(|&i| edits[i].start_line);

    let mut offset: isize = 0;
    let mut contexts: Vec<String> = Vec::new();
    let mut diffs: Vec<EditDiff> = Vec::with_capacity(edits.len());

    for &idx in &ctx_order {
        let edit = &edits[idx];
        let adjusted = ((edit.start_line as isize - 1) + offset).max(0) as usize;
        let old_count = edit.end_line - edit.start_line + 1;
        let new_count = edit.lines().len();
        let new_lines: Vec<String> = owned[adjusted..adjusted + new_count]
            .iter()
            .map(|line| line.text.to_string())
            .collect();

        // Collect diff data. `-` lines use original positions; `+` lines use
        // offset-adjusted positions so line numbers match the written file.
        let new_start = (adjusted + 1).max(1);
        diffs.push(EditDiff {
            old_start: edit.start_line,
            new_start,
            old_lines: old_snapshots[idx].clone(),
            new_lines,
        });

        // Build hashlined context (existing behavior)
        let context_start = adjusted.saturating_sub(5);
        let context_end = (adjusted + new_count + 5).min(owned.len());
        if context_start < context_end {
            let hashlined = format::hashlines_of(
                owned[context_start..context_end].iter().map(Line::text),
                (context_start + 1) as u32,
            );
            contexts.push(hashlined);
        }

        offset += new_count as isize - old_count as isize;
    }

    let context = contexts.join("\n---\n");
    if !changed {
        return Ok(EditResult::Unchanged { context });
    }
    let diff = format_diffs(&diffs);

    let parse = super::parse_check::check(path, &content, &output)
        .as_ref()
        .map(super::parse_check::format_report);

    Ok(EditResult::Applied {
        diff,
        context,
        parse,
        change: Some(Change {
            before: content,
            after: output,
        }),
    })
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
    /// Owned only for a first line given back the file's byte-order mark.
    text: Cow<'a, str>,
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
                Line {
                    text: Cow::Borrowed(text),
                    end,
                }
            })
            .collect()
    }

    fn text(&self) -> &str {
        &self.text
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

/// `lines`, the lines of the file `content`, with each edit's lines put in
/// place of those it replaces. The new lines take the break of the first
/// line they replace ([`Line::break_at`]); the endings content sends
/// between them are dropped, as an agent on any platform sends `\n`. The
/// file keeps its byte-order mark, and whether it ends in a line break.
fn splice<'a>(content: &'a str, mut lines: Vec<Line<'a>>, edits: &'a [Edit]) -> Vec<Line<'a>> {
    let ends_open = lines.last().is_none_or(|line| line.end.is_empty());
    let first_break = Line::break_at(&lines, 0);
    let mut by_start: Vec<&Edit> = edits.iter().collect();
    // Last first, so the line numbers of the edits still to apply hold.
    by_start.sort_by_key(|edit| std::cmp::Reverse(edit.start_line));
    for edit in by_start {
        let start = edit.start_line - 1;
        let end = Line::break_at(&lines, start);
        let new = edit.lines().into_iter().map(|text| Line {
            text: Cow::Borrowed(text),
            end,
        });
        lines.splice(start..edit.end_line, new);
    }
    match lines.last_mut() {
        Some(last) if ends_open => last.end = "",
        // With every line deleted, a file that ended in a line break holds
        // one empty line, as it always has.
        None if !ends_open => lines.push(Line {
            text: Cow::Borrowed(""),
            end: first_break,
        }),
        _ => {}
    }
    // The mark is invisible in the line an agent reads, so content put in
    // place of the first line rarely holds it.
    let mark = &content[..content.len() - tilth_core::source::strip_bom(content).len()];
    if let Some(first) = lines.first_mut() {
        if !first.text.starts_with(mark) {
            first.text = Cow::Owned(format!("{mark}{}", first.text));
        }
    }
    lines
}

/// What `edits` wrote where, in line order: the lines each replaced, by
/// their numbers before the edit, and the lines and bytes put there.
fn written(edits: &[Edit]) -> String {
    let mut by_line: Vec<&Edit> = edits.iter().collect();
    by_line.sort_by_key(|e| e.start_line);
    let each: Vec<String> = by_line
        .iter()
        .map(|e| {
            let span = if e.end_line == e.start_line {
                format!("L{}", e.start_line)
            } else {
                format!("L{}-{}", e.start_line, e.end_line)
            };
            let (lines, bytes) = (e.lines().len(), e.content.len());
            format!(
                "{span} replaced with {lines} {}, {bytes} {}",
                format::noun(lines, "line", "lines"),
                format::noun(bytes, "byte", "bytes")
            )
        })
        .collect();
    format!("edited: {}", each.join("; "))
}

/// Format per-edit diffs as compact `-`/`+` blocks with hashline anchors.
fn format_diffs(diffs: &[EditDiff]) -> String {
    if diffs.is_empty() {
        return String::new();
    }

    let mut out = String::from("\u{2500}\u{2500} diff \u{2500}\u{2500}");

    for (i, d) in diffs.iter().enumerate() {
        if i > 0 {
            out.push_str("\n\n");
        } else {
            out.push('\n');
        }

        // Header: line range (uses original positions for orientation)
        let old_end = d.old_start + d.old_lines.len().saturating_sub(1);
        if d.old_lines.len() <= 1 && d.new_lines.len() <= 1 {
            let _ = write!(out, ":{}", d.old_start);
        } else {
            let new_end = d.new_start + d.new_lines.len().saturating_sub(1);
            let end = old_end.max(new_end);
            let _ = write!(out, ":{}-{}", d.old_start, end);
        }

        // Removed lines with hashline anchors (original line numbers)
        for (j, line) in d.old_lines.iter().enumerate() {
            let num = d.old_start + j;
            let hash = format::line_hash(line.as_bytes());
            let _ = write!(out, "\n- {num}:{hash:03x}|{line}");
        }

        // Added lines with hashline anchors (post-edit line numbers)
        for (j, line) in d.new_lines.iter().enumerate() {
            let num = d.new_start + j;
            let hash = format::line_hash(line.as_bytes());
            let _ = write!(out, "\n+ {num}:{hash:03x}|{line}");
        }
    }

    out
}

/// Build a stable dedup key for a path. Canonicalise first (resolves symlinks
/// and `.`/`..` when the file exists), fall back to a lexical normalization
/// (strips `CurDir` components, walks `ParentDir` against the in-memory
/// stack — catches not-yet-created aliases like `new.rs` vs `./new.rs`)
/// then to the raw path. On macOS (commonly case-insensitive APFS) the key
/// is ASCII-lowercased so `Foo.rs` and `FOO.RS` collide; false-positive
/// collisions on case-sensitive APFS configs are preferred over
/// false-negatives that race two writers against the same inode.
///
/// **No working-directory reads.** `std::path::absolute(p)` was previously
/// used here, but it reads the process's working directory, which a test
/// used to change while others ran, so the same path could get two keys
/// (a flaky `dedup_catches_nonexistent_alias_spellings`). Pure-lexical
/// normalization keeps the key a function of the path alone.
pub(crate) fn normalize_path_key(path: &Path) -> PathBuf {
    let mut key = canonical::path(path).unwrap_or_else(|_| lexical_normalize(path));
    if cfg!(target_os = "macos") {
        key.as_mut_os_string().make_ascii_lowercase();
    }
    key
}

/// Lexical-only path normalization: skip `CurDir`, walk `ParentDir`
/// against the component stack, leave the rest in order. Does not touch
/// the filesystem or the working directory, so it's deterministic under
/// parallel tests.
///
/// `ParentDir` handling depends on what's already on the stack:
///   * If the last component is a real (`Normal`) name, pop it —
///     `a/../b.rs` collapses to `b.rs`.
///   * If the stack is empty or only contains `..` markers AND the path
///     is relative, push `..` — `../foo.rs` stays `../foo.rs` (else it
///     would collapse to `foo.rs`, which is a different file on disk).
///   * If absolute and at root, `..` is a no-op (Linux semantics:
///     `/.. == /`).
///
/// The result is that two paths produce the same key iff they refer to
/// the same logical target through the lexical lens — `foo.rs` and
/// `./foo.rs` collide; `a/../b.rs` and `b.rs` collide; **`../foo.rs`
/// and `foo.rs` do NOT collide** (different parent dirs).
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut is_absolute = false;
    // Count of `Normal` segments currently on the stack. Lets us decide
    // in O(1) whether `..` can pop something real (vs. needing to be
    // preserved as an unresolved `..` in a relative path).
    let mut normal_count: usize = 0;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                is_absolute = true;
                out.push(component.as_os_str());
            }
            Component::Normal(_) => {
                out.push(component.as_os_str());
                normal_count += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_count > 0 {
                    out.pop();
                    normal_count -= 1;
                } else if !is_absolute {
                    // Preserve unresolved `..` in relative paths.
                    out.push("..");
                }
                // Absolute path with `..` at root → no-op.
            }
        }
    }
    out
}

/// Return an error if any two `Ready` tasks resolve to the same file. Called
/// from `apply_batch` before any worker starts so the invariant lives with
/// the code that depends on it. [`IN_FLIGHT`] would serialize such a pair
/// rather than lose an edit, but two entries for one file in a single batch
/// are a malformed request: the second set of hashes was computed against
/// content the first set is about to replace, so it can only fail.
pub(crate) fn detect_duplicate_paths(tasks: &[FileEditTask]) -> Option<String> {
    use std::collections::HashSet;
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for task in tasks {
        if let FileEditTask::Ready { path, .. } = task {
            if !seen.insert(normalize_path_key(path)) {
                return Some(format!(
                    "duplicate file path in batch: {} — group all edits for a file under one entry",
                    shown::path(path)
                ));
            }
        }
    }
    None
}

/// One file's `## <path>` section of a `tilth_write` response.
#[derive(Debug)]
pub struct WriteReport {
    /// The whole section, with the echo of what was written.
    pub full: String,
    /// The section without that echo, which a response over its cap shows
    /// instead: it still says what was written where. `None` when the
    /// section echoes nothing, as a failure does.
    pub brief: Option<String>,
}

/// The line between two files' sections.
pub const SECTION_SEPARATOR: &str = "\n\n---\n\n";

/// A batch in which at least one file's edits applied.
#[derive(Debug)]
pub struct BatchApplied {
    /// The section of every task, in task order.
    pub sections: Vec<WriteReport>,
    /// The task paths whose edits applied, in task order.
    pub applied: Vec<PathBuf>,
}

impl BatchApplied {
    /// Every section whole, joined by `---`.
    #[must_use]
    pub fn output(&self) -> String {
        let fulls: Vec<&str> = self.sections.iter().map(|s| s.full.as_str()).collect();
        fulls.join(SECTION_SEPARATOR)
    }
}

/// Apply a batch of file edits in parallel.
///
/// Each task is processed independently — a hash mismatch, parse error, or
/// I/O failure on one file does not block siblings. Output is a series of
/// `## <path>` sections joined by `---`. Returns `Err` only when every file
/// failed; the call is then an error unless another of its files was
/// written. Output ordering
/// matches the input `tasks` — rayon's `par_iter().collect()` preserves
/// index order even though execution order is not deterministic.
///
/// Rejects the whole batch up front when two `Ready` tasks resolve to the
/// same canonical path so workers cannot race writes against the same file.
///
/// The blast radius of an edit lists the callers in the file's package.
/// For a file outside any package they are searched under `scope`, the
/// call's scope or root. Every edit is applied before any caller is
/// searched, and only that search is bounded by `limit`: an edit that has
/// landed is always reported, and a search that runs out of time says its
/// callers were not checked.
pub fn apply_batch(
    tasks: Vec<FileEditTask>,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig,
    show_diff: bool,
    scope: &Path,
    limit: &TimeLimit,
) -> Result<BatchApplied, String> {
    if let Some(msg) = detect_duplicate_paths(&tasks) {
        return Err(msg);
    }

    let (outcomes, queries): (Vec<Result<AppliedFile, String>>, Vec<Option<BlastQuery>>) = tasks
        .into_par_iter()
        .map(|task| match apply_one(task, show_diff, scope) {
            Ok((file, query)) => (Ok(file), query),
            Err(section) => (Err(section), None),
        })
        .unzip();
    let blasts = crate::search::blast::blast_within(queries, bloom, walk, limit);

    let mut sections = Vec::with_capacity(outcomes.len());
    let mut applied = Vec::new();
    for (outcome, blast) in outcomes.into_iter().zip(blasts) {
        match outcome {
            Ok(file) => {
                sections.push(file.section(blast.as_ref()));
                applied.push(file.path);
            }
            Err(full) => sections.push(WriteReport { full, brief: None }),
        }
    }
    let batch = BatchApplied { sections, applied };

    if batch.applied.is_empty() {
        Err(batch.output())
    } else {
        Ok(batch)
    }
}

/// A file whose edits applied, before its callers are searched.
struct AppliedFile {
    path: PathBuf,
    /// The diff, context and parse blocks.
    body: String,
    /// What the edits wrote where, and the parse block.
    brief: String,
}

impl AppliedFile {
    /// The file's `## <path>` section, ending in its blast radius.
    fn section(&self, blast: Option<&Blast>) -> WriteReport {
        // Echo the resolved absolute path in the success header so a write
        // that landed in a different worktree than the agent intended is
        // visible.
        let abs = canonical::path(&self.path).unwrap_or_else(|_| self.path.clone());
        let heading = format!("## {}", shown::path(&abs));
        let with = |body: &str| {
            let body = format!("{body}{}", blast.map(Blast::to_string).unwrap_or_default());
            if body.is_empty() {
                heading.clone()
            } else {
                format!("{heading}\n{body}")
            }
        };
        WriteReport {
            full: with(&self.body),
            brief: Some(with(&self.brief)),
        }
    }
}

/// Apply one task's edits, with what its blast radius looks for if they
/// touched a definition. A file that failed comes back as its finished
/// section.
fn apply_one(
    task: FileEditTask,
    show_diff: bool,
    scope: &Path,
) -> Result<(AppliedFile, Option<BlastQuery>), String> {
    let (path, edits) = match task {
        FileEditTask::ParseError { label, msg } => {
            return Err(format!("## {}\nerror: {msg}", shown::path(&label)));
        }
        FileEditTask::Ready { path, edits } => (path, edits),
    };
    match render_applied(&path, &edits, show_diff) {
        Ok(Rendered {
            body,
            brief,
            change,
        }) => {
            // An edit that changed nothing has no callers to warn about.
            let query = change.and_then(|change| {
                let abs_path = canonical::path(&path).unwrap_or_else(|_| path.clone());
                // Callers are searched in the file's package, or in the
                // call's scope for a file outside any package.
                let scope = tilth_core::lang::package_root(&abs_path).unwrap_or(scope);
                crate::search::blast::blast_query(&path, &change.before, &change.after, scope)
            });
            Ok((AppliedFile { path, body, brief }, query))
        }
        Err(msg) => Err(format!("## {}\n{msg}", shown::path(&path))),
    }
}

/// An applied file's section, before its blast radius.
pub(crate) struct Rendered {
    /// The diff, context and parse blocks.
    body: String,
    /// The body without the diff and context: the line that says what each
    /// edit wrote where, and the parse block.
    brief: String,
    /// The file's text before and after, when the edits changed a byte.
    change: Option<Change>,
}

/// Apply `edits` to `path` and render what they did.
pub(crate) fn render_applied(
    path: &Path,
    edits: &[Edit],
    show_diff: bool,
) -> Result<Rendered, String> {
    match apply_edits(path, edits).map_err(|e| e.to_string())? {
        EditResult::Applied {
            diff,
            context,
            parse,
            change,
        } => {
            let mut brief = written(edits);
            if let Some(parse) = &parse {
                brief.push_str("\n\n");
                brief.push_str(parse);
            }
            let mut output = String::new();
            if show_diff && !diff.is_empty() {
                output.push_str(&diff);
                if !context.is_empty() {
                    output.push_str("\n\n");
                }
            }
            if !context.is_empty() {
                output.push_str(&context);
            }
            if let Some(parse) = parse {
                if !output.is_empty() {
                    output.push_str("\n\n");
                }
                output.push_str(&parse);
            }
            Ok(Rendered {
                body: output,
                brief,
                change,
            })
        }
        EditResult::Unchanged { context } => {
            let mut said = UNCHANGED.to_owned();
            if edits.iter().any(|e| e.content.ends_with('\n')) {
                said.push_str(" (");
                said.push_str(FINAL_BREAK);
                said.push(')');
            }
            let body = if context.is_empty() {
                said.clone()
            } else {
                format!("{said}\n{context}")
            };
            Ok(Rendered {
                body,
                brief: said,
                change: None,
            })
        }
        EditResult::HashMismatch(msg) => Err(format!(
            "hash mismatch — file changed since last read:\n\n{msg}"
        )),
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use super::*;

    fn hash_at(content: &str, line: usize) -> u16 {
        let lines: Vec<&str> = content.lines().collect();
        format::line_hash(lines[line - 1].as_bytes())
    }

    #[test]
    fn single_line_replacement() {
        let content = "aaa\nbbb\nccc\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();
        let h = hash_at(content, 2);

        let edits = vec![Edit {
            start_line: 2,
            start_hash: h,
            end_line: 2,
            end_hash: h,
            content: "BBB".into(),
        }];

        let result = apply_edits(&path, &edits).unwrap();
        match result {
            EditResult::Applied { diff, context, .. } => {
                assert!(
                    diff.contains("- 2:"),
                    "diff should have removed line: {diff}"
                );
                assert!(diff.contains("+ 2:"), "diff should have added line: {diff}");
                assert!(
                    diff.contains("|bbb"),
                    "diff should show old content: {diff}"
                );
                assert!(
                    diff.contains("|BBB"),
                    "diff should show new content: {diff}"
                );
                assert!(!context.is_empty(), "context should not be empty");
            }
            other => panic!("expected an applied edit: {other:?}"),
        }
    }

    #[test]
    fn multi_line_replacement_fewer_lines() {
        let content = "aaa\nbbb\nccc\nddd\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();
        let h2 = hash_at(content, 2);
        let h3 = hash_at(content, 3);

        let edits = vec![Edit {
            start_line: 2,
            start_hash: h2,
            end_line: 3,
            end_hash: h3,
            content: "XYZ".into(),
        }];

        let result = apply_edits(&path, &edits).unwrap();
        match result {
            EditResult::Applied { diff, .. } => {
                assert!(diff.contains("|bbb"), "old line 2: {diff}");
                assert!(diff.contains("|ccc"), "old line 3: {diff}");
                assert!(diff.contains("|XYZ"), "new line: {diff}");
                // Should have 2 removed lines and 1 added line
                let minus_count = diff.lines().filter(|l| l.starts_with("- ")).count();
                let plus_count = diff.lines().filter(|l| l.starts_with("+ ")).count();
                assert_eq!(minus_count, 2, "should remove 2 lines");
                assert_eq!(plus_count, 1, "should add 1 line");
            }
            other => panic!("expected an applied edit: {other:?}"),
        }
    }

    #[test]
    fn multi_line_replacement_more_lines() {
        let content = "aaa\nbbb\nccc\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();
        let h2 = hash_at(content, 2);

        let edits = vec![Edit {
            start_line: 2,
            start_hash: h2,
            end_line: 2,
            end_hash: h2,
            content: "X1\nX2\nX3".into(),
        }];

        let result = apply_edits(&path, &edits).unwrap();
        match result {
            EditResult::Applied { diff, .. } => {
                let minus_count = diff.lines().filter(|l| l.starts_with("- ")).count();
                let plus_count = diff.lines().filter(|l| l.starts_with("+ ")).count();
                assert_eq!(minus_count, 1, "should remove 1 line");
                assert_eq!(plus_count, 3, "should add 3 lines");
            }
            other => panic!("expected an applied edit: {other:?}"),
        }
    }

    #[test]
    fn line_deletion() {
        let content = "aaa\nbbb\nccc\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();
        let h2 = hash_at(content, 2);

        let edits = vec![Edit {
            start_line: 2,
            start_hash: h2,
            end_line: 2,
            end_hash: h2,
            content: String::new(),
        }];

        let result = apply_edits(&path, &edits).unwrap();
        match result {
            EditResult::Applied { diff, .. } => {
                let minus_count = diff.lines().filter(|l| l.starts_with("- ")).count();
                let plus_count = diff.lines().filter(|l| l.starts_with("+ ")).count();
                assert_eq!(minus_count, 1, "should remove 1 line");
                assert_eq!(plus_count, 0, "should add 0 lines");
                assert!(diff.contains("|bbb"), "should show deleted content: {diff}");
            }
            other => panic!("expected an applied edit: {other:?}"),
        }

        // Verify file content
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, "aaa\nccc\n");
    }

    #[test]
    fn multiple_edits_batch() {
        let content = "aaa\nbbb\nccc\nddd\neee\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();
        let h1 = hash_at(content, 1);
        let h4 = hash_at(content, 4);

        let edits = vec![
            Edit {
                start_line: 1,
                start_hash: h1,
                end_line: 1,
                end_hash: h1,
                content: "AAA".into(),
            },
            Edit {
                start_line: 4,
                start_hash: h4,
                end_line: 4,
                end_hash: h4,
                content: "DDD".into(),
            },
        ];

        let result = apply_edits(&path, &edits).unwrap();
        match result {
            EditResult::Applied { diff, .. } => {
                assert!(diff.contains("|aaa"), "should show old line 1: {diff}");
                assert!(diff.contains("|AAA"), "should show new line 1: {diff}");
                assert!(diff.contains("|ddd"), "should show old line 4: {diff}");
                assert!(diff.contains("|DDD"), "should show new line 4: {diff}");
            }
            other => panic!("expected an applied edit: {other:?}"),
        }

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, "AAA\nbbb\nccc\nDDD\neee\n");
    }

    #[test]
    fn empty_edits_no_diff() {
        let content = "aaa\nbbb\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();

        let result = apply_edits(&path, &[]).unwrap();
        match result {
            EditResult::Applied { diff, context, .. } => {
                assert!(diff.is_empty(), "diff should be empty for no edits");
                assert!(context.is_empty(), "context should be empty for no edits");
            }
            other => panic!("expected an applied edit: {other:?}"),
        }
    }

    #[test]
    fn diff_header_format() {
        let content = "aaa\nbbb\nccc\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();
        let h2 = hash_at(content, 2);

        let edits = vec![Edit {
            start_line: 2,
            start_hash: h2,
            end_line: 2,
            end_hash: h2,
            content: "BBB".into(),
        }];

        let result = apply_edits(&path, &edits).unwrap();
        match result {
            EditResult::Applied { diff, .. } => {
                assert!(
                    diff.starts_with("\u{2500}\u{2500} diff \u{2500}\u{2500}"),
                    "should start with diff header: {diff}"
                );
                assert!(
                    diff.contains(":2"),
                    "should have line number in header: {diff}"
                );
            }
            other => panic!("expected an applied edit: {other:?}"),
        }
    }

    #[test]
    fn unicode_content_in_diff() {
        let content = "hello\n日本語テスト\nworld\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();
        let h2 = hash_at(content, 2);

        let edits = vec![Edit {
            start_line: 2,
            start_hash: h2,
            end_line: 2,
            end_hash: h2,
            content: "中文测试".into(),
        }];

        let result = apply_edits(&path, &edits).unwrap();
        match result {
            EditResult::Applied { diff, .. } => {
                assert!(diff.contains("|日本語テスト"), "old unicode: {diff}");
                assert!(diff.contains("|中文测试"), "new unicode: {diff}");
            }
            other => panic!("expected an applied edit: {other:?}"),
        }
    }

    #[test]
    fn batch_edit_offset_line_numbers() {
        // Edit 1 deletes line 2 (shifts subsequent lines up by 1).
        // Edit 2 replaces line 5. In the new file, original line 5 is at line 4.
        // The diff `+` lines for edit 2 should show line 4, not line 5.
        let content = "aaa\nbbb\nccc\nddd\neee\nfff\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();
        let h2 = hash_at(content, 2);
        let h5 = hash_at(content, 5);

        let edits = vec![
            Edit {
                start_line: 2,
                start_hash: h2,
                end_line: 2,
                end_hash: h2,
                content: String::new(), // delete line 2
            },
            Edit {
                start_line: 5,
                start_hash: h5,
                end_line: 5,
                end_hash: h5,
                content: "EEE".into(),
            },
        ];

        let result = apply_edits(&path, &edits).unwrap();
        match result {
            EditResult::Applied { diff, .. } => {
                // Edit 1: `-` at original line 2, no `+` lines
                assert!(
                    diff.contains("- 2:"),
                    "edit 1 should show removed line 2: {diff}"
                );
                // Edit 2: `-` at original line 5, `+` at adjusted line 4
                assert!(
                    diff.contains("- 5:"),
                    "edit 2 should show removed original line 5: {diff}"
                );
                assert!(
                    diff.contains("+ 4:"),
                    "edit 2 should show added at adjusted line 4: {diff}"
                );
                assert!(
                    diff.contains("|EEE"),
                    "edit 2 should show new content: {diff}"
                );
            }
            other => panic!("expected an applied edit: {other:?}"),
        }

        // Verify final file
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, "aaa\nccc\nddd\nEEE\nfff\n");
    }

    #[test]
    fn batch_edit_insertion_shifts_lines() {
        // Edit 1 expands line 1 to 3 lines (+2 offset).
        // Edit 2 replaces line 3. In the new file, original line 3 is at line 5.
        let content = "aaa\nbbb\nccc\nddd\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();
        let h1 = hash_at(content, 1);
        let h3 = hash_at(content, 3);

        let edits = vec![
            Edit {
                start_line: 1,
                start_hash: h1,
                end_line: 1,
                end_hash: h1,
                content: "A1\nA2\nA3".into(), // 1 line -> 3 lines
            },
            Edit {
                start_line: 3,
                start_hash: h3,
                end_line: 3,
                end_hash: h3,
                content: "CCC".into(),
            },
        ];

        let result = apply_edits(&path, &edits).unwrap();
        match result {
            EditResult::Applied { diff, .. } => {
                // Edit 2: `+` should be at adjusted line 5 (original 3 + offset 2)
                assert!(
                    diff.contains("+ 5:"),
                    "edit 2 should show added at adjusted line 5: {diff}"
                );
            }
            other => panic!("expected an applied edit: {other:?}"),
        }

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, "A1\nA2\nA3\nbbb\nCCC\nddd\n");
    }

    // ----------------------------------------------------------------- batch

    fn ready_task(path: PathBuf, edits: Vec<Edit>) -> FileEditTask {
        FileEditTask::Ready { path, edits }
    }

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
    fn batch_two_files_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, "aaa\nbbb\n").unwrap();
        std::fs::write(&b, "ccc\nddd\n").unwrap();
        let ha = hash_at("aaa\nbbb\n", 1);
        let hb = hash_at("ccc\nddd\n", 2);

        let tasks = vec![
            ready_task(
                a.clone(),
                vec![Edit {
                    start_line: 1,
                    start_hash: ha,
                    end_line: 1,
                    end_hash: ha,
                    content: "AAA".into(),
                }],
            ),
            ready_task(
                b.clone(),
                vec![Edit {
                    start_line: 2,
                    start_hash: hb,
                    end_line: 2,
                    end_hash: hb,
                    content: "DDD".into(),
                }],
            ),
        ];

        let out = apply_batch(
            tasks,
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .expect("batch should succeed")
        .output();
        // The success header echoes the resolved absolute (canonicalized) path.
        let a_abs = canonical::path(&a).unwrap();
        let b_abs = canonical::path(&b).unwrap();
        assert!(out.contains(&format!("## {}", shown::path(&a_abs))));
        assert!(out.contains(&format!("## {}", shown::path(&b_abs))));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "AAA\nbbb\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "ccc\nDDD\n");
    }

    #[test]
    fn batch_partial_failure_does_not_block_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.txt");
        let bad = dir.path().join("bad.txt");
        std::fs::write(&good, "x\n").unwrap();
        std::fs::write(&bad, "y\n").unwrap();
        let h_good = hash_at("x\n", 1);

        let tasks = vec![
            ready_task(
                good.clone(),
                vec![Edit {
                    start_line: 1,
                    start_hash: h_good,
                    end_line: 1,
                    end_hash: h_good,
                    content: "X".into(),
                }],
            ),
            ready_task(
                bad.clone(),
                vec![Edit {
                    start_line: 1,
                    // wrong hash → HashMismatch on this file only
                    start_hash: 0xFFF,
                    end_line: 1,
                    end_hash: 0xFFF,
                    content: "Y".into(),
                }],
            ),
        ];

        let batch = apply_batch(
            tasks,
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .expect("good half succeeded");
        assert_eq!(
            batch.applied,
            std::slice::from_ref(&good),
            "only the good file applied"
        );
        let out = batch.output();
        assert!(out.contains("hash mismatch"), "bad file reports mismatch");
        assert!(out.contains(&format!("## {}", shown::path(&bad))));
        // good file actually got written
        assert_eq!(std::fs::read_to_string(&good).unwrap(), "X\n");
        // bad file unchanged
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "y\n");
    }

    #[test]
    fn batch_all_failed_returns_err() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, "z\n").unwrap();

        let tasks = vec![ready_task(
            a,
            vec![Edit {
                start_line: 1,
                start_hash: 0xABC,
                end_line: 1,
                end_hash: 0xABC,
                content: "Z".into(),
            }],
        )];

        let err = apply_batch(
            tasks,
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .expect_err("batch with no successes returns Err");
        assert!(err.contains("hash mismatch"));
    }

    #[test]
    fn batch_parse_error_surfaces_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("g.txt");
        std::fs::write(&good, "k\n").unwrap();
        let h = hash_at("k\n", 1);

        let tasks = vec![
            ready_task(
                good.clone(),
                vec![Edit {
                    start_line: 1,
                    start_hash: h,
                    end_line: 1,
                    end_hash: h,
                    content: "K".into(),
                }],
            ),
            FileEditTask::ParseError {
                label: "files[1]".into(),
                msg: "missing 'edits' array".into(),
            },
        ];

        let out = apply_batch(
            tasks,
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .expect("good half kept the batch alive")
        .output();
        assert!(out.contains("## files[1]"));
        assert!(out.contains("error: missing 'edits' array"));
        assert_eq!(std::fs::read_to_string(&good).unwrap(), "K\n");
    }

    // ------------------------------------------------- dedup

    fn ready_noop(path: PathBuf) -> FileEditTask {
        FileEditTask::Ready {
            path,
            edits: vec![],
        }
    }

    #[test]
    fn dedup_catches_nonexistent_alias_spellings() {
        let tasks = vec![
            ready_noop(PathBuf::from("definitely_nonexistent_dedup_target.rs")),
            ready_noop(PathBuf::from("./definitely_nonexistent_dedup_target.rs")),
        ];
        let err = detect_duplicate_paths(&tasks).expect("alias spellings should collide");
        assert!(err.contains("duplicate file path"), "unexpected: {err}");
    }

    #[test]
    fn dedup_allows_distinct_nonexistent_paths() {
        let tasks = vec![
            ready_noop(PathBuf::from("nonexistent_dedup_a.rs")),
            ready_noop(PathBuf::from("nonexistent_dedup_b.rs")),
        ];
        assert!(detect_duplicate_paths(&tasks).is_none());
    }

    /// Pin the race fix: `normalize_path_key` MUST NOT depend on the
    /// working directory, so two spellings of a not-yet-created path get
    /// one key lexically.
    ///
    /// Regression: pre-fix this used `std::path::absolute()`, which reads
    /// the working directory; the test was flaky on Linux CI while a
    /// parallel test changed it.
    #[test]
    fn normalize_path_key_is_cwd_independent() {
        let key_a = normalize_path_key(Path::new("foo.rs"));
        let key_b = normalize_path_key(Path::new("./foo.rs"));
        assert_eq!(
            key_a, key_b,
            "foo.rs and ./foo.rs must normalize identically"
        );

        // `a/../b.rs` should resolve lexically to `b.rs` — same key as `b.rs`.
        let key_c = normalize_path_key(Path::new("a/../b.rs"));
        let key_d = normalize_path_key(Path::new("b.rs"));
        assert_eq!(
            key_c, key_d,
            "a/../b.rs and b.rs must normalize identically"
        );
    }

    /// Two names that differ only in bytes that are not UTF-8 are two files,
    /// so they get two keys.
    #[cfg(unix)]
    #[test]
    fn normalize_path_key_keeps_bytes_that_are_not_utf8() {
        use std::os::unix::ffi::OsStrExt as _;
        let key = |name: &[u8]| normalize_path_key(Path::new(std::ffi::OsStr::from_bytes(name)));
        assert_ne!(key(b"a\xfe.rs"), key(b"a\xff.rs"));
    }

    /// Lexical normalization unit tests — these are the predicates the
    /// `normalize_path_key_is_cwd_independent` test pins as a guarantee.
    #[test]
    fn lexical_normalize_strips_curdir() {
        assert_eq!(
            lexical_normalize(Path::new("./foo.rs")),
            PathBuf::from("foo.rs")
        );
        assert_eq!(
            lexical_normalize(Path::new("a/./b/./c.rs")),
            PathBuf::from("a/b/c.rs")
        );
    }

    #[test]
    fn lexical_normalize_pops_on_parentdir() {
        assert_eq!(
            lexical_normalize(Path::new("a/../b.rs")),
            PathBuf::from("b.rs")
        );
        assert_eq!(
            lexical_normalize(Path::new("a/b/../../c.rs")),
            PathBuf::from("c.rs")
        );
    }

    #[test]
    fn lexical_normalize_preserves_absolute() {
        assert_eq!(
            lexical_normalize(Path::new("/abs/./foo.rs")),
            PathBuf::from("/abs/foo.rs")
        );
        assert_eq!(
            lexical_normalize(Path::new("/foo/../bar.rs")),
            PathBuf::from("/bar.rs")
        );
        // `..` at absolute root is a no-op (Linux: /.. == /).
        assert_eq!(lexical_normalize(Path::new("/..")), PathBuf::from("/"));
    }

    /// `../foo.rs` and `foo.rs` refer to DIFFERENT files (one in parent
    /// dir, one in cwd). The dedup must NOT collide them. Tests the
    /// fix to v1 of `lexical_normalize` which mistakenly popped at empty
    /// stack and collapsed `../foo.rs` → `foo.rs`.
    #[test]
    fn lexical_normalize_preserves_unresolved_parentdir() {
        assert_eq!(
            lexical_normalize(Path::new("../foo.rs")),
            PathBuf::from("../foo.rs")
        );
        // Multi-level: foo/bar/../../../baz.rs → ../baz.rs
        // (foo → +foo, bar → +bar, .. → pop bar, .. → pop foo, .. → push .., baz.rs → +baz.rs)
        assert_eq!(
            lexical_normalize(Path::new("foo/bar/../../../baz.rs")),
            PathBuf::from("../baz.rs")
        );
        // ../foo.rs and foo.rs must NOT produce equal keys.
        assert_ne!(
            normalize_path_key(Path::new("../foo.rs")),
            normalize_path_key(Path::new("foo.rs"))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn dedup_catches_case_aliases_on_macos() {
        // Case-insensitive APFS resolves Foo.rs and FOO.RS to the same inode.
        // normalize_path_key ASCII-lowercases on macOS so the keys collide
        // before two workers can race writes.
        let tasks = vec![
            ready_noop(PathBuf::from("nonexistent_case_target.rs")),
            ready_noop(PathBuf::from("NONEXISTENT_CASE_TARGET.RS")),
        ];
        let err = detect_duplicate_paths(&tasks).expect("case aliases should collide on macOS");
        assert!(err.contains("duplicate file path"), "unexpected: {err}");
    }

    #[test]
    fn apply_batch_rejects_duplicate_paths() {
        // The dedup gate lives inside apply_batch — exercise the integration
        // path so the invariant is locked even if a future caller bypasses
        // the MCP wire layer.
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("dup.txt");
        std::fs::write(&a, "x\n").unwrap();
        let h = hash_at("x\n", 1);

        let make_edit = || Edit {
            start_line: 1,
            start_hash: h,
            end_line: 1,
            end_hash: h,
            content: "X".into(),
        };

        let tasks = vec![
            ready_task(a.clone(), vec![make_edit()]),
            ready_task(a.clone(), vec![make_edit()]),
        ];

        let err = apply_batch(
            tasks,
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .expect_err("duplicate paths must reject the batch");
        assert!(err.contains("duplicate file path"), "unexpected: {err}");
        // File must be untouched — no worker ran.
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "x\n");
    }

    // ------------------------------------------------- cross-call concurrency

    /// Two `apply_batch` calls targeting the SAME file from different threads,
    /// released together by a barrier, editing non-overlapping lines.
    ///
    /// `detect_duplicate_paths` only dedups WITHIN one batch, so it cannot see
    /// a second call. Without per-file serialization both calls verify against
    /// the same pre-edit snapshot, both splice their own copy of the whole
    /// file, and the second rename silently drops the first's edit — while
    /// both callers were told "Applied".
    ///
    /// The invariant is "no silent loss": a caller told Applied must find its
    /// edit on disk. A staleness refusal is the other acceptable outcome — the
    /// one thing that must never happen is a success report for a vanished edit.
    #[test]
    fn concurrent_batches_on_one_file_never_lose_an_edit() {
        const ITERATIONS: usize = 40;
        let bloom = fresh_bloom();

        for i in 0..ITERATIONS {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("shared.txt");
            let content = "aaa\nbbb\nccc\nddd\neee\n";
            std::fs::write(&path, content).unwrap();
            let h1 = hash_at(content, 1);
            let h5 = hash_at(content, 5);

            let barrier = std::sync::Barrier::new(2);
            let one_edit = |line: usize, hash: u16, text: &str| {
                vec![Edit {
                    start_line: line,
                    start_hash: hash,
                    end_line: line,
                    end_hash: hash,
                    content: text.into(),
                }]
            };

            let (res_a, res_b) = std::thread::scope(|s| {
                let a = s.spawn(|| {
                    let task = ready_task(path.clone(), one_edit(1, h1, "AAA"));
                    barrier.wait();
                    apply_batch(
                        vec![task],
                        &bloom,
                        WalkConfig::default(),
                        false,
                        dir.path(),
                        &no_limit(),
                    )
                });
                let b = s.spawn(|| {
                    let task = ready_task(path.clone(), one_edit(5, h5, "EEE"));
                    barrier.wait();
                    apply_batch(
                        vec![task],
                        &bloom,
                        WalkConfig::default(),
                        false,
                        dir.path(),
                        &no_limit(),
                    )
                });
                (a.join().unwrap(), b.join().unwrap())
            });

            let after = std::fs::read_to_string(&path).unwrap();
            if res_a.is_ok() {
                assert!(
                    after.contains("AAA"),
                    "iteration {i}: writer A was told Applied but its edit vanished:\n{after}"
                );
            }
            if res_b.is_ok() {
                assert!(
                    after.contains("EEE"),
                    "iteration {i}: writer B was told Applied but its edit vanished:\n{after}"
                );
            }
            // Serialized rather than merely refused: the second call reads the
            // first's output, so non-overlapping edits both land and neither
            // caller has to retry.
            assert!(
                res_a.is_ok() && res_b.is_ok(),
                "iteration {i}: both non-overlapping edits should apply — a={res_a:?} b={res_b:?}"
            );
            assert_eq!(after, "AAA\nbbb\nccc\nddd\nEEE\n", "iteration {i}");
        }
    }

    // ------------------------------------------------- parse check

    #[test]
    fn apply_batch_surfaces_parse_block_on_introduced_error() {
        // Edit drops the closing brace on a Rust line → new ERROR node →
        // the rendered batch output must carry the `── parse ──` block.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("m.rs");
        let content = "fn a() { 1 }\nfn b() { 2 }\n";
        std::fs::write(&f, content).unwrap();
        let h = hash_at(content, 1);

        let tasks = vec![ready_task(
            f,
            vec![Edit {
                start_line: 1,
                start_hash: h,
                end_line: 1,
                end_hash: h,
                content: "fn a() { 1".into(), // dropped closing brace
            }],
        )];

        let out = apply_batch(
            tasks,
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .expect("edit applies")
        .output();
        assert!(
            out.contains("\u{2500}\u{2500} parse \u{2500}\u{2500}"),
            "introduced error should surface a parse block: {out}"
        );
    }

    /// #307: a file outside any package had its callers searched in the
    /// process's working directory, whatever the call's scope. They are
    /// searched in the scope the call passes.
    #[test]
    fn blast_radius_outside_any_package_searches_the_calls_scope() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib.rs");
        let content = "fn target_zq() {}\n";
        std::fs::write(&lib, content).unwrap();
        std::fs::write(
            dir.path().join("user.rs"),
            "fn user_zq() {\n    target_zq();\n}\n",
        )
        .unwrap();
        let h = hash_at(content, 1);
        let tasks = vec![ready_task(
            lib,
            vec![Edit {
                start_line: 1,
                start_hash: h,
                end_line: 1,
                end_hash: h,
                content: "fn target_zq(n: u8) {}".into(),
            }],
        )];
        let out = apply_batch(
            tasks,
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .expect("the edit applies")
        .output();
        assert!(
            out.contains("user.rs") && out.contains("user_zq"),
            "the caller in the call's scope must be listed: {out}"
        );
    }

    #[test]
    fn apply_batch_no_parse_block_on_clean_edit() {
        // Valid code edited into still-valid code → no `── parse ──` block.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("m.rs");
        let content = "fn a() { 1 }\nfn b() { 2 }\n";
        std::fs::write(&f, content).unwrap();
        let h = hash_at(content, 1);

        let tasks = vec![ready_task(
            f,
            vec![Edit {
                start_line: 1,
                start_hash: h,
                end_line: 1,
                end_hash: h,
                content: "fn a() { 10 }".into(),
            }],
        )];

        let out = apply_batch(
            tasks,
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .expect("edit applies")
        .output();
        assert!(
            !out.contains("\u{2500}\u{2500} parse \u{2500}\u{2500}"),
            "clean edit must not surface a parse block: {out}"
        );
    }

    /// A hash edit on a file that is not UTF-8 refuses and leaves every
    /// byte as it was, with an anchor taken from the file's own read.
    /// Written back from its lossy text, each byte that is not UTF-8
    /// outside the edited lines would become U+FFFD.
    #[test]
    fn a_hash_edit_refuses_a_file_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("latin1.c");
        let bytes = b"/* caf\xe9 */\nint a;\nint b;\n";
        std::fs::write(&path, bytes).unwrap();
        let cache = tilth_core::cache::OutlineCache::new();
        let view = crate::read::tests::read_whole(
            &path,
            crate::read::View::Auto { anchors: true },
            None,
            &cache,
        )
        .unwrap();
        let anchor = view
            .lines()
            .find_map(|line| line.strip_suffix("|int a;"))
            .unwrap();
        let (line, hash) = format::parse_anchor(anchor).unwrap();
        let edits = [Edit {
            start_line: line,
            start_hash: hash,
            end_line: line,
            end_hash: hash,
            content: "int c;".into(),
        }];
        let err = apply_edits(&path, &edits).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "{}: holds bytes that are not UTF-8, which a hash edit would rewrite as U+FFFD; nothing was written",
                shown::path(&path)
            )
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// The callers after a write are for a definition that existed before
    /// it and whose signature it changed, or that it removed or renamed: the
    /// calls that may break (#514). A new definition has no caller yet, and
    /// an edit inside a body or above a definition breaks none.
    #[test]
    fn only_a_changed_removed_or_renamed_signature_lists_callers() {
        let lib = "fn keep(x: u8) -> u8 {\n    x\n}\n\nfn gone(x: u8) -> u8 {\n    x\n}\n";
        let user = "fn user() {\n    keep(1);\n    gone(2);\n    fresh();\n}\n";
        let cases: [(&str, Vec<Edit>, &[&str]); 6] = [
            (
                "a new function",
                vec![edit_line(lib, 4, "\nfn fresh() {}\n")],
                &[],
            ),
            (
                "an edit inside a body",
                vec![edit_line(lib, 2, "    x + 1")],
                &[],
            ),
            (
                "a line added above a definition",
                vec![edit_line(lib, 1, "// keep\nfn keep(x: u8) -> u8 {")],
                &[],
            ),
            (
                "a changed signature",
                vec![edit_line(lib, 1, "fn keep(x: u16) -> u8 {")],
                &["keep: 1 caller"],
            ),
            (
                "a removed function",
                vec![Edit {
                    start_line: 4,
                    start_hash: hash_at(lib, 4),
                    end_line: 7,
                    end_hash: hash_at(lib, 7),
                    content: String::new(),
                }],
                &["gone: 1 caller"],
            ),
            (
                "a renamed function",
                vec![edit_line(lib, 5, "fn went(x: u8) -> u8 {")],
                &["gone: 1 caller"],
            ),
        ];
        for (case, edits, want) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("lib.rs");
            std::fs::write(&path, lib).unwrap();
            std::fs::write(dir.path().join("user.rs"), user).unwrap();
            let out = apply_batch(
                vec![ready_task(path, edits)],
                &fresh_bloom(),
                WalkConfig::default(),
                false,
                dir.path(),
                &no_limit(),
            )
            .expect("the edit applies")
            .output();
            let blast: Vec<&str> = out
                .split("── blast radius ──\n")
                .nth(1)
                .map(|b| b.lines().filter(|l| l.contains(": ")).collect())
                .unwrap_or_default();
            assert_eq!(blast, want, "{case}: {out}");
        }
    }

    /// One edit of `path`'s line `line`, anchored to `text`'s own hash.
    fn edit_line(text: &str, line: usize, content: &str) -> Edit {
        let hash = hash_at(text, line);
        Edit {
            start_line: line,
            start_hash: hash,
            end_line: line,
            end_hash: hash,
            content: content.into(),
        }
    }

    /// A line break ends a line, in `content` as in a file: a final one
    /// adds no empty line after it, and an empty line needs a break of its
    /// own. So `"}\n"` is the one line `}`, as `"}"` is.
    #[test]
    fn a_final_line_break_in_content_ends_its_last_line() {
        let text = "fn a() {\n    one();\n}\n";
        for (content, after) in [
            ("}", text),
            ("}\n", text),
            ("}\n\n", "fn a() {\n    one();\n}\n\n"),
            ("}\n\nfn b() {}\n", "fn a() {\n    one();\n}\n\nfn b() {}\n"),
            ("\n", "fn a() {\n    one();\n\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("f.rs");
            std::fs::write(&path, text).unwrap();
            apply_edits(&path, &[edit_line(text, 3, content)]).unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                after,
                "{content:?}"
            );
        }
    }

    /// An edit that leaves the file as it was says so, and writes nothing:
    /// the file keeps its inode, so no rename replaced it. It used to answer
    /// with the file's lines alone, as a change does.
    #[test]
    fn an_edit_that_changes_nothing_says_so_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.rs");
        let text = "fn a() {\n    one();\n}\n";
        std::fs::write(&path, text).unwrap();
        let inode = |path: &Path| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                Some(std::fs::metadata(path).unwrap().ino())
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                None::<u64>
            }
        };
        let before = inode(&path);
        let out = apply_batch(
            vec![ready_task(path.clone(), vec![edit_line(text, 3, "}\n")])],
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .expect("a change of nothing is no failure")
        .output();
        assert!(out.contains(UNCHANGED), "{out}");
        assert!(out.contains(FINAL_BREAK), "{out}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(inode(&path), before);
    }

    /// An edit that changes nothing, with no line break at the end of its
    /// content, says it changed nothing without the note on line breaks.
    #[test]
    fn a_change_of_nothing_without_a_final_break_leaves_out_its_note() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.rs");
        let text = "fn a() {\n    one();\n}\n";
        std::fs::write(&path, text).unwrap();
        let out = apply_batch(
            vec![ready_task(path, vec![edit_line(text, 2, "    one();")])],
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .unwrap()
        .output();
        assert!(out.contains(UNCHANGED), "{out}");
        assert!(!out.contains(FINAL_BREAK), "{out}");
    }

    /// The context an edit answers with shows an empty line it ends on,
    /// with its anchor. Joined into one text and split again, a final
    /// empty line was dropped, so an edit that added one at the end of the
    /// file seemed to have added nothing.
    #[test]
    fn the_context_shows_an_empty_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.rs");
        let text = "fn a() {\n    one();\n}\n";
        std::fs::write(&path, text).unwrap();
        let out = apply_batch(
            vec![ready_task(path, vec![edit_line(text, 3, "}\n\n")])],
            &fresh_bloom(),
            WalkConfig::default(),
            false,
            dir.path(),
            &no_limit(),
        )
        .unwrap()
        .output();
        let empty = format!("\n4:{:03x}|\n", format::line_hash(b""));
        assert!(out.contains(&empty), "{out}");
    }

    /// A hash mismatch shows the lines around the anchor, an empty last
    /// line of the file among them.
    #[test]
    fn a_mismatch_shows_an_empty_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.rs");
        std::fs::write(&path, "a\nb\n\n").unwrap();
        let stale = Edit {
            start_line: 2,
            start_hash: format::line_hash(b"x"),
            end_line: 2,
            end_hash: format::line_hash(b"x"),
            content: "c".into(),
        };
        let EditResult::HashMismatch(msg) = apply_edits(&path, &[stale]).unwrap() else {
            panic!("a stale anchor must mismatch");
        };
        let empty = format!("\n3:{:03x}|\n", format::line_hash(b""));
        assert!(msg.contains(&empty), "{msg}");
    }

    /// The bytes of a file holding `text` after `edits`.
    fn after_edits(text: &str, edits: &[Edit]) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, text).unwrap();
        apply_edits(&path, edits).unwrap();
        std::fs::read_to_string(&path).unwrap()
    }

    /// One edit of lines `start` to `end` of `text`, anchored to its hashes.
    fn edit_lines(text: &str, start: usize, end: usize, content: &str) -> Edit {
        Edit {
            start_line: start,
            start_hash: hash_at(text, start),
            end_line: end,
            end_hash: hash_at(text, end),
            content: content.into(),
        }
    }

    /// An edit over several lines whose start anchor, end anchor or both
    /// are stale is refused at the first stale line and writes nothing.
    #[test]
    fn a_stale_anchor_at_either_end_of_a_range_is_refused() {
        let text = "a\nb\nc\nd\n";
        let stale = format::line_hash(b"stale");
        for (case, stale_start, stale_end, named) in [
            ("start", true, false, 2),
            ("end", false, true, 3),
            ("both", true, true, 2),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("f.txt");
            std::fs::write(&path, text).unwrap();
            let mut edit = edit_lines(text, 2, 3, "X");
            if stale_start {
                edit.start_hash = stale;
            }
            if stale_end {
                edit.end_hash = stale;
            }
            let EditResult::HashMismatch(msg) = apply_edits(&path, &[edit]).unwrap() else {
                panic!("{case}: a stale anchor must mismatch");
            };
            assert!(
                msg.starts_with(&format!("Hash mismatch at line {named} (")),
                "{case}: {msg}"
            );
            assert_eq!(msg.matches("Hash mismatch").count(), 1, "{case}: {msg}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{case}");
        }
    }

    /// An edit of one line of a file that mixes `\n` and `\r\n` changes that
    /// line alone. It used to give every line the `\r\n` the file held
    /// somewhere (#527).
    #[test]
    fn an_edit_keeps_the_ending_of_every_line_it_does_not_touch() {
        let text = "line1\nline2\r\nline3\nline4\n";
        assert_eq!(
            after_edits(text, &[edit_line(text, 4, "LINE4")]),
            "line1\nline2\r\nline3\nLINE4\n"
        );
        assert_eq!(
            after_edits(text, &[edit_line(text, 2, "LINE2")]),
            "line1\nLINE2\r\nline3\nline4\n"
        );
    }

    /// Lines put in place of others take the ending of the first line they
    /// replace, whatever endings the content sends between them.
    #[test]
    fn new_lines_take_the_ending_of_the_first_line_they_replace() {
        let text = "a\r\nb\nc\r\nd\n";
        for (start, content, after) in [
            (2, "x\ny\nz", "a\r\nx\ny\nz\nd\n"),
            (2, "x\r\ny\r\nz", "a\r\nx\ny\nz\nd\n"),
            (3, "x\ny\nz", "a\r\nb\nx\r\ny\r\nz\r\n"),
        ] {
            assert_eq!(
                after_edits(text, &[edit_lines(text, start, start + 1, content)]),
                after,
                "lines {start}-{} with {content:?}",
                start + 1
            );
        }
    }

    /// A file with no line break at its end keeps none, and a line added
    /// past its end takes the ending of the last line that has one.
    #[test]
    fn an_edit_of_the_last_line_keeps_a_file_without_a_final_break_so() {
        let text = "a\r\nb\nc";
        for (start, end, content, after) in [
            (3, 3, "C", "a\r\nb\nC"),
            (3, 3, "C\nD", "a\r\nb\nC\nD"),
            (3, 3, "", "a\r\nb"),
            (2, 3, "", "a"),
            (1, 3, "x\ny", "x\r\ny"),
        ] {
            assert_eq!(
                after_edits(text, &[edit_lines(text, start, end, content)]),
                after,
                "lines {start}-{end} with {content:?}"
            );
        }
    }

    /// A file keeps its byte-order mark through an edit of its first line.
    /// The mark is invisible in the line an agent reads, so the content it
    /// sends rarely holds it.
    #[test]
    fn an_edit_of_the_first_line_keeps_the_byte_order_mark() {
        for (text, edit, after) in [
            ("\u{feff}a\nb\n", (1, 1, "A"), "\u{feff}A\nb\n"),
            ("\u{feff}a\r\nb\n", (1, 1, "A"), "\u{feff}A\r\nb\n"),
            ("\u{feff}a\nb\n", (1, 1, "\u{feff}A"), "\u{feff}A\nb\n"),
            ("\u{feff}a\nb\n", (1, 1, ""), "\u{feff}b\n"),
            ("\u{feff}a\nb\n", (2, 2, "B"), "\u{feff}a\nB\n"),
        ] {
            let (start, end, content) = edit;
            assert_eq!(
                after_edits(text, &[edit_lines(text, start, end, content)]),
                after,
                "{text:?}, lines {start}-{end} with {content:?}"
            );
        }
    }

    /// The anchors an edit answers with match the file it wrote, so a second
    /// edit of a marked first line applies.
    #[test]
    fn the_context_anchors_the_first_line_with_its_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.py");
        let text = "\u{feff}a\nb\n";
        std::fs::write(&path, text).unwrap();
        let EditResult::Applied { context, .. } =
            apply_edits(&path, &[edit_line(text, 1, "A")]).unwrap()
        else {
            panic!("the edit changes the file");
        };
        let hash = format::line_hash("\u{feff}A".as_bytes());
        assert!(context.contains(&format!("1:{hash:03x}|")), "{context}");
    }

    /// Every file of one to five lines, each ending in `\n` or `\r\n`, with
    /// and without a break at its end, some lines holding a lone `\r`: an
    /// edit of any one line leaves the bytes of every other line as they
    /// were. Every pattern is tried, so no seed is needed.
    #[test]
    fn an_edit_of_one_line_leaves_every_other_line_byte_for_byte() {
        for count in 1..=5_usize {
            for pattern in 0..1_u32 << count {
                for open in [false, true] {
                    let pieces: Vec<String> = (0..count)
                        .map(|i| {
                            let text = if i % 2 == 0 {
                                format!("l{i}")
                            } else {
                                format!("l\r{i}")
                            };
                            let end = if open && i == count - 1 {
                                ""
                            } else if (pattern >> i) & 1 == 1 {
                                "\r\n"
                            } else {
                                "\n"
                            };
                            format!("{text}{end}")
                        })
                        .collect();
                    let text = pieces.concat();
                    for line in 1..=count {
                        let before = pieces[..line - 1].concat();
                        let after = pieces[line..].concat();
                        for content in ["EDIT", "E1\nE2"] {
                            let out = after_edits(&text, &[edit_line(&text, line, content)]);
                            assert!(
                                out.starts_with(&before) && out.ends_with(&after),
                                "{text:?}, line {line} with {content:?}: {out:?}"
                            );
                        }
                        let old = &pieces[line - 1];
                        let end = &old[old.trim_end_matches(['\r', '\n']).len()..];
                        assert_eq!(
                            after_edits(&text, &[edit_line(&text, line, "EDIT")]),
                            format!("{before}EDIT{end}{after}"),
                            "{text:?}, line {line}"
                        );
                    }
                }
            }
        }
    }

    /// A file with one line ending throughout comes out as it did before
    /// each line kept its own ending: these are the bytes that code wrote.
    #[test]
    fn a_file_with_one_ending_throughout_is_written_as_before() {
        for (text, edit, after) in [
            ("a\nb\nc", (3, 3, ""), "a\nb"),
            ("a\r\nb\r\nc", (3, 3, ""), "a\r\nb"),
            ("a\nb", (2, 2, "x\n\n"), "a\nx\n"),
            ("a\n", (1, 1, ""), "\n"),
            ("a\r\n", (1, 1, ""), "\r\n"),
            ("a", (1, 1, ""), ""),
            ("a", (1, 1, "x\ny"), "x\ny"),
            ("a\r\nb\r\n", (2, 2, "x\ny"), "a\r\nx\r\ny\r\n"),
            ("a\nb\n", (2, 2, "x\r\ny"), "a\nx\ny\n"),
            ("a\rb\nc\n", (2, 2, "C"), "a\rb\nC\n"),
        ] {
            let (start, end, content) = edit;
            assert_eq!(
                after_edits(text, &[edit_lines(text, start, end, content)]),
                after,
                "{text:?}, lines {start}-{end} with {content:?}"
            );
        }
    }
}
