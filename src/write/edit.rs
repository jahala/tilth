//! Hash edits: lines of a file replaced at anchors that must still match.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use dashmap::DashMap;
use rayon::prelude::*;

use super::place::crossed;
use super::{
    landed, parse_check, Asked, Call, Diff, Echo, Hunk, Lines, Mismatch, Outcome, Said, Size, Span,
    WriteError,
};
use crate::format;
use crate::search::blast::{blast_query, blast_within, BlastQuery};
use crate::timeout::TimeLimit;
use crate::util::WriteOutcome;
use tilth_core::canonical;
use tilth_core::error::TilthError;
use tilth_core::index::bloom::BloomFilterCache;
use tilth_core::search::walk::WalkConfig;
use tilth_core::shown;

/// One write guard per file, keyed by [`normalize_path_key`].
///
/// [`repeated`] only sees one batch, so it cannot stop a second, concurrent
/// `apply_batch` call from landing on a file mid-edit.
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

/// One file's hash edits, its path let through by the call's boundary.
pub(super) struct FileEdits<'a> {
    pub(super) path: PathBuf,
    /// The path as the call gave it.
    pub(super) given: String,
    /// The edits, or why they cannot be read.
    pub(super) edits: Result<Vec<Edit>, String>,
    /// The call's boundary, where the callers of a file outside any package
    /// are searched.
    pub(super) scope: &'a Path,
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

