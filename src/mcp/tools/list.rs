//! `tilth_list` — directory tree with per-directory token-cost rollups.
//!
//! Resolves each glob against a walk of `scope`, collects `(path, byte_len)`
//! pairs, and renders them as a single tree rooted at scope.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tilth_core::search::walk::WalkConfig;

use super::args::{refusal, Args};
use super::{apply_budget, resolve_scope, walk_for_call};

/// What a `tilth_list` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    patterns: Vec<&'a str>,
    depth: Option<usize>,
    scope: Option<&'a str>,
    root: Option<&'a Path>,
    budget: Option<u64>,
    gitignore: Option<bool>,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            patterns: args
                .strings("patterns")?
                .ok_or("missing required parameter: patterns (array of globs)")?,
            depth: args
                .whole_number("depth", 1)?
                .map(|d| usize::try_from(d).unwrap_or(usize::MAX)),
            scope: args.string("scope")?,
            root: args.string("root")?.map(Path::new),
            budget: args.whole_number("budget", 1)?,
            gitignore: args.boolean("gitignore")?,
        })
    }
}

pub(in crate::mcp) fn tool_list(
    args: &Value,
    walk: WalkConfig,
    server_root: Option<&Path>,
) -> Result<String, String> {
    use globset::Glob;
    let request = Request::parse(&Args::new(args)?)?;
    let walk = walk_for_call(request.gitignore, walk);
    let (scope, scope_warning) = resolve_scope(
        request.scope,
        request.root,
        server_root,
        crate::FileScopeHint::Directory,
        walk,
    )?;
    if request.patterns.len() > 20 {
        return Err(format!(
            "patterns limited to 20 per call (got {})",
            request.patterns.len()
        ));
    }

    let matchers: Vec<_> = request
        .patterns
        .iter()
        .map(|p| {
            Glob::new(p).map(|g| g.compile_matcher()).map_err(|e| {
                format!(
                    "{}: {}",
                    refusal("patterns", "valid globs", &Value::from(*p)),
                    e.kind(),
                )
            })
        })
        .collect::<Result<_, _>>()?;

    // Walk the scope directory (shared junk-dir policy), bounding the walk itself
    // by `depth` (ignore's max_depth: root=0, direct children=1 — matches
    // rel.components().count() for a top-level file, so depth:1 keeps it),
    // and collect every file matching any pattern into one token-rolled-up tree.
    let mut builder = tilth_core::search::walk::base_walk_builder(&scope, walk);
    if let Some(d) = request.depth {
        builder.max_depth(Some(d));
    }
    let walker = builder.build();
    let mut entries: Vec<(PathBuf, u64)> = Vec::new();
    let mut extensions: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for entry in walker.filter_map(Result::ok) {
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let rel = path.strip_prefix(&scope).unwrap_or(path);
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            extensions.insert(ext.to_string());
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let matched = matchers.iter().any(|m| m.is_match(name) || m.is_match(rel));
        if matched {
            let bytes = entry.metadata().map_or(0, |m| m.len());
            entries.push((path.to_path_buf(), bytes));
        }
    }

    let tree = crate::mcp::tree::render_tree(&scope, &entries);
    let mut result = scope_warning.unwrap_or_default();
    result.push_str(&apply_budget(&tree, request.budget));
    if entries.is_empty() {
        if extensions.is_empty() {
            result.push_str("\nno matches\n");
        } else {
            const SHOWN: usize = 10;
            let _ = write!(
                result,
                "\nno matches; found extensions: {}\n",
                crate::format::capped_list(extensions.iter(), SHOWN)
            );
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a small scratch project with nested .rs and a .toml, returning the
    /// tempdir guard so the caller controls cleanup.
    fn scratch_project() -> tempfile::TempDir {
        let project = tempfile::tempdir().unwrap();
        let p = project.path();
        std::fs::write(p.join("Cargo.toml"), "[package]\nname = \"t\"").unwrap();
        std::fs::create_dir(p.join("src")).unwrap();
        std::fs::write(p.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(p.join("src/lib.rs"), "pub fn x() {}").unwrap();
        project
    }

    #[test]
    fn tool_list_renders_tree_with_dirs_files_and_rollups() {
        let project = scratch_project();
        let args = serde_json::json!({
            "patterns": ["*.rs"],
            "scope": project.path().to_str().unwrap(),
        });
        let out = tool_list(&args, WalkConfig::default(), None).expect("tool_list should succeed");
        // Tree groups the src/ directory and its two .rs leaves.
        assert!(out.contains("src/"), "expected src/ dir node: {out}");
        assert!(out.contains("main.rs"), "expected main.rs leaf: {out}");
        assert!(out.contains("lib.rs"), "expected lib.rs leaf: {out}");
        // *.rs must not pull in the Cargo.toml sibling.
        assert!(
            !out.contains("Cargo.toml"),
            "*.rs must not match Cargo.toml: {out}"
        );
        // Per-node token rollups are the whole point of the tree view.
        assert!(out.contains("tokens"), "expected token rollups: {out}");
    }

    #[test]
    fn tool_list_rejects_invalid_globs() {
        let project = scratch_project();
        for patterns in [serde_json::json!(["*.rs", "["]), serde_json::json!(["["])] {
            let args = serde_json::json!({
                "patterns": patterns,
                "scope": project.path().to_str().unwrap(),
            });
            let err = tool_list(&args, WalkConfig::default(), None)
                .expect_err("expected invalid glob error");
            assert!(
                err.starts_with("patterns must be valid globs, got \"[\": "),
                "unexpected error: {err}"
            );
            assert!(
                err.contains("unclosed character class"),
                "missing parser error: {err}"
            );
        }
    }

    /// An empty array is an argument not given (#350), so the required
    /// `patterns` is missing.
    #[test]
    fn tool_list_empty_patterns_errors() {
        let args = serde_json::json!({ "patterns": [], "scope": env!("CARGO_MANIFEST_DIR") });
        let err = tool_list(&args, WalkConfig::default(), None)
            .expect_err("expected empty-patterns error");
        assert_eq!(err, "missing required parameter: patterns (array of globs)");
    }

    #[test]
    fn tool_list_missing_patterns_errors() {
        let args = serde_json::json!({ "scope": env!("CARGO_MANIFEST_DIR") });
        let err = tool_list(&args, WalkConfig::default(), None)
            .expect_err("expected missing-patterns error");
        assert!(
            err.contains("missing required parameter"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn tool_list_patterns_capped_at_20() {
        let twenty_one: Vec<&str> = vec!["*.rs"; 21];
        let args =
            serde_json::json!({ "patterns": twenty_one, "scope": env!("CARGO_MANIFEST_DIR") });
        let err = tool_list(&args, WalkConfig::default(), None).expect_err("expected cap error");
        assert!(err.contains("limited to 20"), "unexpected error: {err}");
    }

    #[test]
    fn tool_list_depth_caps_nesting() {
        let project = scratch_project();
        // depth=1 keeps only top-level entries; src/*.rs is at depth 2 and drops.
        let args = serde_json::json!({
            "patterns": ["*.toml"],
            "depth": 1,
            "scope": project.path().to_str().unwrap(),
        });
        let out = tool_list(&args, WalkConfig::default(), None).expect("tool_list should succeed");
        assert!(out.contains("Cargo.toml"), "top-level toml kept: {out}");
    }

    #[test]
    fn tool_list_relative_scope_absolute_root_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a.rs"), "fn a() {}\n").unwrap();
        let args = serde_json::json!({
            "patterns": ["*.rs"],
            "scope": "sub",
            "root": tmp.path().to_str().unwrap(),
        });
        let out = tool_list(&args, WalkConfig::default(), None)
            .expect("relative scope + absolute root resolves");
        assert!(
            out.contains("a.rs"),
            "expected listing under anchored root: {out}"
        );
    }

    #[test]
    fn tool_list_explicit_relative_scope_no_root_errors() {
        let args = serde_json::json!({ "patterns": ["*.rs"], "scope": "some/relative/dir" });
        let err = tool_list(&args, WalkConfig::default(), None)
            .expect_err("explicit relative scope must refuse without root");
        assert!(
            err.contains("relative scope") && err.contains("root"),
            "explicit relative scope without root must refuse: {err}"
        );
    }

    /// #195: a file passed as `scope` used to fall back to the whole root.
    #[test]
    fn tool_list_file_scope_with_root_is_refused() {
        let project = scratch_project();
        let args = serde_json::json!({
            "patterns": ["*.rs"],
            "scope": "src/main.rs",
            "root": project.path().to_str().unwrap(),
        });
        let err = tool_list(&args, WalkConfig::default(), None)
            .expect_err("a file scope must be refused, not widened to root");
        assert!(
            err.contains("scope \"src/main.rs\" is a file")
                && err.contains("scope to its directory (\"src\")"),
            "refusal must name the file and its directory: {err}"
        );
        assert!(
            !err.contains("glob"),
            "tilth_list has no glob parameter to suggest: {err}"
        );
    }

    #[test]
    fn tool_list_budget_truncates_output() {
        let project = scratch_project();
        let args = serde_json::json!({
            "patterns": ["*.rs"],
            "scope": project.path().to_str().unwrap(),
            "budget": 1,
        });
        let out = tool_list(&args, WalkConfig::default(), None).expect("tool_list should succeed");
        assert!(
            out.contains("truncated ("),
            "expected truncation note: {out}"
        );
    }

    #[test]
    fn tool_list_no_match_hints_available_extensions() {
        let project = scratch_project();
        let args = serde_json::json!({
            "patterns": ["*.md"],
            "scope": project.path().to_str().unwrap(),
        });
        let out = tool_list(&args, WalkConfig::default(), None).expect("tool_list should succeed");
        assert!(
            out.contains("no matches; found extensions:") && out.contains("rs"),
            "expected no-match extension hint: {out}"
        );
    }

    /// A list that matched nothing named the first ten extensions in scope
    /// and said nothing of the rest (#330).
    #[test]
    fn tool_list_no_match_counts_the_extensions_it_leaves_out() {
        let names = |n: usize| (0..n).map(|i| format!("e{i:02}")).collect::<Vec<_>>();
        for (count, tail) in [(11, ", and 1 more"), (10, "")] {
            let project = tempfile::tempdir().unwrap();
            for ext in names(count) {
                std::fs::write(project.path().join(format!("a.{ext}")), "x\n").unwrap();
            }
            let args = serde_json::json!({
                "patterns": ["*.nomatch"],
                "scope": project.path().to_str().unwrap(),
            });
            let out =
                tool_list(&args, WalkConfig::default(), None).expect("tool_list should succeed");
            let shown = names(10).join(", ");
            assert!(
                out.ends_with(&format!("no matches; found extensions: {shown}{tail}\n")),
                "{out}"
            );
        }
    }
}
