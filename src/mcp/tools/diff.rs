use std::path::Path;
use std::time::SystemTime;

use serde_json::Value;
use tilth_core::WalkConfig;
use tilth_core::program::shown;

use crate::diff::{self, Ask, Source};

use super::args::Args;
use crate::scope::{ScopeError, ServerRoot, anchor_path, default_dir};

/// What a `tilth_diff` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    source: Option<&'a str>,
    scope: Option<&'a str>,
    a: Option<&'a str>,
    b: Option<&'a str>,
    patch: Option<&'a str>,
    log: Option<&'a str>,
    search: Option<&'a str>,
    blast: bool,
    expand: usize,
    budget: u64,
    root: Option<&'a Path>,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            source: args.string("source")?,
            scope: args.string("scope")?,
            a: args.string("a")?,
            b: args.string("b")?,
            patch: args.string("patch")?,
            log: args.string("log")?,
            search: args.string("search")?,
            blast: args.boolean("blast")?.unwrap_or(false),
            expand: args
                .whole_number("expand", 0)?
                .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX)),
            budget: args
                .whole_number("budget", 1)?
                .unwrap_or(crate::fit::DEFAULT_BUDGET),
            root: args.string("root")?.map(Path::new),
        })
    }
}

/// `now` is the clock as the call arrived: a log's ages count to it.
pub(in crate::mcp) fn tool_diff(
    args: &Value,
    walk: WalkConfig,
    server_root: Option<&ServerRoot>,
    now: SystemTime,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?;
    // `root` selects WHERE the diff happens: git-based sources run in it and
    // relative file, patch and scope args anchor under it. Falling back to
    // the server's root when there is no such folder would silently diff the
    // wrong checkout, so it fails closed instead.
    let root = request.root.filter(|root| root.is_absolute());
    if let Some(root) = root.filter(|root| !root.is_dir()) {
        return Err(format!(
            "root \"{}\" is not a valid directory. Set \"root\" to an absolute checkout \
             directory.",
            shown::path(root)
        ));
    }

    let mut ask = Ask::new(
        request.source,
        request.a.map(Path::new),
        request.b.map(Path::new),
        request.patch.map(Path::new),
        request.log,
        request.scope,
        request.search,
        request.blast.then_some(walk),
        request.expand,
        now,
    )
    .map_err(|e| e.to_string())?;
    anchor(&mut ask, request.root).map_err(|e| e.to_string())?;
    let base = match (root, server_root) {
        (Some(root), _) => Ok(root),
        (None, Some(server_root)) if names_its_folder(&ask) => Ok(server_root.dir()),
        (None, server_root) => default_dir(server_root),
    }
    .map_err(|e| e.to_string())?;
    diff::diff(&diff::Request {
        base: base.to_path_buf(),
        budget: Some(request.budget),
        ask,
    })
    .map_err(|e| e.to_string())
}

/// Whether `ask`, its files placed, says itself where to look, so that the
/// folder it starts from is not looked through. A file pair or a patch does,
/// but for the callers a blast looks for; other changes do by an absolute
/// scope.
fn names_its_folder(ask: &Ask) -> bool {
    match ask {
        Ask::Changes {
            from: Source::Files(..) | Source::Patch(_),
            blast,
            ..
        } => blast.is_none(),
        Ask::Changes { scope, .. } | Ask::Log { scope, .. } => scope
            .as_deref()
            .is_some_and(|scope| Path::new(scope).is_absolute()),
    }
}