/// Apply `edits` to the file at `path`: all of them, or none when any
/// anchor does not match the file as it is now. Every line not replaced
/// keeps its bytes, ending included ([`splice`]).
fn apply_edits(path: &Path, edits: &[Edit]) -> Result<Edited, WriteError> {
    // Held until this file's replacement is renamed into place, so a
    // concurrent call verifies against the content this one leaves behind.
    let guard = file_guard(path);
    let _in_flight = guard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Strict: the file is written back line by line, and the lossy text
    // would turn every byte that is not UTF-8 into U+FFFD.
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a hash edit writes the file back and must keep every byte"
    )]
    let content = tilth_core::source::read_to_string(path).map_err(|e| {
        WriteError::Edit(match e.kind() {
            io::ErrorKind::InvalidData => TilthError::IoError {
                path: path.to_path_buf(),
                source: io::Error::new(io::ErrorKind::InvalidData, NOT_UTF8),
            },
            _ => TilthError::from_io(path, e, || None),
        })
    })?;
    let lines = Line::split(&content);
    let mismatches: Vec<Mismatch> = edits.iter().filter_map(|e| mismatch(e, &lines)).collect();
    if !mismatches.is_empty() {
        return Err(WriteError::Mismatch(mismatches));
    }
    let mut by_line: Vec<&Edit> = edits.iter().collect();
    by_line.sort_by_key(|edit| edit.start_line);
    refuse_overlap(&by_line).map_err(WriteError::Edit)?;

    let replaced: Vec<Lines> = by_line
        .iter()
        .map(|edit| numbered(&lines, edit.start_line - 1..edit.end_line))
        .collect();
    let new = splice(&content, lines, edits);
    let output: String = new
        .iter()
        .flat_map(|line| [line.text(), line.end])
        .collect();
    let changed = output != content;
    if changed {
        // Only while the file still holds what the anchors were checked
        // against, so a writer this process cannot see (another tilth
        // process) costs the caller a retryable error instead of costing the
        // other writer its edit.
        let written = crate::util::atomic_write_bytes_if_unchanged(
            path,
            output.as_bytes(),
            content.as_bytes(),
        );
        match written {
            Ok(WriteOutcome::Written) => {}
            Ok(WriteOutcome::Stale) => {
                return Err(WriteError::Edit(TilthError::ConcurrentModification {
                    path: path.to_path_buf(),
                }));
            }
            Err(source) => {
                return Err(WriteError::Edit(TilthError::IoError {
                    path: path.to_path_buf(),
                    source,
                }));
            }
        }
    }

    let mut hunks = Vec::with_capacity(edits.len());
    let mut context = Vec::with_capacity(edits.len());
    // How far the edits before this one moved its lines.
    let mut offset: isize = 0;
    for (edit, old) in by_line.into_iter().zip(replaced) {
        let start = ((edit.start_line as isize - 1) + offset).max(0) as usize;
        let count = edit.lines().len();
        offset += count as isize - old.text.len() as isize;
        hunks.push(Hunk {
            old,
            new: numbered(&new, start..start + count),
        });
        let around = start.saturating_sub(5)..(start + count + 5).min(new.len());
        if !around.is_empty() {
            context.push(numbered(&new, around));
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
    let ends = [
        (edit.start_line, edit.start_hash),
        (edit.end_line, edit.end_hash),
    ];
    if let Some((line, _)) = ends.into_iter().find(|&(n, _)| n < 1 || n > total) {
        return Some(Mismatch::OutOfBounds { line, total });
    }
    if edit.end_line < edit.start_line {
        return Some(Mismatch::Reversed {
            start: edit.start_line,
            end: edit.end_line,
        });
    }
    // An edit of one line is checked by its start anchor alone.
    let checked = if edit.end_line == edit.start_line {
        &ends[..1]
    } else {
        &ends
    };
    checked.iter().find_map(|&(line, expected)| {
        let at = line - 1;
        let got = format::line_hash(lines[at].text().as_bytes());
        (got != expected).then(|| Mismatch::Stale {
            line,
            expected,
            got,
            near: numbered(lines, at.saturating_sub(2)..(at + 3).min(total)),
        })
    })
}

/// Refuse edits, given in line order, that share a line.
fn refuse_overlap(by_line: &[&Edit]) -> Result<(), TilthError> {
    let span = |edit: &Edit| (edit.start_line, edit.end_line);
    for pair in by_line.windows(2) {
        let ((start, end), (next_start, next_end)) = (span(pair[0]), span(pair[1]));
        if end >= next_start {
            return Err(TilthError::InvalidQuery {
                query: format!("lines {start}-{end} and {next_start}-{next_end}"),
                reason: "overlapping edit ranges in batch".into(),
            });
        }
    }
    Ok(())
}

/// The lines of `lines` at the places `at`, counted from 0, with their
/// numbers.
fn numbered(lines: &[Line], at: Range<usize>) -> Lines {
    Lines::numbered(at.start + 1, lines[at].iter().map(Line::text))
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

/// What `edits` replaced where, in line order.
fn spans(edits: &[Edit]) -> Vec<Span> {
    let mut spans: Vec<Span> = edits
        .iter()
        .map(|edit| Span {
            start: edit.start_line,
            end: edit.end_line,
            new: Size {
                bytes: edit.content.len(),
                lines: edit.lines().len(),
            },
        })
        .collect();
    spans.sort_by_key(|span| span.start);
    spans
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
fn normalize_path_key(path: &Path) -> PathBuf {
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

/// The place in `paths` of the first that names a file an earlier one
/// names. [`IN_FLIGHT`] would serialize two edits of one file rather than
/// lose one, but two entries for one file in a call are a malformed request:
/// the second set of hashes was computed against content the first is about
/// to replace, so it can only fail.
pub(crate) fn repeated<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Option<usize> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    paths
        .into_iter()
        .position(|path| !seen.insert(normalize_path_key(path)))
}

/// Apply the hash edits of a call, each file on its own: one that fails
/// does not stop the others. The outcomes are in the order of `files`.
///
/// `Err` is a path two of the files resolve to, and then none is edited: the
/// names they were given as may differ.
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
) -> Result<Vec<Outcome>, PathBuf> {
    let readable: Vec<&Path> = files
        .iter()
        .filter(|file| file.edits.is_ok())
        .map(|file| file.path.as_path())
        .collect();
    if let Some(i) = repeated(readable.iter().copied()) {
        return Err(readable[i].to_path_buf());
    }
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
    Ok(outcomes)
}

/// Apply one file's edits. The outcome holds no callers yet: the query says
/// what to look for, when the edits touched a definition.
fn apply_one(file: &FileEdits, call: &Call) -> (Outcome, Option<BlastQuery>) {
    let FileEdits {
        path,
        given,
        edits,
        scope,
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
    } = match apply_edits(path, edits) {
        Ok(edited) => edited,
        Err(error) => return (Outcome::failed(path, error), None),
    };
    let landed = landed(path);
    let crossed = crossed(given, path, call);
    let Some(Change { before, after }) = change else {
        let unchanged = Outcome::Unchanged {
            path: landed,
            asked: Asked::Edits {
                final_break: edits.iter().any(|edit| edit.content.ends_with('\n')),
            },
            lines: context,
            crossed,
        };
        return (unchanged, None);
    };
    // Callers are searched in the file's package.
    let scope = tilth_core::lang::package_root(&landed).unwrap_or(scope);
    let query = blast_query(path, &before, &after, scope);
    let written = Outcome::Written {
        path: landed,
        said: Said::Edited(spans(edits)),
        echo: Echo {
            lines: context,
            diff: call.diff.then_some(Diff::Edits(hunks)),
        },
        parse: parse_check::check(path, &before, &after),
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
mod tests {
    use super::*;
    use crate::write::place::Boundary;
    use crate::write::print::print;
    use crate::write::Report;

    fn hash_at(content: &str, line: usize) -> u16 {
        let lines: Vec<&str> = content.lines().collect();
        format::line_hash(lines[line - 1].as_bytes())
    }

    /// The number of the first line of `lines`, and their text.
    fn numbers(lines: &Lines) -> (usize, Vec<&str>) {
        (lines.first, lines.text.iter().map(String::as_str).collect())
    }

    /// What each edit removed and added, in line order.
    fn hunks(edited: &Edited) -> Vec<[(usize, Vec<&str>); 2]> {
        edited
            .hunks
            .iter()
            .map(|hunk| [numbers(&hunk.old), numbers(&hunk.new)])
            .collect()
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

        let edited = apply_edits(&path, &edits).unwrap();
        assert_eq!(hunks(&edited), [[(2, vec!["bbb"]), (2, vec!["BBB"])]]);
        let [context] = &edited.context[..] else {
            panic!("one edit has one context: {edited:?}");
        };
        assert_eq!(numbers(context), (1, vec!["aaa", "BBB", "ccc"]));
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

        let edited = apply_edits(&path, &edits).unwrap();
        assert_eq!(
            hunks(&edited),
            [[(2, vec!["bbb", "ccc"]), (2, vec!["XYZ"])]]
        );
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

        let edited = apply_edits(&path, &edits).unwrap();
        assert_eq!(
            hunks(&edited),
            [[(2, vec!["bbb"]), (2, vec!["X1", "X2", "X3"])]]
        );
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

        let edited = apply_edits(&path, &edits).unwrap();
        assert_eq!(hunks(&edited), [[(2, vec!["bbb"]), (2, vec![])]]);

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

        let edited = apply_edits(&path, &edits).unwrap();
        assert_eq!(
            hunks(&edited),
            [
                [(1, vec!["aaa"]), (1, vec!["AAA"])],
                [(4, vec!["ddd"]), (4, vec!["DDD"])],
            ]
        );

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, "AAA\nbbb\nccc\nDDD\neee\n");
    }

    #[test]
    fn empty_edits_no_diff() {
        let content = "aaa\nbbb\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, content).unwrap();

        let edited = apply_edits(&path, &[]).unwrap();
        assert!(edited.hunks.is_empty(), "{edited:?}");
        assert!(edited.context.is_empty(), "{edited:?}");
        assert!(edited.change.is_none(), "{edited:?}");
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

        let edited = apply_edits(&path, &edits).unwrap();
        assert_eq!(
            hunks(&edited),
            [[(2, vec!["日本語テスト"]), (2, vec!["中文测试"])]]
        );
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

        let edited = apply_edits(&path, &edits).unwrap();
        // The second edit's line is removed as line 5 and added as line 4.
        assert_eq!(
            hunks(&edited),
            [
                [(2, vec!["bbb"]), (2, vec![])],
                [(5, vec!["eee"]), (4, vec!["EEE"])],
            ]
        );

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

        let edited = apply_edits(&path, &edits).unwrap();
        assert_eq!(
            hunks(&edited)[1],
            [(3, vec!["ccc"]), (5, vec!["CCC"])],
            "original line 3 is line 5 after two lines are added above it"
        );

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, "A1\nA2\nA3\nbbb\nCCC\nddd\n");
    }

    // ----------------------------------------------------------------- batch

    /// A time limit no blast walk in these tests comes near.
    fn no_limit() -> TimeLimit {
        TimeLimit::starting_now(
            Arc::new(crate::timeout::ThreadTracker::new()),
            std::time::Duration::from_secs(3600),
        )
    }

    /// Apply each file's edits in one call bounded by `scope`.
    fn batch(files: Vec<(&PathBuf, Vec<Edit>)>, scope: &Path) -> Result<Vec<Outcome>, PathBuf> {
        let files: Vec<FileEdits> = files
            .into_iter()
            .map(|(path, edits)| FileEdits {
                path: path.clone(),
                given: String::new(),
                edits: Ok(edits),
                scope,
            })
            .collect();
        apply(&files, scope)
    }

    fn apply(files: &[FileEdits], scope: &Path) -> Result<Vec<Outcome>, PathBuf> {
        let call = Call {
            boundary: Boundary::of(Some(scope), None),
            server_root: None,
            diff: false,
        };
        let bloom = Arc::new(BloomFilterCache::new());
        apply_batch(files, &call, &bloom, WalkConfig::default(), &no_limit())
    }

    /// What a call of these hash edits alone answers, whole.
    fn answer(outcomes: Vec<Outcome>) -> String {
        let report = Report {
            edits: Ok(outcomes),
            direct: Vec::new(),
        };
        print(&report, u64::MAX)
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
            (
                &a,
                vec![Edit {
                    start_line: 1,
                    start_hash: ha,
                    end_line: 1,
                    end_hash: ha,
                    content: "AAA".into(),
                }],
            ),
            (
                &b,
                vec![Edit {
                    start_line: 2,
                    start_hash: hb,
                    end_line: 2,
                    end_hash: hb,
                    content: "DDD".into(),
                }],
            ),
        ];

        let out = answer(batch(tasks, dir.path()).expect("batch should succeed"));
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
            (
                &good,
                vec![Edit {
                    start_line: 1,
                    start_hash: h_good,
                    end_line: 1,
                    end_hash: h_good,
                    content: "X".into(),
                }],
            ),
            (
                &bad,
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

        let outcomes = batch(tasks, dir.path()).unwrap();
        assert!(
            matches!(
                outcomes[..],
                [Outcome::Written { .. }, Outcome::Failed { .. }]
            ),
            "only the good file applied: {outcomes:?}"
        );
        let out = answer(outcomes);
        assert!(out.contains("hash mismatch"), "bad file reports mismatch");
        assert!(out.contains(&format!("## {}", shown::path(&bad))));
        // good file actually got written
        assert_eq!(std::fs::read_to_string(&good).unwrap(), "X\n");
        // bad file unchanged
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "y\n");
    }

    #[test]
    fn a_report_in_which_every_file_failed_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, "z\n").unwrap();

        let tasks = vec![(
            &a,
            vec![Edit {
                start_line: 1,
                start_hash: 0xABC,
                end_line: 1,
                end_hash: 0xABC,
                content: "Z".into(),
            }],
        )];

        let report = Report {
            edits: batch(tasks, dir.path()),
            direct: Vec::new(),
        };
        assert!(report.is_error());
        assert!(print(&report, u64::MAX).contains("hash mismatch"));
    }

    /// Edits that cannot be read fail their own file alone, in its place,
    /// under the path as it was given.
    #[test]
    fn unreadable_edits_fail_their_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("g.txt");
        std::fs::write(&good, "k\n").unwrap();
        let file = |path: &Path, given: &str, edits| FileEdits {
            path: path.to_path_buf(),
            given: given.to_owned(),
            edits,
            scope: dir.path(),
        };
        let files = [
            file(
                &dir.path().join("b.txt"),
                "b.txt",
                Err("missing 'edits' array".to_owned()),
            ),
            file(&good, "g.txt", Ok(vec![edit_line("k\n", 1, "K")])),
        ];
        let out = answer(apply(&files, dir.path()).unwrap());
        assert!(
            out.starts_with("## b.txt\nerror: missing 'edits' array\n\n---\n\n## "),
            "{out}"
        );
        assert_eq!(std::fs::read_to_string(&good).unwrap(), "K\n");
    }

    // ------------------------------------------------- dedup

    #[test]
    fn dedup_catches_nonexistent_alias_spellings() {
        let paths = [
            "definitely_nonexistent_dedup_target.rs",
            "./definitely_nonexistent_dedup_target.rs",
        ];
        assert_eq!(repeated(paths.map(Path::new)), Some(1));
    }

    #[test]
    fn dedup_allows_distinct_nonexistent_paths() {
        let paths = ["nonexistent_dedup_a.rs", "nonexistent_dedup_b.rs"];
        assert_eq!(repeated(paths.map(Path::new)), None);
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
        let paths = ["nonexistent_case_target.rs", "NONEXISTENT_CASE_TARGET.RS"];
        assert_eq!(repeated(paths.map(Path::new)), Some(1));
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

        let tasks = vec![(&a, vec![make_edit()]), (&a, vec![make_edit()])];

        let repeated = batch(tasks, dir.path()).expect_err("duplicate paths must reject the batch");
        assert_eq!(repeated, a);
        // File must be untouched — no worker ran.
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "x\n");
    }

    // ------------------------------------------------- cross-call concurrency

    /// Two `apply_batch` calls targeting the SAME file from different threads,
    /// released together by a barrier, editing non-overlapping lines.
    ///
    /// `repeated` only dedups WITHIN one batch, so it cannot see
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
        let applied = |result: &Result<Vec<Outcome>, PathBuf>| {
            matches!(result.as_deref(), Ok([Outcome::Written { .. }]))
        };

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
                    let task = (&path, one_edit(1, h1, "AAA"));
                    barrier.wait();
                    batch(vec![task], dir.path())
                });
                let b = s.spawn(|| {
                    let task = (&path, one_edit(5, h5, "EEE"));
                    barrier.wait();
                    batch(vec![task], dir.path())
                });
                (a.join().unwrap(), b.join().unwrap())
            });

            let after = std::fs::read_to_string(&path).unwrap();
            if applied(&res_a) {
                assert!(
                    after.contains("AAA"),
                    "iteration {i}: writer A was told Applied but its edit vanished:\n{after}"
                );
            }
            if applied(&res_b) {
                assert!(
                    after.contains("EEE"),
                    "iteration {i}: writer B was told Applied but its edit vanished:\n{after}"
                );
            }
            // Serialized rather than merely refused: the second call reads the
            // first's output, so non-overlapping edits both land and neither
            // caller has to retry.
            assert!(
                applied(&res_a) && applied(&res_b),
                "iteration {i}: both non-overlapping edits should apply — a={res_a:?} b={res_b:?}"
            );
            assert_eq!(after, "AAA\nbbb\nccc\nddd\nEEE\n", "iteration {i}");
        }
    }

    /// Another process that writes the file after its anchors were checked
    /// keeps its write: the edit is refused. The other writer waits for the
    /// edit's temporary file, which exists only after that check. It can
    /// still come too late, so the edit is tried until it came in time; the
    /// long line is there to make that the first try.
    #[test]
    fn a_file_changed_after_its_anchors_were_checked_is_not_overwritten() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        let text = format!("old\n{}\n", "x".repeat(4 << 20));
        let writing = || {
            let mut entries = std::fs::read_dir(dir.path()).unwrap().flatten();
            entries.any(|e| e.file_name().as_encoded_bytes().starts_with(b".tilth-tmp."))
        };
        let refused = (0..200).any(|_| {
            std::fs::write(&path, &text).unwrap();
            let done = AtomicBool::new(false);
            let result = std::thread::scope(|s| {
                s.spawn(|| {
                    while !done.load(Ordering::Acquire) {
                        if writing() {
                            std::fs::write(&path, "theirs\n").unwrap();
                            break;
                        }
                    }
                });
                let result = apply_edits(&path, &[edit_line("old\n", 1, "new")]);
                done.store(true, Ordering::Release);
                result
            });
            match result {
                Err(WriteError::Edit(TilthError::ConcurrentModification { .. })) => {
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
                    true
                }
                Ok(_) => false,
                Err(e) => panic!("{e:?}"),
            }
        });
        assert!(refused, "no edit was refused");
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

        let tasks = vec![(
            &f,
            vec![Edit {
                start_line: 1,
                start_hash: h,
                end_line: 1,
                end_hash: h,
                content: "fn a() { 1".into(), // dropped closing brace
            }],
        )];

        let out = answer(batch(tasks, dir.path()).expect("edit applies"));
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
        let tasks = vec![(
            &lib,
            vec![Edit {
                start_line: 1,
                start_hash: h,
                end_line: 1,
                end_hash: h,
                content: "fn target_zq(n: u8) {}".into(),
            }],
        )];
        let out = answer(batch(tasks, dir.path()).expect("the edit applies"));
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

        let tasks = vec![(
            &f,
            vec![Edit {
                start_line: 1,
                start_hash: h,
                end_line: 1,
                end_hash: h,
                content: "fn a() { 10 }".into(),
            }],
        )];

        let out = answer(batch(tasks, dir.path()).expect("edit applies"));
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
        let Err(WriteError::Edit(err)) = apply_edits(&path, &edits) else {
            panic!("the file must be refused");
        };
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
            let out = answer(batch(vec![(&path, edits)], dir.path()).expect("the edit applies"));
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
        let outcomes = batch(vec![(&path, vec![edit_line(text, 3, "}\n")])], dir.path()).unwrap();
        assert!(
            matches!(
                outcomes[..],
                [Outcome::Unchanged {
                    asked: Asked::Edits { final_break: true },
                    ..
                }]
            ),
            "{outcomes:?}"
        );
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
        let outcomes = batch(
            vec![(&path, vec![edit_line(text, 2, "    one();")])],
            dir.path(),
        )
        .unwrap();
        assert!(
            matches!(
                outcomes[..],
                [Outcome::Unchanged {
                    asked: Asked::Edits { final_break: false },
                    ..
                }]
            ),
            "{outcomes:?}"
        );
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
        let out =
            answer(batch(vec![(&path, vec![edit_line(text, 3, "}\n\n")])], dir.path()).unwrap());
        let empty = format!("\n4:{:03x}|\n", format::line_hash(b""));
        assert!(out.contains(&empty), "{out}");
    }

    /// The lines of `path` whose anchors in `edit` it is refused for, each
    /// with the lines around it.
    fn stale_lines(path: &Path, edit: &Edit) -> Vec<(usize, Lines)> {
        let result = apply_edits(path, std::slice::from_ref(edit));
        let Err(WriteError::Mismatch(mismatches)) = result else {
            panic!("a stale anchor must mismatch: {result:?}");
        };
        let stale = |mismatch| match mismatch {
            Mismatch::Stale { line, near, .. } => (line, near),
            other => panic!("not a stale anchor: {other:?}"),
        };
        mismatches.into_iter().map(stale).collect()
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
        let near = stale_lines(&path, &stale);
        let [(2, near)] = &near[..] else {
            panic!("the anchor of line 2 is stale: {near:?}");
        };
        assert_eq!(numbers(near), (1, vec!["a", "b", ""]));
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
            let stale: Vec<usize> = stale_lines(&path, &edit).iter().map(|s| s.0).collect();
            assert_eq!(stale, [named], "{case}");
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
        let edited = apply_edits(&path, &[edit_line(text, 1, "A")]).unwrap();
        assert_eq!(numbers(&edited.context[0]), (1, vec!["\u{feff}A", "b"]));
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
