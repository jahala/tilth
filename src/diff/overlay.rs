//! One changed file: its symbols matched across both sides, and each patch
//! line given to the symbol that holds it.

use std::collections::BTreeMap;
use std::path::Path;

use rayon::prelude::*;
use tilth_core::program::lang::outline_language;
use tilth_core::{FileType, OutlineKind, detect_file_type_with_content};

use super::change::{FileOverlay, LineCounts, SymbolChange};
use super::error::Unread;
use super::gaps::{self, Region, ViewLine};
use super::matching::match_with_texts;
use super::parse::{DiffLineKind, FileDiff, FileStatus, Hunk, parse_unified_diff};
use super::sides::{Side, Sides, file_under, read_side};
use super::symbols::{DiffSymbol, build_diff_symbols};

/// One overlay per file of a patch, before moves are matched across files.
pub(super) fn patch_overlays(raw: &str, sides: &Sides, repo: &Path) -> Vec<Unlinked> {
    let file_diffs = parse_unified_diff(raw);
    // Each FileDiff is independent and `compute_overlay` builds its own
    // tree-sitter parsers, so no shared mutable state crosses workers.
    file_diffs
        .par_iter()
        .map(|fd| compute_overlay(fd, sides, repo))
        .collect()
}

/// Build a structural overlay for a single file diff.
///
/// Reads the old and new content from `sides`, outlines both versions,
/// matches their symbols, and gives every patch line to the innermost
/// symbol that holds it (see `attribute_lines`). Lines no symbol takes, and
/// all lines of a file with no outline, stay visible in `other_lines`.
/// `repo` anchors git commands and working-tree reads.
pub(super) fn compute_overlay(file_diff: &FileDiff, sides: &Sides, repo: &Path) -> Unlinked {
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
            // A text file shows all it has from the patch alone.
            let is_whole = matches!(e, Unread::InPatchAlone) && !has_symbols(&file_diff.path);
            overlay.read_error = (!is_whole).then_some(e);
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

/// Whether the file at `path` is code whose symbols a diff lists, by its name.
fn has_symbols(path: &Path) -> bool {
    let file_type = detect_file_type_with_content(path, "");
    matches!(file_type, FileType::Code(lang) if outline_language(lang).is_some())
}

fn is_import_or_export(kind: OutlineKind) -> bool {
    matches!(kind, OutlineKind::Import | OutlineKind::Export)
}

/// One file's overlay before moves are matched across files, which takes the
/// text of each symbol that only one side of the file has.
#[derive(Debug)]
pub(super) struct Unlinked {
    pub(super) overlay: FileOverlay,
    /// By index into the overlay's changes. An import or an export is not
    /// among them: such a line is written where it is needed and never moves.
    pub(super) alone: Vec<(usize, DiffSymbol)>,
}

impl From<FileOverlay> for Unlinked {
    /// A file with no symbols to match.
    fn from(overlay: FileOverlay) -> Self {
        let alone = Vec::new();
        Self { overlay, alone }
    }
}

/// Added and removed lines in a file's patch.
fn count_changed_lines(hunks: &[Hunk]) -> LineCounts {
    let lines = || hunks.iter().flat_map(|h| &h.lines);
    let count = |kind| lines().filter(|l| l.kind == kind).count();
    LineCounts {
        added: count(DiffLineKind::Added),
        removed: count(DiffLineKind::Removed),
    }
}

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
        .filter(|(_, c)| kind == DiffLineKind::Context || c.is_changed())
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tilth_core::program::shown;

    use super::*;
    use crate::diff::change::ChangeType;
    use crate::diff::parse::DiffLine;
    use crate::diff::sides::{Source, resolve_sides, run_git_diff};
    use crate::diff::tests::{
        commit_all, diff_at, diff_from, last_commit, repo_with, repo_with_two_runs_changed,
        setup_test_repo, write_files,
    };
    use crate::git::tests::git;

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

    #[test]
    fn an_absolute_file_pair_keeps_the_new_path_absolute_in_the_heading() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.rs");
        let dst = dir.path().join("dst.rs");
        fs::write(&src, "fn f() -> u32 { 1 }\n").unwrap();
        fs::write(&dst, "fn f() -> u32 { 2 }\n").unwrap();
        let out = diff_from(
            Source::Files(src, dst.clone()),
            dir.path(),
            None,
            None,
            None,
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains(&format!("\n## {} (+1/−1, 1 symbol)\n", shown::path(&dst))),
            "{out}"
        );
        assert!(out.contains("[~]      f"), "{out}");
    }

    /// Each file's path, why it has no symbols if a side could not be read,
    /// and the names of its changed symbols, from the diff git runs for
    /// `source` in `dir`.
    fn changed_symbols(source: &Source, dir: &Path) -> Vec<(PathBuf, Option<String>, Vec<String>)> {
        let sides = resolve_sides(source, dir).unwrap();
        let raw = run_git_diff(source, &sides, dir).unwrap();
        patch_overlays(&raw, &sides, dir)
            .into_iter()
            .map(|file| {
                let o = file.overlay;
                let names = o
                    .symbol_changes
                    .into_iter()
                    .filter(SymbolChange::is_changed)
                    .map(|c| c.name)
                    .collect();
                (o.path, o.read_error.map(|e| e.to_string()), names)
            })
            .collect()
    }

    /// Git quotes a name holding a newline in the patch headers (#414). A
    /// changed file and an intent-to-add file with such names are read, and
    /// show their symbols. Windows forbids the newline in a file name.
    #[cfg(unix)]
    #[test]
    fn a_file_whose_name_git_quotes_shows_its_symbols() {
        let dir = setup_test_repo();
        let p = dir.path();
        let changed = "src/two\nlines.rs";
        fs::write(p.join(changed), "fn kept() {}\n").unwrap();
        git(p, &["add", "--", changed]);
        git(p, &["commit", "-m", "a quoted name"]);
        fs::write(p.join(changed), "fn kept() {}\nfn more() {}\n").unwrap();
        let added = "src/new\nfile.rs";
        fs::write(p.join(added), "fn fresh() {}\n").unwrap();
        git(p, &["add", "--intent-to-add", "--", added]);
        assert!(
            git(p, &["diff", "HEAD"]).contains("+++ \"b/src/new\\nfile.rs\""),
            "git must quote the name for this test to hold"
        );

        assert_eq!(
            changed_symbols(&Source::Uncommitted, p),
            [
                (PathBuf::from(added), None, vec!["fresh".to_string()]),
                (PathBuf::from(changed), None, vec!["more".to_string()]),
            ]
        );
    }

    /// A file pair whose old side's name git quotes reads both sides
    /// (#414). On Windows every path git quotes holds a `\`, which the
    /// absolute file pair tests above cover; a `"` is no name there.
    #[cfg(unix)]
    #[test]
    fn a_file_pair_whose_name_git_quotes_shows_its_symbols() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (PathBuf::from("q\"a.rs"), PathBuf::from("b.rs"));
        fs::write(dir.path().join(&a), "fn f() -> u32 { 1 }\n").unwrap();
        fs::write(dir.path().join(&b), "fn f() -> u32 { 2 }\n").unwrap();

        assert_eq!(
            changed_symbols(&Source::Files(a, b.clone()), dir.path()),
            [(b, None, vec!["f".to_string()])]
        );
    }

    #[test]
    fn scoped_detail_keeps_removed_lines_of_a_text_file() {
        let dir = repo_with(&[("notes.txt", "one\ntwo\n")]);
        write_files(dir.path(), &[("notes.txt", "one\nthree\n")]);
        commit_all(dir.path(), "edit notes");
        let out = diff_at(dir.path(), last_commit(), Some("notes.txt")).unwrap();
        assert!(out.contains("(+1/\u{2212}1"), "{out}");
        assert!(out.contains("-   2| two"), "removed line:\n{out}");
        assert!(out.contains("+   2| three"), "added line:\n{out}");
    }

    #[test]
    fn scoped_detail_keeps_removed_lines_of_a_function() {
        let dir = repo_with(&[(
            "src/lib.rs",
            "fn keep() {\n    1\n}\n\nfn edit() {\n    let a = 1;\n    let b = 2;\n    a + b\n}\n",
        )]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "fn keep() {\n    1\n}\n\nfn edit() {\n    let a = 1;\n    let b = 3;\n    a + b\n}\n",
            )],
        );
        let out = diff_at(dir.path(), Source::Uncommitted, Some("src/lib.rs")).unwrap();
        assert!(out.contains("(+1/\u{2212}1"), "{out}");
        // Real file line numbers, not counted from the symbol's first line.
        assert!(
            out.contains("-   7|     let b = 2;"),
            "removed line:\n{out}"
        );
        assert!(out.contains("+   7|     let b = 3;"), "added line:\n{out}");
    }

    #[test]
    fn same_named_methods_keep_their_own_changes() {
        let dir = repo_with_two_runs_changed();
        let out = diff_at(dir.path(), last_commit(), Some("src/service.ts")).unwrap();
        let section = |name: &str| {
            let start = out
                .find(&format!("] {name} —"))
                .unwrap_or_else(|| panic!("no {name} section:\n{out}"));
            let rest = &out[start..];
            let end = rest[1..].find("\n## ").map_or(rest.len(), |i| i + 1);
            rest[..end].to_string()
        };
        let a = section("A::run");
        let b = section("B::run");
        assert!(a.contains("value = 2") && !a.contains("value = 3"), "{a}");
        assert!(b.contains("value = 3") && !b.contains("value = 2"), "{b}");
        // Each changed line shows once, under its innermost symbol.
        assert_eq!(out.matches("+   3|").count(), 1, "{out}");
        assert!(out.contains("(+2/\u{2212}2, 4 symbols)"), "{out}");
    }

    /// A hunk's context lines inside an unchanged symbol belong to that
    /// symbol, which is not shown, so they never reach another block.
    #[test]
    fn context_inside_an_unchanged_symbol_stays_with_it() {
        let dir = repo_with(&[(
            "src/a.rs",
            "fn alpha() {\n    1\n}\n\nfn beta() {\n    2\n}\n",
        )]);
        write_files(
            dir.path(),
            &[(
                "src/a.rs",
                "fn alpha() {\n    100\n}\n\nfn beta() {\n    2\n}\n\nfn gamma() {\n    3\n}\n",
            )],
        );
        commit_all(dir.path(), "edit alpha, add gamma");
        let out = diff_at(dir.path(), last_commit(), Some("src/a.rs")).unwrap();
        assert!(!out.contains("beta"), "{out}");
        let outside = &out[out.find("## outside symbols").expect(&out)..];
        assert_eq!(
            outside, "## outside symbols\n      4| \n  ... 3 unchanged lines (L5-7)\n  +   8| \n",
            "{out}"
        );
    }

    /// The same holds inside a changed type: an unchanged member keeps its
    /// context, so the type's block shows only the type's own lines.
    #[test]
    fn context_inside_an_unchanged_member_stays_with_it() {
        let class = "class A {\n  // v1\n  run() {\n    return 1;\n  }\n}\n";
        let dir = repo_with(&[("src/a.ts", class)]);
        write_files(dir.path(), &[("src/a.ts", &class.replace("v1", "v2"))]);
        commit_all(dir.path(), "edit the comment");
        let out = diff_at(dir.path(), last_commit(), Some("src/a.ts")).unwrap();
        assert!(!out.contains("run"), "{out}");
        assert!(out.contains("+   2|   // v2"), "{out}");
        assert!(!out.contains("return 1;"), "{out}");
    }

    #[test]
    fn generated_file_counts_its_changed_lines() {
        let dir = repo_with(&[("package-lock.json", "{\n  \"a\": 1\n}\n")]);
        write_files(
            dir.path(),
            &[("package-lock.json", "{\n  \"a\": 2,\n  \"b\": 3\n}\n")],
        );
        let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
        assert!(out.contains("(+2/−1, generated)"), "{out}");
    }
}
