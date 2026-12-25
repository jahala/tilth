//! Why a diff has no answer, and why a file in one has no symbols.

use std::io;
use std::path::PathBuf;

use thiserror::Error;
use tilth_core::program::{shown, source};

use crate::error::Error;
use crate::exit::Exit;
use crate::git::GitError;
use crate::scope::ScopeError;

/// Why a diff has no answer. A `scope` is its path as the caller wrote it.
#[derive(Debug, Error)]
pub enum DiffError {
    /// `argument` holds a revision or range that git would read as an option.
    #[error(
        "{argument} must not start with '-': name a revision or range such as \
         HEAD~1 or main..feature"
    )]
    OptionLike { argument: &'static str },
    #[error("both --a and --b must be provided together")]
    HalfAPair,
    /// `given` are arguments that each name what to diff.
    #[error("{} cannot be combined: each names what to diff", given.join(" and "))]
    TwoSources { given: Vec<&'static str> },
    /// `<commit>^@`, which names no second side to compare.
    #[error(
        "'{commit}^@' names every parent of a commit; use {commit}^! to see what the commit changed"
    )]
    EveryParent { commit: String },
    #[error(
        "{} names no file: a unified diff has a `--- ` and a `+++ ` line before each file's hunks",
        shown::path(patch)
    )]
    NoFileInPatch { patch: PathBuf },
    /// Git found no repository for the scope.
    #[error("scope '{scope}': {source}")]
    ScopeOutsideGit { scope: String, source: GitError },
    /// The scope is not on disk, and nothing around it is in a repository.
    #[error(transparent)]
    Scope(ScopeError),
    /// The scope is the end of more than one changed path.
    #[error(
        "'{scope}' matches {} changed files: {}. Give the path from the repository root.",
        matches.len(),
        listed(matches)
    )]
    AmbiguousScope {
        scope: String,
        matches: Vec<PathBuf>,
    },
    /// The scope is absolute, and the diff has no repository to place it in.
    #[error(
        "'{scope}' is an absolute path, and a patch or file-pair diff has no repository \
         to place it in. Give the path as the diff names it."
    )]
    UnplacedScope { scope: String },
    /// The scope names no changed file, and nothing on disk.
    #[error("'{scope}' not found in diff")]
    NotInDiff { scope: String },
    /// `scope:function`, where the scope is a directory.
    #[error(
        "'{scope}' is a directory; `{function}` needs a file scope such as path/to/file.rs:{function}"
    )]
    FunctionInDirectory { scope: String, function: String },
    #[error(transparent)]
    Git(#[from] GitError),
    /// A side of a file pair, or a patch file, cannot be read.
    #[error(transparent)]
    UnreadFile(#[from] Error),
}

impl DiffError {
    #[must_use]
    pub fn exit(&self) -> Exit {
        match self {
            Self::NotInDiff { .. } => Exit::Missing,
            Self::OptionLike { .. }
            | Self::HalfAPair
            | Self::TwoSources { .. }
            | Self::EveryParent { .. }
            | Self::NoFileInPatch { .. }
            | Self::AmbiguousScope { .. }
            | Self::UnplacedScope { .. }
            | Self::FunctionInDirectory { .. } => Exit::Refused,
            Self::ScopeOutsideGit { source, .. } | Self::Git(source) => source.exit(),
            Self::Scope(e) => e.exit(),
            Self::UnreadFile(e) => e.exit(),
        }
    }
}

/// Why a file of a diff shows no symbols.
#[derive(Debug, Error)]
pub(crate) enum Unread {
    #[error(transparent)]
    Git(#[from] GitError),
    #[error("cannot read {}: {source}", shown::path(path))]
    Io { path: PathBuf, source: io::Error },
    /// Git compares the file as text, as an attribute can tell it to.
    #[error("{} is binary", shown::path(path))]
    Binary { path: PathBuf },
    /// The patch of a file pair names the file outside its side, `root`.
    #[error(
        "cannot read {}: the patch names it outside {}",
        shown::path(path),
        shown::path(root)
    )]
    Outside { path: PathBuf, root: PathBuf },
    /// A patch holds the lines around each change alone.
    #[error("a patch does not hold the whole file")]
    InPatchAlone,
    #[error("larger than the {} read limit", source::max_file_size_label())]
    TooLarge,
}

