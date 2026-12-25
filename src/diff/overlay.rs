use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use tilth_core::program::lines::lines_between;
use tilth_core::program::{conflict, source};
use tilth_core::{
    FileType, OutlineEntry, OutlineKind, Parsed, detect_file_type_with_content, outline_entries,
};

use super::change::{
    ChangeType, Conflict, Edit, FileOverlay, LineCounts, MatchConfidence, OtherEnd, SymbolChange,
    Versions,
};
use super::gaps::{self, Region, ViewLine};
use super::matching::{Keyed, edit_between, match_with_texts, same_text, similar_text};
use super::parse::{DiffLineKind, FileDiff, FileStatus, Hunk};
use super::symbols::{DiffSymbol, build_diff_symbols};
use super::{Side, Sides, Unread, Warning};
use crate::git::{Git, GitError};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Build a structural overlay for a single file diff.
///
/// Reads the old and new content from `sides`, outlines both versions, runs
/// three-phase symbol matching, and gives every patch line to the innermost
/// symbol that holds it (see `attribute_lines`). Lines no symbol takes, and
/// all lines of a file with no outline, stay visible in `other_lines`.
/// `repo` anchors git commands and working-tree reads.
pub(crate) fn compute_overlay(file_diff: &FileDiff, sides: &Sides, repo: &Path) -> Unlinked {
    let heading_side = if file_diff.status == FileStatus::Deleted {
        &sides.old
    } else {
        &sides.new
    };
    // Git drops the leading `/` of an absolute root of a file pair.
    let named = |side: &Side, path: &Path| match side {
        Side::File(root) if root.is_absolute() => {
            file_under(root, path).unwrap_or_else(|| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    };
    let mut overlay = FileOverlay {
        path: named(heading_side, &file_diff.path),
        old_path: file_diff
            .old_path
            .as_deref()
            .map(|path| named(&sides.old, path)),
        status: file_diff.status,
        mode: file_diff.mode,
        symbol_changes: Vec::new(),
        other_lines: Vec::new(),
        lines: (!file_diff.is_binary).then(|| count_changed_lines(&file_diff.hunks)),
        conflicts: Vec::new(),
        is_generated: file_diff.is_generated,
        is_binary: file_diff.is_binary,
        read_error: None,
    };

    // Binary or generated files: counts only, the formatter summarizes them.
    if file_diff.is_binary || file_diff.is_generated {
        return overlay.into();
    }

    let (mut matched, new) = match file_contents(file_diff, sides, repo) {
        // When either side cannot be read, matching would report every
        // symbol as added or deleted. Skip it and keep the reason; the lines
        // still show.
        Err(e) => {
            overlay.read_error = Some(e);
            (Vec::new(), String::new())
        }
        Ok((old, new)) => {
            let old_path = file_diff.old_path.as_deref().unwrap_or(&file_diff.path);
            let changes = symbol_changes(old_path, &file_diff.path, &old, &new);
            (changes, new)
        }
    };
    // A whole added or deleted file lists its declarations, not its imports.
    if matches!(file_diff.status, FileStatus::Added | FileStatus::Deleted) {
        matched.retain(|(change, _)| !is_import_or_export(change.kind));
    }
    let (mut changes, alone): (Vec<_>, Vec<_>) = matched.into_iter().unzip();
    overlay.other_lines = attribute_lines(&file_diff.hunks, &mut changes, &new);
    overlay.symbol_changes = changes;
    let may_move = |symbol: &DiffSymbol| !is_import_or_export(symbol.identity.kind);
    let alone = (0..).zip(alone);
    let alone = alone.filter_map(|(at, symbol)| Some((at, symbol.filter(may_move)?)));
    Unlinked {
        overlay,
        alone: alone.collect(),
    }
}

fn is_import_or_export(kind: OutlineKind) -> bool {
    matches!(kind, OutlineKind::Import | OutlineKind::Export)
}

/// One file's overlay before moves are matched across files, which takes the
/// text of each symbol that only one side of the file has.
#[derive(Debug)]
pub(crate) struct Unlinked {
    pub(super) overlay: FileOverlay,
    /// By index into the overlay's changes. An import or an export is not
    /// among them: such a line is written where it is needed and never moves.
    alone: Vec<(usize, DiffSymbol)>,
}

impl From<FileOverlay> for Unlinked {
    /// A file with no symbols to match.
    fn from(overlay: FileOverlay) -> Self {
        let alone = Vec::new();
        Self { overlay, alone }
    }
}

/// A symbol change, by the index of its file and its index in that file.
type At = (usize, usize);

/// The deleted and the added symbols of one kind and name.
#[derive(Default)]
struct Namesakes<'a> {
    deleted: Vec<Keyed<'a, At>>,
    added: Vec<Keyed<'a, At>>,
}

/// What some deletions and additions of one name are to each other.
enum Link {
    Move {
        from: At,
        to: At,
        edit: Option<Edit>,
        confidence: MatchConfidence,
    },
    /// They fit each other equally well.
    Ambiguous(Vec<At>),
}

/// Cross-file move detection. A symbol deleted in one file and added in
/// another has moved when kind, qualified name and text agree, so a method
/// moves only within its own type. Texts are judged as inside one file: the
/// same structure is a move, and a similar text a move with an edit.
pub(crate) fn cross_file_matching(files: Vec<Unlinked>) -> Vec<FileOverlay> {
    let (mut overlays, alone): (Vec<_>, Vec<_>) = files
        .into_iter()
        .map(|file| (file.overlay, file.alone))
        .unzip();
    let mut namesakes: HashMap<(OutlineKind, String), Namesakes> = HashMap::new();
    for (file, alone) in alone.iter().enumerate() {
        for (at, symbol) in alone {
            let change = &overlays[file].symbol_changes[*at];
            let name = (change.kind, change.qualified_name());
            let group = namesakes.entry(name).or_default();
            let side = match change.spans {
                Versions::Old(_) => &mut group.deleted,
                _ => &mut group.added,
            };
            side.push(((file, *at), symbol));
        }
    }
    // No change is in two links, so their order does not matter.
    for link in namesakes.into_values().flat_map(links) {
        match link {
            // Inside one file `match_symbols` has decided.
            Link::Move { from, to, .. } if from.0 == to.0 => {}
            Link::Move {
                from,
                to,
                edit,
                confidence,
            } => mark_moved(&mut overlays, from, to, edit, &confidence),
            Link::Ambiguous(candidates) => {
                let confidence = MatchConfidence::Ambiguous(candidates.len() as u32);
                for (file, at) in candidates {
                    overlays[file].symbol_changes[at].match_confidence = confidence.clone();
                }
            }
        }
    }
    overlays
}

/// The links between symbols of one kind and name: first those with the same
/// text, then the most alike.
fn links(namesakes: Namesakes) -> Vec<Link> {
    let Namesakes {
        mut deleted,
        mut added,
    } = namesakes;
    let mut links = Vec::new();
    for (from, to) in same_text(&deleted, &added) {
        deleted.retain(|(at, _)| !from.contains(at));
        added.retain(|(at, _)| !to.contains(at));
        links.push(match (&from[..], &to[..]) {
            (&[from], &[to]) => Link::Move {
                from,
                to,
                edit: None,
                confidence: MatchConfidence::Structural,
            },
            _ => Link::Ambiguous([from, to].concat()),
        });
    }

    let mut similar = similar_text(&deleted, &added);
    while let Some(&((from, old), (to, new), score)) = similar.first() {
        let mut ends: Vec<At> = similar
            .iter()
            .take_while(|rival| rival.2 >= score)
            .map(|((from, _), (to, _), _)| [*from, *to])
            .filter(|ends| ends[0] == from || ends[1] == to)
            .flatten()
            .collect();
        ends.sort_unstable();
        ends.dedup();
        similar.retain(|((from, _), (to, _), _)| !ends.contains(from) && !ends.contains(to));
        links.push(if ends.len() == 2 {
            Link::Move {
                from,
                to,
                edit: Some(edit_between(old, new)),
                confidence: MatchConfidence::Fuzzy(score),
            }
        } else {
            Link::Ambiguous(ends)
        });
    }
    links
}

/// Marks the deletion `from` and the addition `to` as one move: each names
/// the other's file, and both hold the symbol's old and new side.
fn mark_moved(
    files: &mut [FileOverlay],
    from: At,
    to: At,
    edit: Option<Edit>,
    confidence: &MatchConfidence,
) {
    let old_file = files[from.0].path_before().to_path_buf();
    let new_file = files[to.0].path.clone();
    let old = &files[from.0].symbol_changes[from.1];
    let old_sig = old.old_sig.clone();
    let new = &files[to.0].symbol_changes[to.1];
    let new_sig = new.new_sig.clone();
    let spans = Versions::Both(old.span(), new.span());
    for ((file, at), other) in [
        (from, OtherEnd::To(new_file)),
        (to, OtherEnd::From(old_file)),
    ] {
        let change = &mut files[file].symbol_changes[at];
        change.change = ChangeType::Moved { other, edit };
        change.match_confidence = confidence.clone();
        change.spans = spans;
        change.old_sig.clone_from(&old_sig);
        change.new_sig.clone_from(&new_sig);
    }
}

/// Warn when the same symbol has its signature changed in several files.
/// Sorted, so the warnings come out in the same order every run.
pub(crate) fn signature_warnings<'a>(
    overlays: impl IntoIterator<Item = &'a FileOverlay>,
) -> Vec<Warning> {
    let mut counts: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for overlay in overlays {
        for change in &overlay.symbol_changes {
            // The file a symbol moved from shows the change a second time.
            let signature = change.change.edit() == Some(Edit::Signature);
            if signature && !change.change.moved_away() {
                *counts.entry(change.qualified_name()).or_default() += 1;
            }
        }
    }

    counts
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(name, count)| Warning::SignatureInMany { name, count })
        .collect()
}

