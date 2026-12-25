//! A diff for each commit of a range.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use super::answer::{Answer, CommitSummary, Nothing};
use super::change::FileOverlay;
use super::error::DiffError;
use super::moves::cross_file_matching;
use super::overlay::patch_overlays;
use super::scope::{Hit, ScopeSpec, checkout};
use super::sides::{Source, resolve_sides, run_git_diff};
use crate::git::{self, Git};

/// Log mode pipeline: run per-commit diffs into commit summaries, each
/// commit's age counted to `now`.
pub(super) fn log(
    range: &str,
    base: &Path,
    scope: Option<&str>,
    now: SystemTime,
) -> Result<Answer, DiffError> {
    let (_, top) = checkout(base, scope)?;
    let repo = top.as_path();
    let scope = scope.map(|s| ScopeSpec::new(s, base, Some(repo)));
    let scope = scope.as_ref();
    // A directory known before any commit is read is refused once, here,
    // whether or not the range touched it.
    if let Some(spec) = scope
        && (spec.is_dir || spec.is_dir_on_disk)
    {
        spec.refuse_function()?;
    }

    // Fields end in NUL so a subject may hold any other character; the
    // subject comes last because only it may be empty or hold spaces.
    let stdout = Git::new(repo, "log")
        .args(&["--format=%H%x00%P%x00%at%x00%an%x00%s"])
        .range(range)
        .run()?;
    let commits: Vec<Commit> = stdout.lines().filter_map(Commit::of).collect();
    let empty = git::empty_tree(repo)?;
    // Each commit is read on its own. All are read before the first error is
    // looked for, so a range fails with the same one each time.
    let changed: Vec<Result<Changed, DiffError>> = commits
        .par_iter()
        .map(|commit| commit.changed(&empty, repo, scope))
        .collect();
    let changed = changed.into_iter().collect::<Result<Vec<_>, _>>()?;
    let is_named = changed.iter().any(|changed| changed.is_in_scope);
    let summaries: Vec<CommitSummary> = commits
        .iter()
        .zip(changed)
        .filter(|(_, changed)| scope.is_none() || !changed.overlays.is_empty())
        .map(|(commit, changed)| commit.summary(changed.overlays))
        .collect();

    if summaries.is_empty() {
        if let Some(spec) = scope.filter(|_| !is_named) {
            spec.without_a_hit()?;
        }
        return Ok(Answer::Nothing(Nothing::Commits));
    }

    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    Ok(Answer::Log {
        range: range.to_owned(),
        commits: summaries,
        now,
    })
}

/// A line of `git log`: one commit.
struct Commit<'a> {
    hash: &'a str,
    /// The first parent, and `None` for a root commit.
    parent: Option<&'a str>,
    timestamp: Option<i64>,
    author: &'a str,
    message: &'a str,
}

/// What a commit changed in the scope.
struct Changed {
    overlays: Vec<FileOverlay>,
    /// Whether the commit changed a file of the scope, though maybe not the
    /// function the scope names.
    is_in_scope: bool,
}

impl<'a> Commit<'a> {
    /// The commit of a `line` of five fields, each but the last ended by NUL.
    fn of(line: &'a str) -> Option<Self> {
        let mut fields = line.splitn(5, '\0');
        Some(Self {
            hash: fields.next()?,
            parent: fields.next()?.split_whitespace().next(),
            timestamp: fields.next()?.parse().ok(),
            author: fields.next()?,
            message: fields.next()?,
        })
    }

    /// What this commit changed since its first parent, or since the `empty`
    /// tree for a root commit.
    fn changed(
        &self,
        empty: &str,
        repo: &Path,
        scope: Option<&ScopeSpec>,
    ) -> Result<Changed, DiffError> {
        let parent = self.parent.unwrap_or(empty);
        let source = Source::Rev(format!("{parent}..{}", self.hash));
        let sides = resolve_sides(&source, repo)?;
        let raw = run_git_diff(&source, &sides, repo)?;
        let mut overlays = cross_file_matching(patch_overlays(&raw, &sides, repo));
        let Some(spec) = scope else {
            return Ok(Changed {
                overlays,
                is_in_scope: false,
            });
        };
        overlays.retain(|o| spec.hit(o).is_some());
        let is_in_scope = !overlays.is_empty();
        // `file:function` keeps the commits that changed the function, and
        // names only it in them. A directory that is gone from disk shows
        // only in the commits that touched it.
        if let Some(function) = &spec.function {
            if overlays.iter().any(|o| spec.hit(o) == Some(Hit::Under)) {
                spec.refuse_function()?;
            }
            for overlay in &mut overlays {
                overlay
                    .symbol_changes
                    .retain(|c| c.is_changed() && c.answers_to(function));
            }
            overlays.retain(|o| !o.symbol_changes.is_empty());
        }
        Ok(Changed {
            overlays,
            is_in_scope,
        })
    }