fn listed(paths: &[PathBuf]) -> String {
    let shown: Vec<String> = paths.iter().map(|p| shown::path(p).to_string()).collect();
    shown.join(", ")
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::fs;
    use std::path::Path;
    use std::time::SystemTime;

    use super::*;
    use crate::diff::{Ask, Request, diff};
    use crate::git::tests::{git, git_stderr, repo};

    /// What a door is given, by the name of the argument.
    #[derive(Clone, Copy, Default)]
    struct Given<'a> {
        source: Option<&'a str>,
        a: Option<&'a Path>,
        b: Option<&'a Path>,
        patch: Option<&'a Path>,
        log: Option<&'a str>,
        scope: Option<&'a str>,
    }

    /// How the diff `given` asks for, in the checkout at `base`, fails.
    fn failure(base: &Path, given: Given) -> DiffError {
        let Given {
            source,
            a,
            b,
            patch,
            log,
            scope,
        } = given;
        let now = SystemTime::UNIX_EPOCH;
        Ask::new(source, a, b, patch, log, scope, None, None, 0, now)
            .and_then(|ask| {
                diff(&Request {
                    base: base.to_path_buf(),
                    budget: None,
                    ask,
                })
            })
            .unwrap_err()
    }

    /// A repository where `a/mod.rs` and `b/mod.rs` changed, with a file
    /// that is no patch.
    fn changed_repo() -> tempfile::TempDir {
        let repo = repo();
        let write = |text: &str| {
            for dir in ["a", "b"] {
                fs::create_dir_all(repo.path().join(dir)).unwrap();
                fs::write(repo.path().join(dir).join("mod.rs"), text).unwrap();
            }
        };
        write("fn f() {}\n");
        fs::write(repo.path().join("notes.txt"), "no patch\n").unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-qm", "base"]);
        write("fn f() { g() }\n");
        repo
    }

    #[test]
    fn a_question_no_diff_can_answer_says_what_to_ask() {
        let repo = changed_repo();
        let notes = repo.path().join("notes.txt");
        let given = Given::default;
        let rows = [
            (
                Given {
                    log: Some("--output=x"),
                    ..given()
                },
                "log must not start with '-': name a revision or range such as HEAD~1 or \
                 main..feature"
                    .to_owned(),
            ),
            (
                Given {
                    b: Some(&notes),
                    ..given()
                },
                "both --a and --b must be provided together".to_owned(),
            ),
            (
                Given {
                    source: Some("HEAD^@"),
                    ..given()
                },
                "'HEAD^@' names every parent of a commit; use HEAD^! to see what the commit \
                 changed"
                    .to_owned(),
            ),
            (
                Given {
                    patch: Some(&notes),
                    ..given()
                },
                format!(
                    "{} names no file: a unified diff has a `--- ` and a `+++ ` line before each \
                     file's hunks",
                    shown::path(&notes)
                ),
            ),
            (
                Given {
                    scope: Some("mod.rs"),
                    ..given()
                },
                "'mod.rs' matches 2 changed files: a/mod.rs, b/mod.rs. Give the path from the \
                 repository root."
                    .to_owned(),
            ),
            (
                Given {
                    scope: Some("none.rs"),
                    ..given()
                },
                "'none.rs' not found in diff".to_owned(),
            ),
            (
                Given {
                    scope: Some("a:f"),
                    ..given()
                },
                "'a' is a directory; `f` needs a file scope such as path/to/file.rs:f".to_owned(),
            ),
        ];
        for (given, words) in rows {
            let error = failure(repo.path(), given);
            assert_eq!(error.to_string(), words);
            assert!(error.source().is_none(), "{error:?}");
        }
    }

    #[test]
    fn an_absolute_scope_has_no_place_in_a_patch() {
        let repo = changed_repo();
        let patch = repo.path().join("change.patch");
        fs::write(&patch, git(repo.path(), &["diff"]) + "\n").unwrap();
        let scope = repo.path().join("a");
        let scope = scope.to_str().unwrap();
        let given = Given {
            patch: Some(&patch),
            scope: Some(scope),
            ..Given::default()
        };
        assert_eq!(
            failure(repo.path(), given).to_string(),
            format!(
                "'{scope}' is an absolute path, and a patch or file-pair diff has no repository \
                 to place it in. Give the path as the diff names it."
            )
        );
    }

    /// What git, a read or the system said stays whole: its words, its kind
    /// and, where there is one, the error under it.
    #[test]
    fn a_failure_below_a_diff_is_passed_on_whole() {
        let repo = changed_repo();
        let outside = tempfile::tempdir().unwrap();
        let said = git_stderr(outside.path(), &["rev-parse", "--show-toplevel"]);

        let error = failure(outside.path(), Given::default());
        assert!(
            matches!(&error, DiffError::Git(GitError::NotARepository { stderr }) if *stderr == said),
            "{error:?}"
        );
        assert_eq!(error.to_string(), format!("git rev-parse failed: {said}"));

        let scope = outside.path().to_str().unwrap();
        let given = Given {
            scope: Some(scope),
            ..Given::default()
        };
        let error = failure(repo.path(), given);
        let words = format!("git rev-parse failed: {said}");
        assert_eq!(error.to_string(), format!("scope '{scope}': {words}"));
        assert_eq!(error.source().map(ToString::to_string), Some(words));

        let gone = repo.path().join("gone.rs");
        let pair = Given {
            a: Some(&gone),
            b: Some(&gone),
            ..Given::default()
        };
        let patch = Given {
            patch: Some(&gone),
            ..Given::default()
        };
        for given in [pair, patch] {
            let error = failure(repo.path(), given);
            assert!(
                matches!(&error, DiffError::UnreadFile(Error::NotFound { path, .. }) if *path == gone),
                "{error:?}"
            );
            let words = format!("not found: {}", shown::path(&gone));
            assert_eq!(error.to_string(), words);
        }
    }
}