/// The merge conflicts in the working-tree file at `path`, each with the
/// function it lies in.
pub(crate) fn detect_conflicts(path: &Path, repo: &Path) -> Vec<Conflict> {
    let disk = repo.join(path);
    let Ok(Some(content)) = source::read_source(&disk) else {
        return Vec::new();
    };
    let found = conflict::find(&content);
    if found.is_empty() {
        return Vec::new();
    }
    let side = |range: &tree_sitter::Range| content[range.start_byte..range.end_byte].to_string();
    let entries = match detect_file_type_with_content(path, &content) {
        FileType::Code(lang) => Parsed::new(content.clone(), lang)
            .as_ref()
            .map_or_else(Vec::new, outline_entries),
        _ => Vec::new(),
    };
    found
        .iter()
        .map(|conflict| {
            let whole = lines_between(conflict.whole.start_point, conflict.whole.end_point);
            let line = whole.first();
            Conflict {
                line,
                ours: side(&conflict.ours),
                theirs: side(&conflict.theirs),
                enclosing_fn: find_enclosing_function(&entries, line),
            }
        })
        .collect()
}

/// Added and removed lines in a file's patch.
pub(crate) fn count_changed_lines(hunks: &[Hunk]) -> LineCounts {
    let lines = || hunks.iter().flat_map(|h| &h.lines);
    let count = |kind| lines().filter(|l| l.kind == kind).count();
    LineCounts {
        added: count(DiffLineKind::Added),
        removed: count(DiffLineKind::Removed),
    }
}

