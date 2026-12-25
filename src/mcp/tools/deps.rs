//! `tilth_deps`'s door: reads a call's arguments, and hands them on as a
//! request to `deps`.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use tilth_core::{BloomFilterCache, WalkConfig};

use super::args::Args;
use crate::deps;
use crate::scope::{self, ServerRoot};

/// What a `tilth_deps` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    path: &'a Path,
    scope: Option<&'a str>,
    root: Option<&'a Path>,
    budget: Option<u64>,
    full: bool,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            path: args
                .string("path")?
                .map(Path::new)
                .ok_or("missing required parameter: path")?,
            scope: args.string("scope")?,
            root: args.root()?,
            budget: args.whole_number("budget", 1)?,
            full: args.boolean("full")?.unwrap_or(false),
        })
    }
}

pub(in crate::mcp) fn tool_deps(
    args: &Value,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig,
    server_root: Option<&ServerRoot>,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?;
    let path = super::resolve_read_path(request.path, request.root)?;
    let (scope, fallback) =
        scope::mcp(request.scope, request.root, server_root, walk).map_err(|e| e.to_string())?;
    let scope = scope
        .into_dir(
            Path::new(request.scope.unwrap_or_default()),
            "tilth_deps analyzes the file named by path, and scope is the directory it looks \
         for that file's dependents in",
        )
        .map_err(|e| e.to_string())?;

    deps::deps(
        &deps::Request {
            path,
            scope,
            fallback,
            full: request.full,
            budget: request.budget,
        },
        bloom,
        walk,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn bloom() -> Arc<BloomFilterCache> {
        Arc::new(BloomFilterCache::new())
    }

    #[test]
    fn relative_path_no_root_errors() {
        // WHY: tilth_deps resolves its `path` arg through resolve_read_path. A
        // relative path with no absolute root silently resolved against the
        // frozen server cwd before this spec. The `?` on the path resolution must
        // propagate the refusal, naming the path and the root escape hatch.
        let args = serde_json::json!({ "path": "src/foo.rs" });
        let err = tool_deps(&args, &bloom(), WalkConfig::default(), None).unwrap_err();
        assert!(
            err.contains("src/foo.rs") && err.contains("root"),
            "relative deps path without root must refuse: {err}"
        );
    }

    #[test]
    fn absolute_path_omitted_scope_no_root_defaults_to_the_server_root() {
        // WHY: the require-root discipline fires ONLY when a caller EXPLICITLY
        // passes a relative path/scope without an absolute root. `scope` is
        // never required by tilth_deps — an absolute `path` with an omitted
        // `scope` must resolve scope to the server's root, not refuse. That is
        // the default flow of path-only tilth_deps calls.
        let tmp = tempfile::tempdir().unwrap();
        let abs = tmp.path().join("foo.rs");
        std::fs::write(&abs, "fn foo() {}\n").unwrap();
        let args = serde_json::json!({ "path": abs.to_str().unwrap() });
        let out = tool_deps(
            &args,
            &bloom(),
            WalkConfig::default(),
            Some(&ServerRoot::named(tmp.path())),
        )
        .expect("absolute path + omitted scope must default to the server root, not refuse");
        assert!(
            !out.contains("cannot be resolved"),
            "unexpected refusal: {out}"
        );
    }

    #[test]
    fn absolute_path_explicit_relative_scope_no_root_errors() {
        // An EXPLICITLY passed relative `scope` with no absolute root is
        // unresolvable (the server cannot see the caller's shell cwd) — this
        // must still refuse, even though `path` is absolute.
        let tmp = tempfile::tempdir().unwrap();
        let abs = tmp.path().join("foo.rs");
        std::fs::write(&abs, "fn foo() {}\n").unwrap();
        let args = serde_json::json!({
            "path": abs.to_str().unwrap(),
            "scope": "some/relative/dir",
        });
        let err = tool_deps(&args, &bloom(), WalkConfig::default(), None).unwrap_err();
        assert!(
            err.contains("relative scope") && err.contains("root"),
            "explicit relative scope without root must refuse: {err}"
        );
    }

    /// The output counts the dependents past the cap, and `full` lists
    /// them, as the CLI's `--full` does; the tool had no way to.
    #[test]
    fn full_lists_the_dependents_past_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("lib.rs");
        std::fs::write(&target, "pub fn shared_helper() {}\n").unwrap();
        for i in 0..7 {
            let user = format!("fn user{i}() {{ shared_helper(); }}\n");
            std::fs::write(tmp.path().join(format!("user{i}.rs")), user).unwrap();
        }
        let rows = |out: &str| out.lines().filter(|l| l.starts_with("user")).count();
        let args =
            |full: bool| serde_json::json!({ "path": target.to_str().unwrap(), "full": full });
        let capped = tool_deps(
            &args(false),
            &bloom(),
            WalkConfig::default(),
            Some(&ServerRoot::named(tmp.path())),
        )
        .unwrap();
        assert_eq!(rows(&capped), 5, "{capped}");
        assert!(capped.contains("... and 2 more by name only"), "{capped}");
        let full = tool_deps(
            &args(true),
            &bloom(),
            WalkConfig::default(),
            Some(&ServerRoot::named(tmp.path())),
        )
        .unwrap();
        assert_eq!(rows(&full), 7, "{full}");
        assert!(!full.contains("more by name only"), "{full}");
    }

    /// #422: one dependent with 3,000 calling functions answered with
    /// ~56,000 tokens. With `full` and no `budget` it fits the default cap,
    /// keeps whole rows, lists the rows that fit and says what it left out.
    #[test]
    fn deps_without_budget_fits_the_default_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("lib.rs");
        std::fs::write(&target, "pub fn shared_helper() {}\n").unwrap();
        let mut user = String::new();
        for i in 0..3000 {
            let _ = writeln!(user, "fn user_function_number_{i}() {{ shared_helper(); }}");
        }
        std::fs::write(tmp.path().join("user.rs"), user).unwrap();
        let args = serde_json::json!({ "path": target.to_str().unwrap(), "full": true });
        let capped = tool_deps(
            &args,
            &bloom(),
            WalkConfig::default(),
            Some(&ServerRoot::named(tmp.path())),
        )
        .unwrap();
        // The answer as the CLI asks for it.
        let cli = |budget| {
            let request = deps::Request {
                path: target.clone(),
                scope: tmp.path().to_path_buf(),
                fallback: None,
                full: true,
                budget,
            };
            deps::deps(&request, &bloom(), WalkConfig::default()).unwrap()
        };
        assert_eq!(cli(None), capped, "both doors have one default");
        let full = cli(Some(u64::MAX));
        // Both end in a `[~N tokens]` line whose count differs.
        let body = |out: &str| out.rsplit_once("\n\n[~").unwrap().0.to_string();
        assert!(crate::fit::fits(&capped, crate::fit::DEFAULT_BUDGET));
        super::super::assert_fitted(&body(&capped), &body(&full));
        assert!(capped.contains("\nuser.rs:2 "), "{capped:.400}");
    }

    /// #195: a file passed as `scope` used to fall back to the whole root.
    /// `tilth_deps` takes the file as `path`, and its scope bounds where
    /// dependents are looked for, so a file there is still refused (#515),
    /// with what scope is for in this tool.
    #[test]
    fn file_scope_with_root_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        let abs = tmp.path().join("src/foo.rs");
        std::fs::write(&abs, "pub fn foo() {}\n").unwrap();
        let args = serde_json::json!({
            "path": abs.to_str().unwrap(),
            "scope": "src/foo.rs",
            "root": tmp.path().to_str().unwrap(),
        });
        let err = tool_deps(&args, &bloom(), WalkConfig::default(), None)
            .expect_err("a file scope must be refused, not widened to root");
        assert_eq!(
            err,
            "scope \"src/foo.rs\" is a file: tilth_deps analyzes the file named by path, and \
             scope is the directory it looks for that file's dependents in. Set scope to its \
             directory (\"src\") instead."
        );
    }
}
