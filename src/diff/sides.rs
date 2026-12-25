//! Which two versions a diff compares, the patch git makes of them, and what
//! each holds of a file.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use tilth_core::program::source::OpenFile;
use tilth_core::program::{shown, source};

use super::error::{DiffError, Unread};
use super::parse::FileDiff;
use crate::error::{Error, path_error};
use crate::git::{self, Git, GitError};

/// Where the changes come from.
#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    Uncommitted,
    Staged,
    Rev(String),
    Files(PathBuf, PathBuf),
    Patch(PathBuf),
}

/// Spell git's parent shorthands as the range they mean, so the patch and
/// the content of both sides come from the same two revisions: `X^!` and
/// `X^-` are `X^..X`, and `X^-N` is `X^N..X`. `X^@` names every parent of
/// `X` and no second side, so it is refused. Any other revision is kept.
pub(super) fn expand_parent_shorthand(rev: &str) -> Result<String, DiffError> {
    if let Some(commit) = rev.strip_suffix("^@") {
        return Err(DiffError::EveryParent {
            commit: commit.to_owned(),
        });
    }
    if let Some(commit) = rev.strip_suffix("^!") {
        return Ok(format!("{commit}^..{commit}"));
    }
    if let Some((commit, n)) = rev.rsplit_once("^-")
        && n.bytes().all(|b| b.is_ascii_digit())
    {
        let n = if n.is_empty() { "1" } else { n };
        return Ok(format!("{commit}^{n}..{commit}"));
    }
    Ok(rev.to_string())
}

/// Where one side of a diff reads a file's content from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Side {
    /// A committed blob: `git show <rev>:<path>`.
    Rev(String),
    /// The staged blob: `git show :<path>`.
    Index,
    /// The file in the working tree.
    WorkingTree,
    /// A file named outside git (`a`/`b` file-to-file diffs).
    File(PathBuf),
    /// No content to read (a patch file names no revisions).
    Unavailable,
}

impl Side {
    /// How git is asked for the file at `path` here, where git holds it.
    fn spec(&self, path: &Path) -> Option<String> {
        match self {
            Self::Rev(rev) => Some(in_revision(rev, path)),
            Self::Index => Some(in_revision("", path)),
            Self::WorkingTree | Self::File(_) | Self::Unavailable => None,
        }
    }
}

/// The spec of the file at `path` in `rev`, which is empty for the index.
#[expect(
    clippy::disallowed_methods,
    reason = "by design: a revision spec is text, so a path that is not UTF-8 is not found in a revision"
)]
fn in_revision(rev: &str, path: &Path) -> String {
    format!("{rev}:{}", path.to_string_lossy())
}

/// The old and new side of a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Sides {
    pub old: Side,
    pub new: Side,
}

/// Decide where each side of `source` reads content from. This is the one
/// place that knows what a revision range means:
/// - `a..b` compares `a` with `b`, and `a...b` compares the merge base of
///   `a` and `b` with `b`, as `git diff` does. An empty end means `HEAD`.
/// - A single revision compares it with the working tree.
/// - Before the first commit, `HEAD` is the empty tree.
pub(super) fn resolve_sides(source: &Source, repo: &Path) -> Result<Sides, GitError> {
    let or_head = |rev: &str| {
        if rev.is_empty() {
            "HEAD".to_string()
        } else {
            rev.to_string()
        }
    };
    Ok(match source {
        Source::Uncommitted => Sides {
            old: Side::Rev(head_or_empty_tree(repo)?),
            new: Side::WorkingTree,
        },
        Source::Staged => Sides {
            old: Side::Rev(head_or_empty_tree(repo)?),
            new: Side::Index,
        },
        Source::Rev(r) => {
            if let Some((a, b)) = r.split_once("...") {
                let (a, b) = (or_head(a), or_head(b));
                Sides {
                    old: Side::Rev(git::merge_base(repo, &a, &b)?),
                    new: Side::Rev(b),
                }
            } else if let Some((a, b)) = r.split_once("..") {
                Sides {
                    old: Side::Rev(or_head(a)),
                    new: Side::Rev(or_head(b)),
                }
            } else {
                Sides {
                    old: Side::Rev(r.clone()),
                    new: Side::WorkingTree,
                }
            }
        }
        Source::Files(a, b) => Sides {
            old: Side::File(a.clone()),
            new: Side::File(b.clone()),
        },
        Source::Patch(_) => Sides {
            old: Side::Unavailable,
            new: Side::Unavailable,
        },
    })
}