// ---------------------------------------------------------------------------
// Symbols
// ---------------------------------------------------------------------------

/// Match the symbols of the old and new content of one file. Each side is
/// read in its own language, from its own path and content: a rename can
/// change the extension, and a `.h` can gain or lose C++. A side that is not
/// code, or has no outline, has no symbols; when neither has any, there is
/// nothing to match. A symbol that only one side has comes with its change.
fn symbol_changes(
    old_path: &Path,
    path: &Path,
    old: &str,
    new: &str,
) -> Vec<(SymbolChange, Option<DiffSymbol>)> {
    let symbols = |path: &Path, content: &str| match detect_file_type_with_content(path, content) {
        FileType::Code(lang) if !content.is_empty() => Some(build_diff_symbols(content, lang)),
        _ => None,
    };
    let (old_syms, new_syms) = (symbols(old_path, old), symbols(path, new));
    if old_syms.is_none() && new_syms.is_none() {
        return Vec::new();
    }
    let (old_syms, new_syms) = (old_syms.unwrap_or_default(), new_syms.unwrap_or_default());
    let matched = match_with_texts(&old_syms, &new_syms).into_iter();
    matched
        .map(|(change, alone)| (change, alone.cloned()))
        .collect()
}

/// Give each patch line to the innermost symbol whose span holds it: a
/// removed line by its old line number, any other line by its new one. A
/// changed line goes only to a changed symbol; a context line goes to any
/// symbol, so the context inside an unchanged symbol stays with it. Returns
/// the lines no symbol takes. Within one hunk, a symbol (or the outside)
/// that receives only context lines receives none, so an unchanged symbol
/// never receives any. `new` is the new content, for the lines two hunks
/// leave between them.
fn attribute_lines(hunks: &[Hunk], changes: &mut [SymbolChange], new: &str) -> Vec<ViewLine> {
    let placed = gaps::placed(hunks);
    let mut held: BTreeMap<Option<usize>, Vec<usize>> = BTreeMap::new();
    let mut hunk_start = 0;
    for hunk in hunks {
        let mut in_hunk: BTreeMap<Option<usize>, Vec<usize>> = BTreeMap::new();
        for (line, at) in hunk.lines.iter().zip(hunk_start..) {
            let owner = innermost_owner(changes, line.kind, line.line);
            in_hunk.entry(owner).or_default().push(at);
        }
        hunk_start += hunk.lines.len();
        for (owner, lines) in in_hunk {
            let is_context = |&at: &usize| placed[at].line.kind == DiffLineKind::Context;
            if !lines.iter().all(is_context) {
                held.entry(owner).or_default().extend(lines);
            }
        }
    }

    let new: Vec<&str> = new.lines().collect();
    let view = |(owner, lines): (Option<usize>, Vec<usize>)| {
        let region = owner.map_or(Region::FILE, |i| Region {
            old: changes[i].spans.before(),
            new: changes[i].spans.after(),
        });
        let own_text = |n: u32| {
            let is_own = innermost_owner(changes, DiffLineKind::Context, n) == owner;
            let text = (n as usize).checked_sub(1).and_then(|at| new.get(at));
            text.copied().filter(|_| is_own)
        };
        (owner, gaps::joined(&placed, &lines, region, own_text))
    };
    let views: Vec<(Option<usize>, Vec<ViewLine>)> = held.into_iter().map(view).collect();
    let mut other = Vec::new();
    for (owner, lines) in views {
        match owner {
            Some(i) => changes[i].lines = lines,
            None => other = lines,
        }
    }
    other
}

