//! Files git does not track yet, shown as added by a diff against the
//! working tree.

use std::io;
use std::path::Path;

use rayon::prelude::*;
use tilth_core::program::source;
use tilth_core::program::source::{MAX_FILE_SIZE, OpenFile};

use super::change::FileOverlay;
use super::error::Unread;
use super::overlay::{Unlinked, compute_overlay};
use super::parse::{self, DiffLine, DiffLineKind, FileDiff, FileStatus, Hunk};
use super::sides::{Sides, Texts};
use crate::git::{Git, GitError};

/// How many untracked files a diff reads and shows. The rest are counted,
/// so a tree nobody ignored cannot flood the answer.
pub(super) const CAP: usize = 100;

/// The untracked files a diff shows, and how many more it left out.
pub(super) struct Untracked {
    pub files: Vec<Unlinked>,
    pub left_out: usize,
}

/// The files in `repo` that git neither tracks nor ignores and that `keep`
/// picks, each as an added file. The first [`CAP`] in git's order are read;
/// the rest are counted.
///
/// `git ls-files --others --exclude-standard` names every such file, also
/// each file inside a new directory, by the ignore rules `git status`
/// applies. The overview counts uncommitted files with
/// `git status --untracked-files=all`, so both count the same files.
pub(super) fn untracked(
    repo: &Path,
    sides: &Sides,
    keep: impl Fn(&Path) -> bool,
) -> Result<Untracked, GitError> {
    let listed = Git::new(repo, "ls-files")
        .args(&["--others", "--exclude-standard", "-z"])
        .run()?;
    let mut paths = listed
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(Path::new)
        .filter(|path| keep(path));
    let read: Vec<&Path> = paths.by_ref().take(CAP).collect();
    let left_out = paths.count();
    let files = read
        .into_par_iter()
        .map(|path| added(path, sides, repo))
        .collect();
    Ok(Untracked { files, left_out })
}

/// What an untracked file holds, read within the size limit.
enum Content {
    Text(String),
    Binary,
    TooLarge,
}

/// The overlay of the untracked file at `path`, whose whole content is
/// added. A binary file is named, and a file over [`MAX_FILE_SIZE`] is named
/// and not read.
fn added(path: &Path, sides: &Sides, repo: &Path) -> Unlinked {
    let mut file_diff = FileDiff {
        path: path.to_path_buf(),
        old_path: None,
        status: FileStatus::Added,
        mode: None,
        hunks: Vec::new(),
        is_generated: parse::is_generated(path),
        is_binary: false,
    };
    match content(&repo.join(path)) {
        Ok(Content::Text(text)) => file_diff.hunks = whole_file_added(&text),
        Ok(Content::Binary) => file_diff.is_binary = true,
        Ok(Content::TooLarge) => {
            return unread(path, Unread::TooLarge).into();
        }
        Err(source) => {
            let why = Unread::Io {
                path: path.to_path_buf(),
                source,
            };
            return unread(path, why).into();
        }
    }
    let mut file = compute_overlay(&file_diff, &Texts::new(sides, repo));
    file.overlay.status = FileStatus::Untracked;
    file
}

/// The overlay of an untracked file that was not read, saying `why`.
fn unread(path: &Path, why: Unread) -> FileOverlay {
    FileOverlay {
        path: path.to_path_buf(),
        old_path: None,
        status: FileStatus::Untracked,
        mode: None,
        symbol_changes: Vec::new(),
        other_lines: Vec::new(),
        lines: None,
        conflicts: Vec::new(),
        is_generated: false,
        is_binary: false,
        read_error: Some(why),
    }
}

/// The file at `path`, read only when it is within [`MAX_FILE_SIZE`]. A
/// pipe, socket or device reads as empty text, as everywhere in tilth.
fn content(path: &Path) -> io::Result<Content> {
    let Some(mut file) = OpenFile::open(path)? else {
        return Ok(Content::Text(String::new()));
    };
    if file.len() > MAX_FILE_SIZE {
        return Ok(Content::TooLarge);
    }
    Ok(source::into_text(file.read_all()?).map_or(Content::Binary, Content::Text))
}