/// `HEAD`, or the empty tree in a repository with no commit yet.
fn head_or_empty_tree(repo: &Path) -> Result<String, GitError> {
    let head = Git::new(repo, "rev-parse")
        .args(&["--verify", "--quiet", "HEAD^{commit}"])
        .run();
    match head {
        Ok(_) => Ok("HEAD".to_string()),
        Err(_) => git::empty_tree(repo),
    }
}

/// Execute a git diff command and return raw unified diff output.
///
/// Git runs inside `repo`. `sides` are `source`'s, from
/// `resolve_sides`: an uncommitted diff compares the working tree with the
/// old side they already name.
pub(super) fn run_git_diff(
    source: &Source,
    sides: &Sides,
    repo: &Path,
) -> Result<String, DiffError> {
    match source {
        Source::Patch(path) => {
            let path = &repo.join(path);
            if path.is_dir() {
                return Err(Error::IsDirectory { path: path.clone() }.into());
            }
            // A patch may come through a pipe, as `--patch <(git diff)`
            // hands it over, so this read waits for the writer on purpose.
            #[expect(
                clippy::disallowed_methods,
                reason = "by design: a patch may come through a pipe, so this read waits for its writer"
            )]
            let content = std::fs::read_to_string(path);
            return Ok(content.map_err(|e| path_error(path, e))?);
        }
        // `git diff --no-index` exits 1 for a file it cannot access, the
        // code it also gives for files that differ, so its patch would be
        // empty and read as "No changes." (#358). Each side opens first.
        Source::Files(fa, fb) => {
            for path in [fa, fb] {
                open_side(&repo.join(path))?;
            }
        }
        _ => {}
    }

    // Pin the output shape. User git config can otherwise swap in an external
    // diff tool, colour the patch, drop or rename the `a/` `b/` prefixes, or
    // make paths cwd-relative, and the parser misreads each one as "no
    // changes" or a wrong path (#208). The runner pins the rest.
    let git = Git::new(repo, "diff").args(&[
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    let git = match (source, &sides.old) {
        // working tree vs HEAD (unstaged + staged)
        (Source::Uncommitted, Side::Rev(head)) => git.revision(head),
        (Source::Staged, _) => git.args(&["--staged"]),
        (Source::Rev(r), _) => git.range(r),
        // `git diff --no-index` exits 1 when the files differ. Any other
        // failure is an error.
        (Source::Files(fa, fb), _) => git.args(&["--no-index"]).path(fa).path(fb).success_on(1),
        // A patch was read above, and `resolve_sides` gives an uncommitted
        // diff a revision.
        (Source::Patch(_) | Source::Uncommitted, _) => unreachable!(),
    };
    Ok(git.run()?)
}

/// Open one side of a file pair the way a read opens it, so a side that is
/// missing or unreadable fails with the read's error. A directory is left to
/// git, which walks it.
fn open_side(path: &Path) -> Result<(), Error> {
    let meta = fs::metadata(path).map_err(|e| path_error(path, e))?;
    if !meta.is_dir() {
        OpenFile::open(path).map_err(|e| path_error(path, e))?;
    }
    Ok(())
}

/// Human-readable label for a diff source.
pub(super) fn source_label(source: &Source) -> String {
    match source {
        Source::Uncommitted => "uncommitted".to_string(),
        Source::Staged => "staged".to_string(),
        Source::Rev(r) => r.clone(),
        Source::Files(a, b) => format!("{} vs {}", shown::path(a), shown::path(b)),
        Source::Patch(p) => format!("patch: {}", shown::path(p)),
    }
}

/// What the two sides of a diff hold of its files.
#[derive(Debug)]
pub(super) struct Texts<'a> {
    pub sides: &'a Sides,
    repo: &'a Path,
    /// Those git has given so far, by [`Side::spec`].
    from_git: HashMap<String, String>,
}

impl<'a> Texts<'a> {
    /// Reads each file when it is asked for.
    pub fn new(sides: &'a Sides, repo: &'a Path) -> Self {
        Self {
            sides,
            repo,
            from_git: HashMap::new(),
        }
    }

    /// Reads at once what git holds of `files`. What it does not give is asked
    /// for again alone, so that git says why.
    pub fn of(files: &[FileDiff], sides: &'a Sides, repo: &'a Path) -> Self {
        let shown = files.iter().filter(|file| file.is_read());
        let specs = shown.flat_map(|file| {
            let old = file.path_before().and_then(|path| sides.old.spec(path));
            let new = file.path_after().and_then(|path| sides.new.spec(path));
            old.into_iter().chain(new)
        });
        Self {
            from_git: git::texts(repo, specs).unwrap_or_default(),
            ..Self::new(sides, repo)
        }
    }