/// The innermost symbol that holds line `line` of the old file for a removed
/// line, of the new file otherwise.
fn innermost_owner(changes: &[SymbolChange], kind: DiffLineKind, line: u32) -> Option<usize> {
    changes
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            kind == DiffLineKind::Context || !matches!(c.change, ChangeType::Unchanged)
        })
        .filter_map(|(i, c)| {
            let span = if kind == DiffLineKind::Removed {
                c.spans.before()?
            } else {
                c.spans.after()?
            };
            span.holds(line).then_some((span.count(), i))
        })
        .min()
        .map(|(_, i)| i)
}

// ---------------------------------------------------------------------------
// Content fetching helpers
// ---------------------------------------------------------------------------

/// The old and new content of a file. An added file has no old side and a
/// deleted file no new side; both read as empty without asking git.
fn file_contents(
    file_diff: &FileDiff,
    sides: &Sides,
    repo: &Path,
) -> Result<(String, String), Unread> {
    let old = if file_diff.status == FileStatus::Added {
        String::new()
    } else {
        let old_path = file_diff.old_path.as_deref().unwrap_or(&file_diff.path);
        read_side(&sides.old, old_path, repo)?
    };
    let new = if file_diff.status == FileStatus::Deleted {
        String::new()
    } else {
        read_side(&sides.new, &file_diff.path, repo)?
    };
    Ok((old, new))
}

/// Read the file the patch names `path` from one side of a diff. Git runs
/// in `repo` and names a file from there: from the repository top, or for
/// a file pair from the side's own root.
fn read_side(side: &Side, path: &Path, repo: &Path) -> Result<String, Unread> {
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a revision spec is text, so a path that is not UTF-8 is not found in a revision"
    )]
    let path_str = path.to_string_lossy();
    // With its byte-order mark, as git gives the other side: a mark that only
    // one side keeps would be a change.
    let read = |file: &Path| {
        let bytes = source::read(&repo.join(file)).map_err(|source| Unread::Io {
            path: file.to_path_buf(),
            source,
        })?;
        source::into_text(bytes).ok_or_else(|| Unread::Binary {
            path: file.to_path_buf(),
        })
    };
    match side {
        Side::Rev(rev) => Ok(git_show(&format!("{rev}:{path_str}"), repo)?),
        Side::Index => Ok(git_show(&format!(":{path_str}"), repo)?),
        Side::WorkingTree => read(path),
        Side::File(root) => read(&file_under(root, path).ok_or_else(|| Unread::Outside {
            path: path.to_path_buf(),
            root: root.clone(),
        })?),
        Side::Unavailable => Ok(String::new()),
    }
}