    fn summary(&self, overlays: Vec<FileOverlay>) -> CommitSummary {
        CommitSummary {
            hash: self.hash.to_owned(),
            timestamp: self.timestamp,
            message: self.message.to_owned(),
            author: self.author.to_owned(),
            overlays,
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use std::fs;

    use super::*;
    use crate::diff::tests::{commit_all, log_at, repo_with, setup_test_repo, write_files};
    use crate::git::tests::git;

    #[test]
    fn a_log_of_a_path_that_is_nowhere_is_refused() {
        let dir = setup_test_repo();
        let log = |scope| log_at(dir.path(), "HEAD", Some(scope));
        let err = log("none.rs").unwrap_err();
        assert!(matches!(err, DiffError::NotInDiff { .. }), "{err}");
        // Each of these is there, and no commit of the range changed it.
        write_files(dir.path(), &[("later.rs", "fn later() {}\n")]);
        for scope in ["later.rs", "src/main.rs:nowhere"] {
            assert_eq!(log(scope).unwrap(), "No commits found.", "{scope}");
        }
    }

    /// Git stores a commit whose date it cannot read, and gives none for it.
    #[test]
    fn a_commit_with_no_readable_date_has_no_age() {
        let dir = setup_test_repo();
        let dated = git(dir.path(), &["cat-file", "commit", "HEAD"]);
        let undated = dated.replace("+0000", "").replace("1767225600", "someday");
        write_files(dir.path(), &[("commit.txt", &format!("{undated}\n"))]);
        let hash = git(
            dir.path(),
            &[
                "hash-object",
                "--literally",
                "-t",
                "commit",
                "-w",
                "commit.txt",
            ],
        );
        let out = log_at(dir.path(), &hash, None).unwrap();
        assert!(out.contains("(date unknown, @tilth)"), "{out}");
    }

    #[test]
    fn test_log_mode() {
        let dir = setup_test_repo();
        let main_rs = dir.path().join("src/main.rs");

        // Make a second commit.
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("println!(\"hello\")", "println!(\"log test\")"),
        )
        .unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-m", "second commit"]);

        let result = log_at(dir.path(), "HEAD~1..HEAD", None).unwrap();
        assert!(
            result.contains("# Log:"),
            "expected log header in:\n{result}"
        );
        assert!(
            result.contains("second commit"),
            "expected commit message in:\n{result}"
        );
    }

    #[test]
    fn log_includes_the_root_commit() {
        let dir = repo_with(&[("src/a.rs", "fn alpha() {\n    1\n}\n")]);
        write_files(dir.path(), &[("src/a.rs", "fn alpha() {\n    2\n}\n")]);
        commit_all(dir.path(), "second");
        let out = log_at(dir.path(), "HEAD", None).unwrap();
        assert!(out.contains("2 commits"), "{out}");
        assert!(
            out.contains("\"base\"") && out.contains("[+] alpha"),
            "{out}"
        );
    }

    /// In log mode `file:function` keeps the commits that changed that
    /// function, and names only it.
    #[test]
    fn log_function_scope_keeps_commits_that_changed_the_function() {
        let dir = repo_with(&[(
            "src/a.rs",
            "fn alpha() {\n    1\n}\n\nfn beta() {\n    1\n}\n",
        )]);
        write_files(
            dir.path(),
            &[(
                "src/a.rs",
                "fn alpha() {\n    2\n}\n\nfn beta() {\n    1\n}\n",
            )],
        );
        commit_all(dir.path(), "touch alpha");
        write_files(
            dir.path(),
            &[(
                "src/a.rs",
                "fn alpha() {\n    2\n}\n\nfn beta() {\n    2\n}\n",
            )],
        );
        commit_all(dir.path(), "touch beta");
        let out = log_at(dir.path(), "HEAD~2..HEAD", Some("src/a.rs:beta")).unwrap();
        assert!(out.contains("1 commit,"), "{out}");
        assert!(
            out.contains("touch beta") && !out.contains("touch alpha"),
            "{out}"
        );
        assert!(out.contains("[~] beta") && !out.contains("alpha"), "{out}");
        let err = log_at(dir.path(), "HEAD~2..HEAD", Some("src/:beta")).unwrap_err();
        assert!(
            matches!(err, DiffError::FunctionInDirectory { .. }),
            "{err}"
        );
    }

    /// `dir:function` is refused in log mode whether or not a commit of the
    /// range touched the directory. Checked inside the commit loop, it was
    /// refused only then, and a range that never touched it logged nothing.
    #[test]
    fn log_refuses_a_function_in_a_directory_the_range_never_touched() {
        let dir = repo_with(&[
            ("src/a.rs", "fn alpha() {\n    1\n}\n"),
            ("lib/b.rs", "fn beta() {\n    1\n}\n"),
        ]);
        write_files(dir.path(), &[("src/a.rs", "fn alpha() {\n    2\n}\n")]);
        commit_all(dir.path(), "touch alpha");
        for scope in ["lib:beta", "lib/:beta"] {
            let err = log_at(dir.path(), "HEAD~1..HEAD", Some(scope)).unwrap_err();
            assert!(
                matches!(&err, DiffError::FunctionInDirectory { function, .. } if function == "beta"),
                "{scope}: {err}"
            );
        }
    }
}