    /// The old and the new text of `file`. An added file has no old side and a
    /// deleted one no new side: both read as empty.
    pub fn both(&self, file: &FileDiff) -> Result<(Cow<'_, str>, Cow<'_, str>), Unread> {
        let read = |side, path: Option<&Path>| {
            path.map_or_else(|| Ok(Cow::default()), |path| self.read(side, path))
        };
        Ok((
            read(&self.sides.old, file.path_before())?,
            read(&self.sides.new, file.path_after())?,
        ))
    }

    fn read(&self, side: &Side, path: &Path) -> Result<Cow<'_, str>, Unread> {
        let given = side.spec(path).and_then(|spec| self.from_git.get(&spec));
        given.map_or_else(
            || read_side(side, path, self.repo).map(Cow::Owned),
            |text| Ok(Cow::Borrowed(text.as_str())),
        )
    }
}

/// Read the file the patch names `path` from one side of a diff. Git runs
/// in `repo` and names a file from there: from the repository top, or for
/// a file pair from the side's own root.
fn read_side(side: &Side, path: &Path, repo: &Path) -> Result<String, Unread> {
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
        Side::Rev(rev) => Ok(git_show(&in_revision(rev, path), repo)?),
        Side::Index => Ok(git_show(&in_revision("", path), repo)?),
        Side::WorkingTree => read(path),
        Side::File(root) => read(&file_under(root, path).ok_or_else(|| Unread::Outside {
            path: path.to_path_buf(),
            root: root.clone(),
        })?),
        Side::Unavailable => Err(Unread::InPatchAlone),
    }
}