/// The file the patch names `path` in one side of a file pair, whose root
/// is a file or a directory. Git names it as the root followed by its path
/// inside, and drops an absolute root's leading `/`. A root that is a file
/// is the file itself.
fn file_under(root: &Path, path: &Path) -> Option<PathBuf> {
    fn unrooted(p: &Path) -> &Path {
        p.strip_prefix("/").unwrap_or(p)
    }
    let inside = unrooted(path).strip_prefix(unrooted(root)).ok()?;
    Some(if inside.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(inside)
    })
}

/// The content `spec` (`<rev>:<path>`, or `:<path>` for the index) names.
pub(super) fn git_show(spec: &str, repo: &Path) -> Result<String, GitError> {
    Git::new(repo, "show").revision(spec).run()
}

// ---------------------------------------------------------------------------
// Conflict helpers
// ---------------------------------------------------------------------------

/// Find the enclosing function for a given line number by walking the outline.
fn find_enclosing_function(entries: &[OutlineEntry], line: u32) -> Option<String> {
    for entry in entries {
        if entry.lines().holds(line) {
            // Check children first for more specific match.
            if let Some(child_name) = find_enclosing_function(&entry.children, line) {
                return Some(child_name);
            }
            if matches!(entry.kind, OutlineKind::Function) {
                return Some(entry.name.clone());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse::DiffLine;
    use crate::diff::{Source, resolve_sides};
    use crate::git::tests::{git_stderr, repo};

    /// Each conflict of a file `name` that holds `content`: its line, its
    /// function, and its two sides.
    fn conflicts_of(name: &str, content: &str) -> Vec<(u32, Option<String>, String, String)> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), content).unwrap();
        detect_conflicts(Path::new(name), dir.path())
            .into_iter()
            .map(|c| (c.line, c.enclosing_fn, c.ours, c.theirs))
            .collect()
    }

    /// Both conflicts are placed from one parse of the file.
    #[test]
    fn each_conflict_is_placed_in_its_own_function() {
        let content = "fn one() {\n<<<<<<< ours\n    1;\n=======\n    2;\n>>>>>>> theirs\n}\n\
                       fn two() {\n<<<<<<< ours\n    3;\n=======\n    4;\n>>>>>>> theirs\n}\n";
        let conflict = |line, name: &str, ours: &str, theirs: &str| {
            (line, Some(name.into()), ours.into(), theirs.into())
        };
        assert_eq!(
            conflicts_of("a.rs", content),
            [
                conflict(2, "one", "    1;\n", "    2;\n"),
                conflict(9, "two", "    3;\n", "    4;\n"),
            ]
        );
        assert_eq!(tilth_core::program::parses::of(content), 1);
    }

    #[test]
    fn the_base_of_a_conflict_is_on_neither_side() {
        let content = "<<<<<<< ours\n1\n||||||| base\n0\n=======\n2\n>>>>>>> theirs\n";
        assert_eq!(
            conflicts_of("a.txt", content),
            [(1, None, "1\n".into(), "2\n".into())]
        );
    }

    #[test]
    fn invalid_utf8_does_not_hide_changed_symbols() {
        let dir = tempfile::tempdir().unwrap();
        let path = Path::new("coffee.rs");
        std::fs::write(dir.path().join(path), b"// caf\xe9\nfn coffee() {}\n").unwrap();
        let content = read_side(&Side::WorkingTree, path, dir.path()).unwrap();
        assert!(content.contains("caf�"));
        let changes = symbol_changes(path, path, "", &content);
        assert!(changes.iter().any(|(change, _)| change.name == "coffee"));
    }

    #[test]
    fn working_tree_side_reads_the_file_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.rs");
        std::fs::write(&file, "fn worktree_only() {}\n").unwrap();

        // A single ref (no `..`) diffs against the working tree, so the new
        // content must come from the file on disk — not `git show HEAD:<path>`,
        // which would return empty here and silently mis-attribute the diff.
        let content = read_side(&Side::WorkingTree, &file, dir.path()).expect("working-tree read");
        assert!(content.contains("worktree_only"), "{content:?}");
    }

    /// `untracked` names the file it does not read for its size.
    #[test]
    fn a_side_that_cannot_be_read_says_why() {
        use std::error::Error as _;
        let repo = repo();
        let file = Path::new("none.rs");
        let system = std::fs::metadata(repo.path().join(file)).unwrap_err();
        let git = git_stderr(repo.path(), &["show", "--end-of-options", ":none.rs"]);
        let outside = Side::File("/p/a".into());
        for (side, words, has_source) in [
            (Side::Index, format!("git show failed: {git}"), false),
            (
                Side::WorkingTree,
                format!("cannot read none.rs: {system}"),
                true,
            ),
            (
                outside,
                "cannot read none.rs: the patch names it outside /p/a".to_owned(),
                false,
            ),
        ] {
            let error = read_side(&side, file, repo.path()).unwrap_err();
            assert_eq!(error.to_string(), words);
            assert_eq!(error.source().is_some(), has_source, "{error:?}");
        }
    }

    #[test]
    fn revision_ranges_pick_both_sides() {
        // None of these ranges runs git, so the repository is never entered.
        let repo = Path::new("/nonexistent");
        let sides = |r: &str| resolve_sides(&Source::Rev(r.to_string()), repo).unwrap();
        // A bare ref compares that ref with the working tree.
        assert_eq!(
            sides("HEAD~1"),
            Sides {
                old: Side::Rev("HEAD~1".into()),
                new: Side::WorkingTree
            }
        );
        // A range reads the committed blob at its right end, not the working
        // tree; an empty end means HEAD.
        assert_eq!(
            sides("HEAD..feature"),
            Sides {
                old: Side::Rev("HEAD".into()),
                new: Side::Rev("feature".into())
            }
        );
        assert_eq!(
            sides("main.."),
            Sides {
                old: Side::Rev("main".into()),
                new: Side::Rev("HEAD".into())
            }
        );
    }

    #[test]
    fn unreadable_side_skips_symbol_analysis_but_keeps_lines() {
        // When one side cannot be read, matching would report every symbol
        // of the other side as added or deleted. The overlay has no symbols
        // instead and says why, and the patch lines stay visible.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("foo.rs");
        std::fs::write(&file, "fn new_fn() {}\n").unwrap();
        let missing = dir.path().join("does_not_exist.rs");
        let sides = Sides {
            old: Side::File(missing.clone()),
            new: Side::File(file.clone()),
        };
        let file_diff = FileDiff {
            path: file,
            old_path: Some(missing.clone()),
            status: FileStatus::Modified,
            mode: None,
            hunks: vec![Hunk {
                old_start: 1,
                old_count: 1,
                new_start: 1,
                new_count: 1,
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::Removed,
                        line: 1,
                        content: "fn old_fn() {}".into(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Added,
                        line: 1,
                        content: "fn new_fn() {}".into(),
                    },
                ],
            }],
            is_generated: false,
            is_binary: false,
        };
        let overlay = compute_overlay(&file_diff, &sides, dir.path()).overlay;
        assert!(overlay.symbol_changes.is_empty(), "{overlay:?}");
        assert!(
            matches!(&overlay.read_error, Some(Unread::Io { path, .. }) if *path == missing),
            "{overlay:?}"
        );
        assert_eq!(overlay.other_lines.len(), 2, "{overlay:?}");
        let lines = LineCounts {
            added: 1,
            removed: 1,
        };
        assert_eq!(overlay.lines, Some(lines));
    }

    #[test]
    fn count_changed_lines_skips_context() {
        let line = |kind| DiffLine {
            kind,
            line: 1,
            content: String::new(),
        };
        let hunk = |lines| Hunk {
            old_start: 1,
            old_count: 1,
            new_start: 1,
            new_count: 1,
            lines,
        };
        let hunks = vec![
            hunk(vec![
                line(DiffLineKind::Added),
                line(DiffLineKind::Added),
                line(DiffLineKind::Removed),
                line(DiffLineKind::Context),
            ]),
            hunk(vec![line(DiffLineKind::Removed)]),
        ];
        let lines = LineCounts {
            added: 2,
            removed: 2,
        };
        assert_eq!(count_changed_lines(&hunks), lines);
    }

    /// Each side of a diff is parsed in its own language. A header that
    /// loses its C++ was parsed as C on both sides, so its old class read as
    /// a garbled function and was reported under the wrong kind.
    #[test]
    fn each_side_is_parsed_in_its_own_language() {
        let old = "#pragma once\nclass Shape {\n public:\n  int area() { return 0; }\n};\n";
        let new = "#pragma once\nstruct shape { int sides; };\nint area(struct shape *s);\n";
        let changes = symbol_changes(Path::new("shape.h"), Path::new("shape.h"), old, new);
        let mut only_changes = changes.iter().map(|(change, _)| change);
        let shape = only_changes.find(|c| c.name == "Shape").expect("Shape");
        assert!(
            shape.kind == OutlineKind::Class && matches!(shape.change, ChangeType::Deleted),
            "{changes:#?}"
        );
    }
}