/// Place the files `ask` names under the call's `root`. A scope of a git diff
/// or a log is read against that folder later, and stays as given for the
/// answer to name; here it is refused where no folder places it. The scope of
/// a file pair or a patch names a path the diff holds, wherever that is.
fn anchor(ask: &mut Ask, root: Option<&Path>) -> Result<(), ScopeError> {
    match ask {
        Ask::Changes {
            from: Source::Files(a, b),
            ..
        } => {
            *a = anchor_path(a, root, "a")?;
            *b = anchor_path(b, root, "b")?;
        }
        Ask::Changes {
            from: Source::Patch(patch),
            ..
        } => *patch = anchor_path(patch, root, "patch")?,
        Ask::Changes { scope, .. } | Ask::Log { scope, .. } => {
            if let Some(scope) = scope {
                anchor_path(Path::new(scope), root, "scope")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use super::*;
    use crate::git::tests::{git, repo};
    use std::fmt::Write as _;
    use std::path::Path;

    /// A git repo whose working tree carries one uncommitted change: an added
    /// function named `marker`. The marker makes diff output attributable to
    /// exactly one repo in tests that involve two checkouts.
    fn repo_with_uncommitted_fn(marker: &str) -> tempfile::TempDir {
        let dir = repo();
        let p = dir.path();
        std::fs::write(p.join("f.rs"), "fn base() {}\n").unwrap();
        git(p, &["add", "-A"]);
        git(p, &["commit", "-m", "initial"]);
        std::fs::write(
            p.join("f.rs"),
            format!("fn base() {{}}\n\nfn {marker}() {{}}\n"),
        )
        .unwrap();
        dir
    }

    /// Call `tool_diff` on a server whose root is `server_root`.
    fn run_tool_diff_in(server_root: &Path, args: &serde_json::Value) -> Result<String, String> {
        tool_diff(
            args,
            WalkConfig::default(),
            Some(&ServerRoot::named(server_root)),
            SystemTime::UNIX_EPOCH,
        )
    }

    #[test]
    fn tool_diff_root_selects_caller_worktree_not_server_root() {
        // The server's root is fixed at startup (repo A here); a caller
        // working in a different checkout passes `root` (repo B). The diff must
        // come from B — silently diffing A instead returns a wrong delta (or a
        // false "No changes.") that reads as positive evidence about the
        // caller's worktree. This is the worktree hazard of issue #201.
        let repo_a = repo_with_uncommitted_fn("change_x_marker");
        let repo_b = repo_with_uncommitted_fn("change_y_marker");

        let args = serde_json::json!({
            "source": "uncommitted",
            "root": repo_b.path().to_str().unwrap(),
        });
        let result = run_tool_diff_in(repo_a.path(), &args).unwrap();
        assert!(
            result.contains("change_y_marker"),
            "diff must show repo B's (root) change, got:\n{result}"
        );
        assert!(
            !result.contains("change_x_marker"),
            "diff must not leak repo A's (server root) change, got:\n{result}"
        );
    }

    #[test]
    fn tool_diff_absent_root_diffs_the_server_root() {
        // Absent `root` keeps the default flow: the diff runs in the server's
        // root. The require-root discipline fires only on explicit args,
        // never on omitted ones.
        let repo_a = repo_with_uncommitted_fn("change_x_marker");
        let args = serde_json::json!({ "source": "uncommitted" });
        let result = run_tool_diff_in(repo_a.path(), &args).unwrap();
        assert!(
            result.contains("change_x_marker"),
            "absent root must diff the server root, got:\n{result}"
        );
    }

    /// With no root anywhere, there is no checkout to diff, and the result
    /// says so.
    #[test]
    fn tool_diff_without_any_root_is_refused() {
        let args = serde_json::json!({ "source": "uncommitted" });
        let err =
            tool_diff(&args, WalkConfig::default(), None, SystemTime::UNIX_EPOCH).unwrap_err();
        assert_eq!(err, crate::scope::ScopeError::NoServerRoot.to_string());
    }

    #[test]
    fn tool_diff_relative_file_pair_without_root_refused() {
        // A relative `a`/`b` without an absolute root used to resolve silently
        // against the server's working directory, the wrong-checkout hazard.
        // The standard refusal (anchor_path) applies, naming the arg and the
        // escape hatch.
        let args = serde_json::json!({ "a": "rel/a.rs", "b": "rel/b.rs" });
        let err =
            tool_diff(&args, WalkConfig::default(), None, SystemTime::UNIX_EPOCH).unwrap_err();
        assert!(
            err.contains("relative a") && err.contains("root"),
            "refusal must name the arg and the root escape hatch: {err}"
        );
    }

    /// A relative `root` places nothing, as in every tool that only reads: a
    /// call that needs no placing starts from the server's root, and one that
    /// does is refused.
    #[test]
    fn tool_diff_relative_root_places_nothing() {
        let repo = repo_with_uncommitted_fn("marker");
        let run = |args: &Value| run_tool_diff_in(repo.path(), args);
        let out = run(&serde_json::json!({ "root": "some/checkout" })).unwrap();
        assert!(out.contains("marker"), "{out}");
        let err = run(&serde_json::json!({ "root": "some/checkout", "scope": "f.rs" }));
        let err = err.unwrap_err();
        assert!(
            err.contains("\"root\" is itself relative (\"some/checkout\")"),
            "{err}"
        );
    }

    /// A relative scope is placed by an absolute `root` or refused, as in
    /// every tool that only reads. With a patch or a file pair it names a path the diff
    /// holds, and no folder has to place it.
    #[test]
    fn tool_diff_relative_scope_without_root_is_refused() {
        let repo = repo_with_uncommitted_fn("marker");
        let file = repo.path().join("f.rs");
        let patch = repo.path().join("p.patch");
        std::fs::write(
            &patch,
            "--- a/f.rs\n+++ b/f.rs\n@@ -1 +1 @@\n-fn base() {}\n+fn based() {}\n",
        )
        .unwrap();
        for (mut args, refused) in [
            (serde_json::json!({}), true),
            (serde_json::json!({ "source": "HEAD" }), true),
            (serde_json::json!({ "log": "HEAD" }), true),
            (serde_json::json!({ "patch": patch }), false),
            (serde_json::json!({ "a": file, "b": file }), false),
        ] {
            args["scope"] = "f.rs".into();
            let told = run_tool_diff_in(repo.path(), &args)
                .is_err_and(|e| e.starts_with("relative scope \"f.rs\" cannot be resolved"));
            assert_eq!(told, refused, "{args}");
            args["root"] = repo.path().to_str().unwrap().into();
            let placed = run_tool_diff_in(repo.path(), &args);
            assert!(placed.is_ok(), "{args}: {placed:?}");
        }
    }

    /// `source` and `log` name a revision or range. A value that starts with
    /// `-` would reach git as an option instead: `--output=<path>` makes
    /// `git diff` or `git log` overwrite any file the server can write, from a
    /// tool that is meant to be read-only. Both are refused, and the target
    /// file is untouched.
    #[test]
    fn tool_diff_refuses_option_shaped_source_and_log() {
        let repo = repo_with_uncommitted_fn("marker");
        let outside = tempfile::tempdir().expect("failed to create tempdir");
        let victim = outside.path().join("victim.txt");
        for key in ["source", "log"] {
            std::fs::write(&victim, "keep me\n").unwrap();
            let args = serde_json::json!({
                key: format!("--output={}", victim.display()),
                "root": repo.path().to_str().unwrap(),
            });
            let err = tool_diff(&args, WalkConfig::default(), None, SystemTime::UNIX_EPOCH)
                .expect_err("an option-shaped value must be refused");
            assert!(
                err.contains(key) && err.contains("must not start with '-'"),
                "refusal must name the argument and the rule: {err}"
            );
            assert_eq!(
                std::fs::read_to_string(&victim).unwrap(),
                "keep me\n",
                "{key}: git must never run with the injected option"
            );
        }
    }

    /// #422: a file-pair diff of two 3,000-function files answered with
    /// ~80,000 tokens. With no `budget` it fits the default cap, keeps whole
    /// lines, names the file and says what it left out.
    #[test]
    fn tool_diff_without_budget_fits_the_default_cap() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.rs"), dir.path().join("b.rs"));
        let fns = |sig: &str, body: &str| {
            let mut src = String::new();
            for i in 0..3000 {
                let _ = writeln!(src, "pub fn func_{i}({sig}) -> u32 {{ {body} + {i} }}");
            }
            src
        };
        std::fs::write(&a, fns("x: u32", "x")).unwrap();
        std::fs::write(&b, fns("x: u32, y: u32", "x + y")).unwrap();
        let args = serde_json::json!({ "a": a.to_str().unwrap(), "b": b.to_str().unwrap() });
        let capped = tool_diff(
            &args,
            WalkConfig::default(),
            Some(&ServerRoot::named(dir.path())),
            SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        let full = diff::diff(&diff::Request {
            base: dir.path().to_path_buf(),
            budget: None,
            ask: Ask::Changes {
                from: Source::Files(a, b.clone()),
                scope: None,
                search: None,
                blast: None,
                expand: 0,
            },
        })
        .unwrap();
        super::super::assert_fitted(&capped, &full);
        let heading = format!("## {} (+3000/−3000, 3000 symbols)", shown::path(&b));
        assert!(capped.lines().any(|l| l == heading), "{capped:.400}");
    }

    #[test]
    fn tool_diff_missing_root_dir_refused() {
        // Fail closed: running git inside a nonexistent root would surface as
        // a cryptic spawn error (or fall back to the wrong checkout). Refuse
        // up front with the one-step recovery instead.
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("zzz");
        let missing = missing.to_str().unwrap();
        let args = serde_json::json!({
            "source": "uncommitted",
            "root": missing,
        });
        let err =
            tool_diff(&args, WalkConfig::default(), None, SystemTime::UNIX_EPOCH).unwrap_err();
        assert!(
            err.contains(&shown::path(missing).to_string())
                && err.contains("not a valid directory"),
            "refusal must name the bad root: {err}"
        );
    }
}