/// The file the patch names `path` in one side of a file pair, whose root
/// is a file or a directory. Git names it as the root followed by its path
/// inside, and drops an absolute root's leading `/`. A root that is a file
/// is the file itself.
pub(super) fn file_under(root: &Path, path: &Path) -> Option<PathBuf> {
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
fn git_show(spec: &str, repo: &Path) -> Result<String, GitError> {
    Git::new(repo, "show").revision(spec).run()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use super::*;
    use crate::diff::parse::parse_unified_diff;
    use crate::diff::tests::{
        ask, commit_all, diff_at, diff_from, from_of, last_commit, log_at, repo_with, run_diff_in,
        setup_test_repo, write_files,
    };
    use crate::git::tests::{git, git_stderr, repo};

    /// The files of a patch that git holds come from one reading of it.
    #[test]
    fn git_gives_the_files_of_a_patch_at_once() {
        let dir = repo_with(&[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);
        write_files(dir.path(), &[("a.rs", "fn a() { 1 }\n"), ("c.rs", "")]);
        git(dir.path(), &["mv", "b.rs", "moved.rs"]);
        git(dir.path(), &["add", "a.rs", "c.rs"]);
        for (source, expected) in [
            (
                Source::Staged,
                &["HEAD:a.rs", ":a.rs", ":c.rs", "HEAD:b.rs", ":moved.rs"][..],
            ),
            (Source::Uncommitted, &["HEAD:a.rs", "HEAD:b.rs"]),
        ] {
            let sides = resolve_sides(&source, dir.path()).unwrap();
            let raw = run_git_diff(&source, &sides, dir.path()).unwrap();
            let texts = Texts::of(&parse_unified_diff(&raw), &sides, dir.path());
            let mut given: Vec<&str> = texts.from_git.keys().map(String::as_str).collect();
            let mut expected = expected.to_vec();
            given.sort_unstable();
            expected.sort_unstable();
            assert_eq!(given, expected, "{source:?}");
        }
    }

    /// Every git call that takes a caller's revision ends option parsing
    /// before it, so a revision that reaches git without passing through
    /// `Ask::new` still cannot act as an option. `--output=<path>` would
    /// otherwise make git overwrite that file.
    #[test]
    fn git_revision_arguments_cannot_act_as_options() {
        let repo = setup_test_repo();
        let outside = tempfile::tempdir().expect("failed to create tempdir");
        let victim = outside.path().join("victim.txt");
        let injected = format!("--output={}", victim.display());

        std::fs::write(&victim, "keep me\n").unwrap();
        let source = Source::Rev(injected.clone());
        let sides = resolve_sides(&source, repo.path()).unwrap();
        let _ = run_git_diff(&source, &sides, repo.path());
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "keep me\n",
            "git diff"
        );

        std::fs::write(&victim, "keep me\n").unwrap();
        let _ = log_at(repo.path(), &injected, None);
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "keep me\n",
            "git log"
        );

        std::fs::write(&victim, "keep me\n").unwrap();
        let _ = git_show(&injected, repo.path());
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "keep me\n",
            "git show"
        );
    }

    /// `git diff --no-index` exits 1 for a file it cannot access, as it does
    /// for files that differ, so a missing side read as "No changes." (#358).
    /// It fails the way a read of it fails, resolved against the checkout.
    #[test]
    fn a_missing_side_of_a_file_pair_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
        let pair_error = |a: &str, b: &str| {
            let source = Source::Files(PathBuf::from(a), PathBuf::from(b));
            match diff_from(source, dir.path(), None, None, None, 0, None) {
                Err(DiffError::UnreadFile(Error::NotFound { path, suggestion })) => {
                    (path, suggestion)
                }
                other => panic!("{other:?}"),
            }
        };
        let missing =
            |name: &str, suggestion: &str| (dir.path().join(name), Some(suggestion.to_owned()));

        assert_eq!(pair_error("a.rx", "b.rs"), missing("a.rx", "a.rs"));
        assert_eq!(pair_error("a.rs", "b.rx"), missing("b.rx", "b.rs"));
        assert_eq!(pair_error("a.rx", "b.rx"), missing("a.rx", "a.rs"));
    }

    /// A side that exists but cannot be opened names itself too, in the
    /// words a read of it uses, before git reports it in its own.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_side_of_a_file_pair_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.rs"), dir.path().join("b.rs"));
        fs::write(&a, "fn a() {}\n").unwrap();
        fs::write(&b, "fn b() {}\n").unwrap();
        fs::set_permissions(&b, fs::Permissions::from_mode(0o000)).unwrap();
        if OpenFile::open(&b).is_ok() {
            eprintln!("skipped: permissions do not bind this user, so no file can be locked");
            return;
        }
        let err = diff_from(
            Source::Files(a, b.clone()),
            dir.path(),
            None,
            None,
            None,
            0,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(&err, DiffError::UnreadFile(Error::PermissionDenied { path }) if *path == b),
            "{err}"
        );
    }

    /// A pair of directories reads each file from the side it lies in, so
    /// a changed, added, deleted or nested file shows its symbols (#364).
    /// So does a file paired with a directory, which git compares with the
    /// file of the same name in it. Git prints relative and absolute roots
    /// differently, and both are read.
    #[test]
    fn a_pair_of_directories_reads_each_file_from_its_side() {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in [
            ("d1/x.rs", "fn a() {\n    1\n}\n"),
            ("d2/x.rs", "fn a() {\n    2\n}\n"),
            ("d1/gone.rs", "fn gone() {}\n"),
            ("d2/fresh.rs", "fn fresh() {}\n"),
            ("d1/sub/s.rs", "fn s() { 1 }\n"),
            ("d2/sub/s.rs", "fn s() { 2 }\n"),
        ] {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let pair = |a: PathBuf, b: PathBuf| {
            diff_from(Source::Files(a, b), dir.path(), None, None, None, 0, None).unwrap()
        };

        for root in [Path::new(""), dir.path()] {
            let out = pair(root.join("d1"), root.join("d2"));
            assert!(
                out.contains("4 files; symbols: 2 changed, 1 new and 1 deleted"),
                "{out}"
            );
            if root.is_absolute() {
                for file in ["d1/gone.rs", "d2/fresh.rs", "d2/x.rs", "d2/sub/s.rs"] {
                    let heading = format!("## {} (+", shown::path(&root.join(file)));
                    assert!(out.contains(&heading), "{heading:?}: {out}");
                }
            }
            for line in [
                "x.rs (+1/−1, 1 symbol)\n  [~]      a ",
                "s.rs (+1/−1, 1 symbol)\n  [~]      s ",
                "fresh.rs (+1/−0, new, 1 symbol)\n  [+]      fresh ",
                "gone.rs (+0/−1, deleted, 1 symbol)\n  [-]      gone ",
            ] {
                assert!(out.contains(line), "{line:?} in:\n{out}");
            }
        }
        for (a, b) in [("d1/x.rs", "d2"), ("d1", "d2/x.rs")] {
            let out = pair(PathBuf::from(a), PathBuf::from(b));
            assert!(
                out.contains("x.rs (+1/−1, 1 symbol)\n  [~]      a "),
                "{a} vs {b}:\n{out}"
            );
        }
    }

    /// The two sides of a file with a byte-order mark differ only where the
    /// file changed, though one side comes from git and one from the disk.
    #[test]
    fn a_byte_order_mark_is_no_change() {
        let one = "\u{feff}fn one() {}\nfn two() {\n    2\n}\n";
        let dir = repo_with(&[("a.rs", one)]);
        write_files(dir.path(), &[("a.rs", &one.replace("    2", "    3"))]);
        let out = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(out.contains("## a.rs (+1/−1, 1 symbol)"), "{out}");
    }

    /// Git can be told to compare a binary file as text. The file on disk is
    /// not read as text, so its functions are not said to be gone.
    #[test]
    fn a_binary_file_git_compares_as_text_has_no_symbols_to_compare() {
        let dir = repo_with(&[
            (".gitattributes", "*.rs diff\n"),
            ("a.rs", "fn one() {}\nfn two() {}\n"),
        ]);
        write_files(dir.path(), &[("a.rs", "// \0\nfn one() {}\nfn two() {}\n")]);
        let out = run_diff_in(dir.path(), Source::Uncommitted, None, None, false, None).unwrap();
        assert!(
            out.contains("## a.rs (+1/−0, symbols unavailable: a.rs is binary)"),
            "{out}"
        );
    }

    /// Stage one change inside `goodbye`, so the patch has a symbol to
    /// attribute the hunk to and a blank context line (the gap between
    /// `hello` and `goodbye`) three lines above it.
    fn stage_goodbye_change(dir: &Path) {
        let main_rs = dir.join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"bye\")", "println!(\"farewell\")"),
        )
        .unwrap();
        git(dir, &["add", "-A"]);
    }

    fn staged_diff(dir: &Path) -> String {
        run_diff_in(dir, Source::Staged, None, None, false, None).unwrap()
    }

    /// `diff.external` replaces the unified patch with whatever the tool
    /// prints. With `true` that is nothing, which used to read as "No changes.".
    #[test]
    fn staged_diff_bypasses_diff_external() {
        let dir = setup_test_repo();
        git(dir.path(), &["config", "diff.external", "true"]);
        stage_goodbye_change(dir.path());
        let result = staged_diff(dir.path());
        assert!(
            result.contains("goodbye"),
            "external diff tool must be bypassed:\n{result}"
        );
    }

    /// `color.ui=always` wraps the patch in escape codes the parser cannot read.
    #[test]
    fn staged_diff_ignores_color_ui_always() {
        let dir = setup_test_repo();
        git(dir.path(), &["config", "color.ui", "always"]);
        stage_goodbye_change(dir.path());
        let result = staged_diff(dir.path());
        assert!(
            result.contains("goodbye"),
            "colour codes must not reach the parser:\n{result}"
        );
    }

    /// `diff.noprefix` and `diff.mnemonicPrefix` change the `a/` `b/` prefixes
    /// the parser keys on; the file came out as `src/main.rs src/main.rs` or
    /// `c/src/main.rs i/src/main.rs`.
    #[test]
    fn staged_diff_pins_path_prefixes() {
        for (key, value) in [("diff.noprefix", "true"), ("diff.mnemonicPrefix", "true")] {
            let dir = setup_test_repo();
            git(dir.path(), &["config", key, value]);
            stage_goodbye_change(dir.path());
            let result = staged_diff(dir.path());
            assert!(
                result.contains("## src/main.rs")
                    && !result.contains("src/main.rs src/main.rs")
                    && !result.contains("i/src/main.rs"),
                "{key}={value}: path must be unprefixed and repo-relative:\n{result}"
            );
        }
    }

    /// `diff.suppressBlankEmpty` emits a blank context line as "" instead of
    /// " ". The parser drops such lines, shifting every line after them.
    #[test]
    fn run_git_diff_keeps_blank_context_lines() {
        let dir = setup_test_repo();
        git(dir.path(), &["config", "diff.suppressBlankEmpty", "true"]);
        stage_goodbye_change(dir.path());
        let sides = resolve_sides(&Source::Staged, dir.path()).unwrap();
        let raw = run_git_diff(&Source::Staged, &sides, dir.path()).unwrap();
        assert!(
            raw.lines().any(|l| l == " "),
            "blank context line must survive as a single space:\n{raw}"
        );
    }

    /// `diff.relative` rewrites paths relative to the cwd; the overlay reads
    /// files by repo-root path.
    #[test]
    fn run_git_diff_keeps_repo_relative_paths() {
        let dir = setup_test_repo();
        git(dir.path(), &["config", "diff.relative", "true"]);
        stage_goodbye_change(dir.path());
        let src = dir.path().join("src");
        let sides = resolve_sides(&Source::Staged, &src).unwrap();
        let raw = run_git_diff(&Source::Staged, &sides, &src).unwrap();
        assert!(
            raw.contains("diff --git a/src/main.rs b/src/main.rs"),
            "paths must stay repo-relative when git runs in a subdirectory:\n{raw}"
        );
    }

    /// A git failure used to parse as an empty patch and report "No changes.".
    #[test]
    fn bad_ref_is_an_error_not_no_changes() {
        let dir = setup_test_repo();
        let err = run_diff_in(
            dir.path(),
            Source::Rev("no-such-ref".to_string()),
            None,
            None,
            false,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(&err, DiffError::Git(GitError::UnknownRevision { revision }) if revision == "no-such-ref"),
            "error must name the revision: {err:?}"
        );
    }

    #[test]
    fn three_dot_range_compares_from_the_merge_base() {
        let dir = repo_with(&[(
            "src/a.rs",
            "fn alpha() {\n    1\n}\n\nfn beta() {\n    2\n}\n",
        )]);
        git(dir.path(), &["branch", "-q", "base"]);
        git(dir.path(), &["checkout", "-q", "-b", "feat"]);
        write_files(
            dir.path(),
            &[(
                "src/a.rs",
                "fn alpha() {\n    100\n}\n\nfn beta() {\n    2\n}\n\nfn gamma() {\n    3\n}\n",
            )],
        );
        commit_all(dir.path(), "feat");
        git(dir.path(), &["checkout", "-q", "base"]);
        write_files(dir.path(), &[("other.txt", "other\n")]);
        commit_all(dir.path(), "base moves on");

        let out = diff_at(dir.path(), Source::Rev("base...feat".into()), None).unwrap();
        assert!(out.contains("[~]") && out.contains("alpha"), "{out}");
        assert!(out.contains("[+]") && out.contains("gamma"), "{out}");
        assert!(
            !out.contains("other.txt"),
            "three dots start at the merge base:\n{out}"
        );
    }

    #[test]
    fn repo_without_commits_diffs_against_nothing() {
        let dir = repo();
        write_files(dir.path(), &[("fresh.rs", "fn fresh() {\n    1\n}\n")]);
        git(dir.path(), &["add", "fresh.rs"]);
        for source in [Source::Uncommitted, Source::Staged] {
            let out = diff_at(dir.path(), source, None).unwrap();
            assert!(out.contains("[+]") && out.contains("fresh"), "{out}");
        }
    }

    /// `X^!` is the change `X` made, and `X^-1` the same: git reads both as
    /// the range from `X`'s first parent to `X`. Read as one revision
    /// compared with the working tree, no symbol could be matched.
    #[test]
    fn parent_shorthands_name_the_commit_s_own_change() {
        let dir = repo_with(&[("src/a.rs", "fn alpha() {\n    1\n}\n")]);
        write_files(dir.path(), &[("src/a.rs", "fn alpha() {\n    2\n}\n")]);
        commit_all(dir.path(), "second");
        // A later, uncommitted edit must not leak into the commit's diff.
        write_files(dir.path(), &[("src/a.rs", "fn alpha() {\n    3\n}\n")]);
        let range = diff_at(dir.path(), last_commit(), None).unwrap();
        assert!(range.contains("[~]      alpha"), "{range}");
        for spec in ["HEAD^!", "HEAD^-1", "HEAD^-"] {
            let source = from_of(ask(Some(spec), None, None, None, None));
            let out = diff_at(dir.path(), source, None).unwrap();
            assert!(out.contains("[~]      alpha"), "{spec}:\n{out}");
            assert!(out.contains("1 file"), "{spec}:\n{out}");
        }
        // `X^@` names every parent of X, which compares nothing with nothing
        // the way a two-sided diff does.
        let err = ask(Some("HEAD^@"), None, None, None, None).unwrap_err();
        assert!(
            matches!(&err, DiffError::EveryParent { commit } if commit == "HEAD"),
            "{err}"
        );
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
}