/// The one hunk that adds every line of `text`, as git writes it for a new
/// file. An empty file has no hunk.
fn whole_file_added(text: &str) -> Vec<Hunk> {
    let lines: Vec<DiffLine> = text
        .lines()
        .zip(1..)
        .map(|(content, line)| DiffLine {
            kind: DiffLineKind::Added,
            line,
            content: content.to_owned(),
        })
        .collect();
    let Some(new_count) = lines.last().map(|last| last.line) else {
        return Vec::new();
    };
    vec![Hunk {
        old_start: 0,
        old_count: 0,
        new_start: 1,
        new_count,
        lines,
    }]
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tilth_core::WalkConfig;

    use super::*;
    use crate::diff::change::{ChangeType, LineCounts};
    use crate::diff::changes;
    use crate::diff::scope::ScopeSpec;
    use crate::diff::sides::Source;
    use crate::diff::tests::{commit_all, diff_at, repo_with, uncommitted, write_files};
    use crate::git::tests::git;

    const NEW_RS: &str = "pub fn zz_new() {}\n\npub struct Thing;\n";

    /// `count` untracked files under `build/`, named in git's order.
    fn write_build_files(root: &Path, count: usize) {
        let names: Vec<String> = (0..count).map(|i| format!("build/gen_{i:03}.rs")).collect();
        let files: Vec<(&str, &str)> = names
            .iter()
            .map(|name| (name.as_str(), "fn generated() {}\n"))
            .collect();
        write_files(root, &files);
    }

    /// The reproduction of #507: a new file git does not track yet is an
    /// added file, with its definitions.
    #[test]
    fn an_untracked_file_is_an_added_file_with_its_definitions() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_files(dir.path(), &[("src/new.rs", NEW_RS)]);

        let changes = uncommitted(dir.path());

        let [file] = changes.files.as_slice() else {
            panic!("{changes:#?}");
        };
        assert_eq!(file.path, Path::new("src/new.rs"));
        assert_eq!(file.status, FileStatus::Untracked);
        let lines = LineCounts {
            added: 3,
            removed: 0,
        };
        assert_eq!(file.lines, Some(lines));
        let symbols: Vec<(&str, bool)> = file
            .symbol_changes
            .iter()
            .map(|c| (c.name.as_str(), matches!(c.change, ChangeType::Added)))
            .collect();
        assert_eq!(symbols, [("zz_new", true), ("Thing", true)]);
        assert_eq!(changes.untracked_left_out, 0);
    }

    #[test]
    fn an_untracked_file_shows_beside_a_modified_tracked_file() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {\n    1\n}\n")]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "fn old() {\n    2\n}\n"),
                ("src/new.rs", NEW_RS),
            ],
        );

        let files: Vec<(PathBuf, FileStatus)> = uncommitted(dir.path())
            .files
            .into_iter()
            .map(|f| (f.path, f.status))
            .collect();

        assert_eq!(
            files,
            [
                (PathBuf::from("src/lib.rs"), FileStatus::Modified),
                (PathBuf::from("src/new.rs"), FileStatus::Untracked)
            ]
        );
    }

    #[test]
    fn an_ignored_file_is_not_shown() {
        let dir = repo_with(&[(".gitignore", "*.log\nbuild/\n")]);
        write_files(dir.path(), &[("debug.log", "x\n")]);
        write_build_files(dir.path(), 2);

        let changes = uncommitted(dir.path());

        assert!(changes.files.is_empty(), "{changes:#?}");
        assert_eq!(changes.untracked_left_out, 0);
    }

    /// Git stages nothing it does not track, so a staged diff never shows an
    /// untracked file.
    #[test]
    fn a_staged_diff_leaves_untracked_files_out() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_files(dir.path(), &[("src/new.rs", NEW_RS)]);

        let changes = changes(&Source::Staged, dir.path(), None).unwrap();

        assert!(changes.files.is_empty(), "{changes:#?}");
        assert_eq!(changes.untracked_left_out, 0);
    }

    /// A tree nobody ignored is read up to the cap, in git's order, and the
    /// rest are counted.
    #[test]
    fn untracked_files_past_the_cap_are_counted_not_read() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_build_files(dir.path(), CAP + 3);

        let changes = uncommitted(dir.path());

        assert_eq!(changes.files.len(), CAP);
        assert_eq!(changes.files[0].path, Path::new("build/gen_000.rs"));
        assert_eq!(changes.untracked_left_out, 3);
        for source in [Source::Uncommitted, Source::Rev("HEAD".to_string())] {
            let out = diff_at(dir.path(), source, None).unwrap();
            assert!(out.contains(" — 100 files; symbols: 100 new (~"), "{out}");
            assert!(
                out.contains("... truncated: 3 untracked files left out. Narrow with scope."),
                "{out}"
            );
        }
    }

    /// A scope picks the untracked files it names before the cap, so a file
    /// past the cap of the whole tree is still found.
    #[test]
    fn scope_names_an_untracked_file_past_the_cap() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_build_files(dir.path(), CAP + 3);
        write_files(dir.path(), &[("src/new.rs", NEW_RS)]);
        let top = crate::git::toplevel(dir.path()).unwrap();
        let scope = ScopeSpec::new("src/new.rs", dir.path(), Some(&top));

        let changes = changes(&Source::Uncommitted, dir.path(), Some(&scope)).unwrap();

        let paths: Vec<&Path> = changes.files.iter().map(|f| f.path.as_path()).collect();
        assert_eq!(paths, [Path::new("src/new.rs")]);
        assert_eq!(changes.untracked_left_out, 0);
        let out = diff_at(dir.path(), Source::Uncommitted, Some("src/new.rs:zz_new")).unwrap();
        assert!(out.contains("zz_new"), "{out}");
    }

    #[test]
    fn an_untracked_file_over_the_size_limit_is_named_not_read() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        let filler = "// filler line\n".repeat(40_000);
        let big = format!("{filler}fn hidden() {{}}\n");
        assert!(big.len() as u64 > tilth_core::program::source::MAX_FILE_SIZE);
        write_files(dir.path(), &[("src/big.rs", &big)]);

        let changes = uncommitted(dir.path());

        let [file] = changes.files.as_slice() else {
            panic!("{changes:#?}");
        };
        assert!(file.symbol_changes.is_empty(), "{file:#?}");
        assert!(file.other_lines.is_empty(), "{file:#?}");
        assert_eq!(
            file.read_error.as_ref().map(ToString::to_string).as_deref(),
            Some("larger than the 500 KB read limit")
        );
    }

    #[test]
    fn an_untracked_binary_file_is_named_not_read() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        fs::write(dir.path().join("logo.png"), b"\x89PNG\0\x01\x02").unwrap();

        let changes = uncommitted(dir.path());

        let [file] = changes.files.as_slice() else {
            panic!("{changes:#?}");
        };
        assert!(file.is_binary, "{file:#?}");
        assert_eq!(file.status, FileStatus::Untracked);
        assert_eq!(file.lines, None);
    }

    /// The overview at the start of a session and the uncommitted diff count
    /// the same files: tracked changes, staged ones, and each untracked file,
    /// also inside a new directory.
    #[test]
    fn the_diff_and_the_overview_count_the_same_uncommitted_files() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {\n    1\n}\n")]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "fn old() {\n    2\n}\n"),
                ("staged.rs", "fn staged() {}\n"),
                ("new.rs", NEW_RS),
                ("tools/a.rs", "fn a() {}\n"),
                ("tools/b.rs", "fn b() {}\n"),
            ],
        );
        git(dir.path(), &["add", "staged.rs"]);

        let files = uncommitted(dir.path()).files.len();
        let overview = crate::overview::fingerprint(
            dir.path(),
            WalkConfig::default(),
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        );

        assert_eq!(files, 5);
        assert!(
            overview
                .text
                .contains(&format!(", {files} uncommitted files")),
            "{}",
            overview.text
        );
    }

    /// A diff against the working tree lists the files git does not track,
    /// whatever revision its old side is. A range between two revisions
    /// reads no working tree.
    #[test]
    fn a_revision_against_the_working_tree_lists_untracked_files() {
        let dir = repo_with(&[("src/lib.rs", "fn old() {}\n")]);
        write_files(
            dir.path(),
            &[("src/lib.rs", "fn old() {}\n\nfn more() {}\n")],
        );
        commit_all(dir.path(), "second");
        write_files(dir.path(), &[("src/new.rs", NEW_RS)]);

        let names_it = |source: &str| {
            let out = diff_at(dir.path(), Source::Rev(source.to_string()), None).unwrap();
            out.contains("## src/new.rs (")
        };
        for (source, listed) in [
            ("HEAD", true),
            ("HEAD~1", true),
            ("HEAD~1..HEAD", false),
            ("HEAD~1...HEAD", false),
            ("HEAD..", false),
        ] {
            assert_eq!(names_it(source), listed, "{source}");
        }
    }
}
