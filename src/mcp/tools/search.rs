//! `tilth_search`'s door: reads a call's arguments, and hands them on as a
//! query to `search`.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use tilth_core::program::cache::OutlineCache;
use tilth_core::{BloomFilterCache, WalkConfig};

use super::args::Args;
use super::walk_for_call;
use crate::scope::{self, ServerRoot, anchor_path};
use crate::search::{self, Door, Kind, Query};

/// What a `tilth_search` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    query: &'a str,
    kind: Kind,
    scope: Option<&'a str>,
    root: Option<&'a Path>,
    glob: Option<&'a str>,
    context: Option<&'a Path>,
    expand: usize,
    full: bool,
    budget: u64,
    gitignore: Option<bool>,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            query: args
                .string("query")?
                .ok_or("missing required parameter: query")?,
            kind: args.one_of("kind", &Kind::NAMED)?.unwrap_or(Kind::Symbol),
            scope: args.string("scope")?,
            root: args.root()?,
            glob: args.string("glob")?,
            context: args.string("context")?.map(Path::new),
            expand: args
                .whole_number("expand", 0)?
                .map_or(2, |n| usize::try_from(n).unwrap_or(usize::MAX)),
            full: args.boolean("full")?.unwrap_or(false),
            budget: args
                .whole_number("budget", 1)?
                .unwrap_or(crate::fit::DEFAULT_BUDGET),
            gitignore: args.boolean("gitignore")?,
        })
    }
}

pub(in crate::mcp) fn tool_search(
    args: &Value,
    cache: &OutlineCache,
    bloom: &Arc<BloomFilterCache>,
    config: WalkConfig,
    server_root: Option<&ServerRoot>,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?;
    let config = walk_for_call(request.gitignore, config);
    let root = request.root;
    let (scope, fallback) =
        scope::mcp(request.scope, root, server_root, config).map_err(|e| e.to_string())?;
    let context = request
        .context
        .map(|context| anchor_path(context, root, "context"))
        .transpose()
        .map_err(|e| e.to_string())?;
    let walk = scope
        .walk(request.glob, config)
        .map_err(|e| e.to_string())?;
    let query = Query {
        find: request
            .kind
            .find(request.query)
            .map_err(|e| e.to_string())?,
        door: Door::Mcp,
        walk,
        context: context.as_deref(),
        full: request.full,
        expand: request.expand,
        budget: request.budget,
        fallback,
    };
    search::answer(&query, cache, bloom).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::estimate_tokens;
    use tilth_core::BloomFilterCache;
    use tilth_core::program::cache::OutlineCache;
    use tilth_core::program::{canonical, shown};

    use crate::search::spec_tests::{QUERIES, Query, Tree, assert_floor, cli};

    /// Regression: `kind=callers` with a comma query must search each target
    /// separately, not for a literal symbol named "alpha,beta". Before the
    /// comma-split arm this returned an empty no-callers message.
    #[test]
    fn callers_comma_query_finds_both_targets() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "fn alpha() {}\n\
             fn beta() {}\n\
             fn uses_alpha() { alpha(); }\n\
             fn uses_beta() { beta(); }\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });

        let out = tool_search(&args, &cache, &bloom, WalkConfig::default(), None).unwrap();

        // Both targets must be reported with a real call site, not a single
        // literal "alpha,beta" lookup that finds nothing. Header uses the
        // unified single-target shape: `# Callers of "<target>" in <scope>`.
        assert!(
            out.contains("Callers of \"alpha\""),
            "missing alpha section: {out}"
        );
        assert!(
            out.contains("Callers of \"beta\""),
            "missing beta section: {out}"
        );
        assert!(
            out.contains("uses_alpha"),
            "alpha call site not found: {out}"
        );
        assert!(out.contains("uses_beta"), "beta call site not found: {out}");
        // The literal combined string must never be searched as one symbol.
        assert!(
            !out.contains("\"alpha,beta\""),
            "comma query was treated as a literal symbol: {out}"
        );
    }

    /// Regression for the duplicate-target render bug: query "alpha,alpha"
    /// must still report alpha's call site once, not render an empty
    /// no-callers section on the second occurrence after the first consumed
    /// the matched bucket.
    #[test]
    fn callers_duplicate_target_does_not_render_empty_section() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "fn alpha() {}\n\
             fn uses_alpha() { alpha(); }\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({
            "query": "alpha,alpha",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });

        let out = tool_search(&args, &cache, &bloom, WalkConfig::default(), None).unwrap();

        assert!(
            out.contains("uses_alpha"),
            "alpha call site not found: {out}"
        );
        // The duplicate must collapse to a single section: no no-callers
        // message should appear — that is what the second occurrence rendered
        // before the dedupe consumed the bucket on the first pass.
        assert!(
            !out.contains("no call sites") && !out.contains("no direct call sites"),
            "duplicate target rendered a false no-callers section: {out}"
        );
    }

    /// HIGH finding from PR review: the multi-target path must not silently
    /// drop the single-target path's "Adaptive 2nd-hop impact analysis".
    /// `alpha` is called by exactly `IMPACT_FANOUT_THRESHOLD`-or-fewer unique
    /// functions (one: `uses_alpha`), which are themselves called by
    /// `hop2_alpha` — so the 2-target search "alpha,beta" must show a 2nd-hop
    /// section for the alpha bucket, same as a lone `callers("alpha")` would.
    #[test]
    fn callers_multi_target_includes_second_hop_impact_per_bucket() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "fn alpha() {}\n\
             fn beta() {}\n\
             fn uses_alpha() { alpha(); }\n\
             fn hop2_alpha() { uses_alpha(); }\n\
             fn uses_beta() { beta(); }\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());

        // Single-target baseline: what callers("alpha") alone produces.
        let single_args = serde_json::json!({
            "query": "alpha",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let single_out =
            tool_search(&single_args, &cache, &bloom, WalkConfig::default(), None).unwrap();
        assert!(
            single_out.contains("impact (2nd hop)"),
            "single-target baseline should show 2nd-hop impact: {single_out}"
        );
        assert!(single_out.contains("hop2_alpha"));

        // Multi-target: "alpha,beta" must not omit what a lone "alpha" search
        // would show for the alpha bucket.
        let multi_args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let multi_out =
            tool_search(&multi_args, &cache, &bloom, WalkConfig::default(), None).unwrap();
        assert!(
            multi_out.contains("impact (2nd hop)"),
            "multi-target alpha bucket dropped the 2nd-hop impact section: {multi_out}"
        );
        assert!(
            multi_out.contains("hop2_alpha"),
            "multi-target alpha bucket missing the hop-2 caller: {multi_out}"
        );
    }

    /// MED finding from PR review: single- and multi-target output must use
    /// the same header shape for the same target — the review found multi
    /// diverging into a `## callers of "foo"` / `### path:line` style while
    /// single used `# Callers of "foo" in <scope> — N call site(s)` /
    /// `## path:line`. A caller diffing single vs. one bucket of multi should
    /// see the identical shape (same target, same scope, same one hit).
    #[test]
    fn callers_multi_target_header_matches_single_target_shape() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "fn alpha() {}\n\
             fn beta() {}\n\
             fn uses_alpha() { alpha(); }\n\
             fn uses_beta() { beta(); }\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());

        let single_args = serde_json::json!({
            "query": "alpha",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let single_out =
            tool_search(&single_args, &cache, &bloom, WalkConfig::default(), None).unwrap();

        let multi_args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let multi_out =
            tool_search(&multi_args, &cache, &bloom, WalkConfig::default(), None).unwrap();

        // Top-level bucket header: same "# Callers of ... — N call site(s)" shape.
        assert!(
            single_out.contains("# Callers of \"alpha\""),
            "single-target header shape missing: {single_out}"
        );
        assert!(
            multi_out.contains("# Callers of \"alpha\""),
            "multi-target alpha bucket must render the single-target header shape, \
             not a divergent '## callers of' shape: {multi_out}"
        );
        assert!(
            single_out.contains("1 call site"),
            "single-target count phrase missing: {single_out}"
        );
        assert!(
            multi_out.contains("1 call site"),
            "multi-target alpha bucket must render the same count phrase: {multi_out}"
        );

        // Call-site sub-header: same "## path:line [caller: name]" shape,
        // not multi's divergent "### path:line [caller: name]".
        assert!(
            single_out.contains("[caller: uses_alpha]"),
            "single-target caller label missing: {single_out}"
        );
        assert!(
            multi_out.contains("[caller: uses_alpha]"),
            "multi-target alpha bucket must render the same caller label: {multi_out}"
        );
        assert!(
            !multi_out.contains("### lib.rs"),
            "multi-target must use single-target's '##' sub-header level, not '###': {multi_out}"
        );
    }

    /// A multi-target callers search walks once for all targets. When that
    /// walk quit on a shared count of 50 sites, 60 `alpha` call sites in 60
    /// files could use it up before the walk reached `z_beta.rs`, and `beta`
    /// came back with no callers. The walk now visits every file and counts
    /// each target on its own.
    #[test]
    fn callers_multi_target_later_target_not_starved_by_hit_rich_earlier_target() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("defs.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        for i in 0..60 {
            std::fs::write(
                tmp.path().join(format!("a_{i:02}.rs")),
                format!("fn uses_alpha_{i}() {{ alpha(); }}\n"),
            )
            .unwrap();
        }
        // Sorts after every "a_*.rs" file.
        std::fs::write(tmp.path().join("z_beta.rs"), "fn uses_beta() { beta(); }\n").unwrap();

        let cache = OutlineCache::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });

        let out = tool_search(&args, &cache, &bloom, WalkConfig::default(), None).unwrap();

        assert!(
            out.contains("uses_beta"),
            "beta call site starved by alpha's hit-rich budget consumption: {out}"
        );
        assert!(
            out.contains("— 10 of 60 call sites"),
            "alpha's total counts every file: {out}"
        );
    }

    /// A bare `tilth_search(query)`, with no scope and no root, is the
    /// default flow of every session. It searches the server's root, which
    /// is not this test's working directory, and never refuses.
    #[test]
    fn no_scope_no_root_searches_the_server_root() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("lib.rs"), "fn needle_zq() {}\n").unwrap();
        let cache = OutlineCache::new();
        let bloom = Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({ "query": "needle_zq" });
        let out = tool_search(
            &args,
            &cache,
            &bloom,
            WalkConfig::default(),
            Some(&ServerRoot::named(tmp.path())),
        )
        .unwrap();
        assert!(out.contains("lib.rs:1"), "{out}");
    }

    /// A relative `context` names a file under `root`, as every other
    /// relative path does, so it boosts the matches beside it.
    #[test]
    fn a_relative_context_resolves_against_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["a", "b"] {
            std::fs::create_dir(tmp.path().join(dir)).unwrap();
            std::fs::write(tmp.path().join(dir).join("m.rs"), "fn needle_zq() {}\n").unwrap();
        }
        let first_hit = |args: serde_json::Value| {
            let out = tool_search(
                &args,
                &OutlineCache::new(),
                &Arc::new(BloomFilterCache::new()),
                WalkConfig::default(),
                Some(&ServerRoot::named(tmp.path())),
            )
            .unwrap();
            let a = out.find("a/m.rs").unwrap();
            let b = out.find("b/m.rs").unwrap();
            if a < b { "a" } else { "b" }
        };
        let without = first_hit(serde_json::json!({ "query": "needle_zq", "expand": 0 }));
        let other = if without == "a" { "b" } else { "a" };
        let with = first_hit(serde_json::json!({
            "query": "needle_zq",
            "expand": 0,
            "context": format!("{other}/m.rs"),
            "root": tmp.path(),
        }));
        assert_eq!(with, other, "the context's directory must rank first");
    }

    #[test]
    fn a_relative_context_without_root_is_refused() {
        let args = serde_json::json!({ "query": "anything", "context": "a/m.rs" });
        let err = tool_search(
            &args,
            &OutlineCache::new(),
            &Arc::new(BloomFilterCache::new()),
            WalkConfig::default(),
            Some(&ServerRoot::named("/r")),
        )
        .unwrap_err();
        assert!(
            err.starts_with("relative context \"a/m.rs\" cannot be resolved"),
            "{err}"
        );
    }

    /// An EXPLICITLY passed relative scope with no absolute root to anchor it
    /// is unresolvable (the server cannot see the caller's shell cwd) — this
    /// must still refuse.
    #[test]
    fn explicit_relative_scope_no_root_errors() {
        let cache = OutlineCache::new();
        let bloom = Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({ "query": "anything", "scope": "some/relative/dir" });
        let err = tool_search(&args, &cache, &bloom, WalkConfig::default(), None).unwrap_err();
        assert!(
            err.contains("relative scope") && err.contains("root"),
            "explicit relative scope without root must refuse: {err}"
        );
    }

    /// A checkout with the same symbol, defined and called, in two sibling
    /// files, so a search that widens past the file an agent named is
    /// visible in the output.
    fn two_file_checkout() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        for name in ["x.py", "y.py"] {
            std::fs::write(
                tmp.path().join("src").join(name),
                "def needle():\n    pass\n\nneedle()\n",
            )
            .unwrap();
        }
        tmp
    }

    #[test]
    fn tool_search_rejects_invalid_glob() {
        let tmp = two_file_checkout();
        let args = serde_json::json!({
            "query": "needle",
            "glob": "[",
            "scope": tmp.path().to_str().unwrap(),
        });
        let cache = OutlineCache::new();
        let bloom = Arc::new(BloomFilterCache::new());
        let err = tool_search(&args, &cache, &bloom, WalkConfig::default(), None)
            .expect_err("expected invalid glob error");
        assert!(err.contains("\"[\""), "missing quoted glob: {err}");
        assert!(err.contains("invalid glob"), "unexpected error: {err}");
        assert!(
            err.contains("unclosed character class"),
            "missing parser error: {err}"
        );
    }

    /// #515: a file as `scope` searches that file, in every kind of search,
    /// and the header names the file. It used to be refused, so searching
    /// one file cost a failed call first.
    #[test]
    fn file_scope_searches_that_file_alone_in_every_kind() {
        let tmp = two_file_checkout();
        let file = canonical::path(tmp.path()).unwrap().join("src/x.py");
        for (kind, query) in [
            ("symbol", "needle"),
            ("content", "needle()"),
            ("regex", "need+le"),
            ("callers", "needle"),
        ] {
            let out = run_search(&serde_json::json!({
                "query": query,
                "kind": kind,
                "scope": "src/x.py",
                "root": tmp.path().to_str().unwrap(),
            }));
            let header = out.lines().next().unwrap_or_default();
            assert!(
                header.contains(&format!(" in {} — ", shown::path(&file))),
                "{kind}: the header must name the file: {out}"
            );
            assert!(out.contains("x.py:"), "{kind}: no match in the file: {out}");
            assert!(
                !out.contains("y.py"),
                "{kind}: the sibling was searched: {out}"
            );
        }
    }

    /// An absolute file scope needs no `root`, as an absolute directory
    /// scope does not.
    #[test]
    fn absolute_file_scope_without_root_searches_that_file() {
        let tmp = two_file_checkout();
        let file = tmp.path().join("src/x.py");
        let out = run_search(&serde_json::json!({
            "query": "needle",
            "scope": file.to_str().unwrap(),
        }));
        assert!(out.contains("x.py:1"), "{out}");
        assert!(!out.contains("y.py"), "{out}");
    }

    /// A file name is a name, never a pattern: `[1]` and `*` in it match
    /// themselves, so the siblings they would match as a glob stay out.
    #[test]
    fn file_scope_with_glob_characters_in_its_name_is_matched_literally() {
        let tmp = tempfile::tempdir().unwrap();
        // Windows allows no `*` in a file name, so there the name holds
        // `[1]` alone; as a glob it would still match `a1.py`.
        let file = if cfg!(windows) { "a[1].py" } else { "a[1]*.py" };
        for name in [file, "a1.py", "a1b.py"] {
            std::fs::write(tmp.path().join(name), "def needle():\n    pass\n").unwrap();
        }
        let out = run_search(&serde_json::json!({
            "query": "needle",
            "scope": file,
            "root": tmp.path().to_str().unwrap(),
        }));
        assert!(out.contains(&format!("{file}:1")), "{out}");
        assert!(!out.contains("a1.py") && !out.contains("a1b.py"), "{out}");
    }

    /// `glob` filters the files under a directory scope. With a file scope
    /// it could only repeat the file or hide it and answer "0 matches",
    /// which reads as a real result, so the pair is refused.
    #[test]
    fn glob_with_a_file_scope_is_refused() {
        let tmp = two_file_checkout();
        let err = tool_search(
            &serde_json::json!({
                "query": "needle",
                "scope": "src/x.py",
                "glob": "*.py",
                "root": tmp.path().to_str().unwrap(),
            }),
            &OutlineCache::new(),
            &Arc::new(BloomFilterCache::new()),
            WalkConfig::default(),
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("glob") && err.contains("x.py") && err.contains("drop glob"),
            "{err}"
        );
    }

    /// A directory scope with a glob naming one file still searches that
    /// file alone.
    #[test]
    fn directory_scope_with_a_glob_narrows_to_the_one_file() {
        let tmp = two_file_checkout();
        let out = run_search(&serde_json::json!({
            "query": "needle",
            "scope": "src",
            "glob": "x.py",
            "root": tmp.path().to_str().unwrap(),
        }));
        assert!(
            out.contains("x.py"),
            "the named file must be searched: {out}"
        );
        assert!(
            !out.contains("y.py"),
            "the sibling must stay out of a one-file search: {out}"
        );
    }

    /// A scope that does not exist at all (usually a typo) keeps the soft
    /// fallback: search root and say so. This is deliberate, so it is pinned.
    #[test]
    fn missing_dir_scope_with_root_still_falls_back_with_warning() {
        let tmp = two_file_checkout();
        let out = run_search(&serde_json::json!({
            "query": "needle",
            "scope": "no/such/dir",
            "root": tmp.path().to_str().unwrap(),
        }));
        assert!(
            out.starts_with(
                "scope \"no/such/dir\" is not a valid directory, searching the root/checkout directory instead."
            ),
            "a missing directory must warn and fall back to root: {out}"
        );
        assert!(
            out.contains("x.py") && out.contains("y.py"),
            "the fallback must search the whole root: {out}"
        );
    }

    /// Below its floor, an MCP answer is each name's header and the fit's
    /// line under it: the door cuts nothing after the fit.
    #[test]
    fn below_its_floor_an_mcp_answer_is_each_header_and_the_fit_s_line() {
        let tree = Tree::new();
        let query = Query::new("Router,Context,Engine", Kind::Symbol);
        let out = run_search(&serde_json::json!({
            "query": query.text,
            "scope": tree.scope,
            "budget": 50,
        }));
        assert_floor(query, &out);
    }

    /// The scope warning prints above the answer, inside its budget, and the
    /// line on what that left out names the budget of the call.
    #[test]
    fn a_scope_warning_is_inside_the_budget() {
        let tree = Tree::new();
        let queries = [
            ("Context", "symbol"),
            ("Router,Context,Engine", "symbol"),
            ("new", "callers"),
        ];
        for ((query, kind), budget) in queries
            .into_iter()
            .flat_map(|query| [300, 600, 1500].map(|budget| (query, budget)))
        {
            let out = run_search(&serde_json::json!({
                "query": query,
                "kind": kind,
                "full": true,
                "scope": "no/such/dir",
                "root": tree.scope,
                "budget": budget,
            }));
            assert!(out.starts_with("scope \"no/such/dir\""), "{out}");
            assert!(
                crate::fit::fits(&out, budget),
                "{} tokens at {budget}",
                estimate_tokens(out.len() as u64)
            );
            assert!(
                out.contains(&format!(" left out (budget: {budget}). ")),
                "{out}"
            );
        }
    }

    /// How many of the `n` numbered `<prefix>_NN.rs` fixture files the output
    /// shows a match of, under a heading of its own: the location list names
    /// the others too. Counting file names instead of a header phrase keeps
    /// these assertions independent of the header and facet wording.
    fn files_shown(out: &str, prefix: &str, n: usize) -> usize {
        (0..n)
            .filter(|i| out.contains(&format!("# {prefix}_{i:02}.rs:")))
            .count()
    }

    /// Write `n` files named `<prefix>_NN.rs`, one match per file, so a cap
    /// can be counted by how many of them the output names.
    fn spread(dir: &std::path::Path, prefix: &str, n: usize, body: impl Fn(usize) -> String) {
        for i in 0..n {
            std::fs::write(dir.join(format!("{prefix}_{i:02}.rs")), body(i)).unwrap();
        }
    }

    #[test]
    fn a_later_search_expands_a_definition_the_budget_omitted_and_again_after() {
        use std::fmt::Write as _;

        let tmp = tempfile::tempdir().unwrap();
        let mut source = String::from("pub fn big_target() {\n");
        for i in 0..400 {
            let _ = writeln!(source, "    let v{i} = {i} + 1;");
        }
        source.push_str("}\n\nfn user() {\n    big_target();\n}\n");
        std::fs::write(tmp.path().join("big.rs"), source).unwrap();

        check_budgeted_expansion(
            tmp.path(),
            "big_target",
            300,
            "big_target",
            "let v0 =",
            "... truncated: 2 expansions left out (budget: 300).",
        );
    }

    #[test]
    fn a_later_search_expands_a_definition_cut_from_a_multi_search_and_again_after() {
        let tmp = tempfile::tempdir().unwrap();
        for (file, symbol, marker) in [
            ("first.rs", "first_target", "marker_one"),
            ("second.rs", "second_target", "marker_two"),
        ] {
            let source = format!("pub fn {symbol}() {{\n    let {marker} = 1;\n}}\n");
            std::fs::write(tmp.path().join(file), source).unwrap();
        }

        check_budgeted_expansion(
            tmp.path(),
            "first_target,second_target",
            100,
            "second_target",
            "let marker_two =",
            "... truncated: ",
        );
    }

    fn check_budgeted_expansion(
        scope: &std::path::Path,
        tight_query: &str,
        tight_budget: u64,
        next_query: &str,
        source: &str,
        omission: &str,
    ) {
        let cache = OutlineCache::new();
        let bloom = Arc::new(BloomFilterCache::new());
        let search = |query: &str, budget: u64| {
            let args = serde_json::json!({ "query": query, "scope": scope, "budget": budget });
            tool_search(&args, &cache, &bloom, WalkConfig::default(), None).unwrap()
        };

        let tight = search(tight_query, tight_budget);
        assert!(
            tight.contains(omission) && !tight.contains(source),
            "{tight}"
        );
        let roomy = search(next_query, 10_000);
        assert!(roomy.contains(source), "{roomy}");
        // The same call again gives the same answer, body and all: the
        // server keeps no record of what an earlier call showed (#434).
        assert_eq!(search(next_query, 10_000), roomy);
    }

    #[test]
    fn a_symbol_repeated_in_one_response_points_up_only_at_a_body_its_section_kept() {
        use std::fmt::Write as _;

        let tmp = tempfile::tempdir().unwrap();
        let mut source = String::from("pub struct Big;\nimpl Big {\n    pub fn big_target() {\n");
        for i in 0..400 {
            let _ = writeln!(source, "        let marker_{i} = {i} + 1;");
        }
        source.push_str("    }\n}\n");
        std::fs::write(tmp.path().join("big.rs"), source).unwrap();

        let search = |budget: u64| {
            run_search(&serde_json::json!({
                // Two names for one definition: a repeat would count once.
                "query": "big_target,Big::big_target",
                "scope": tmp.path(),
                "expand": 2,
                "budget": budget,
            }))
        };

        let tight = search(240);
        assert_eq!(tight.matches("# Search:").count(), 2, "{tight}");
        assert!(
            tight.contains("1 expansion left out (budget: 240)"),
            "{tight}"
        );
        assert!(!tight.contains("let marker_0 ="), "{tight}");
        assert!(!tight.contains("[shown above]"), "{tight}");

        let roomy = search(3000);
        assert_eq!(roomy.matches("let marker_0 =").count(), 1, "{roomy}");
        assert_eq!(roomy.matches("[shown above]").count(), 1, "{roomy}");
    }

    fn run_search(args: &Value) -> String {
        let cache = OutlineCache::new();
        let bloom = Arc::new(BloomFilterCache::new());
        tool_search(args, &cache, &bloom, WalkConfig::default(), None).unwrap()
    }

    /// The notes a `kind` search for `query` gives in a file that defines and
    /// calls two functions, below its header.
    fn notes(kind: &str, query: &str, glob: &str) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let code = "use std::fs;\nfn parse_cargo() {}\nfn parse_go(a: u8, b: u8) {}\n";
        std::fs::write(tmp.path().join("m.rs"), code).unwrap();
        let out = run_search(&serde_json::json!({
            "query": query, "kind": kind, "scope": tmp.path(), "glob": glob,
        }));
        let (_, below) = out.split_once("— 0 matches").expect(&out);
        below.rsplit_once("\n\n(").unwrap().0.to_owned()
    }

    #[test]
    fn an_empty_answer_names_the_reading_that_finds_something() {
        let pattern = "\n\n> Read as literal text. `kind: \"regex\"` reads it as a pattern: ";
        for (kind, query, matches) in [
            ("content", "^use ", "1 match."),
            ("content", r"parse_\w+\(", "2 matches."),
            ("symbol", "parse_cargo|parse_go", "2 matches."),
        ] {
            let note = format!("{pattern}{matches}");
            assert_eq!(notes(kind, query, "*.rs"), note, "{kind} {query}");
        }
        assert_eq!(
            notes("content", "parse_cargo, parse_go", "*.rs"),
            "\n\n> Read as one text, comma included. `kind: \"regex\"` with query \
             `parse_cargo|parse_go` reads it as a list: 2 matches."
        );
        assert_eq!(
            notes("regex", "parse_go(a: u8, b: u8)", "*.rs"),
            "\n\n> Read as a pattern. `kind: \"content\"` with query `parse_go(a: u8, b: u8)` \
             reads it as literal text: 1 match."
        );
    }

    /// No line where the other reading finds nothing in the files searched,
    /// and where there is none.
    #[test]
    fn an_empty_answer_offers_no_reading_that_finds_nothing() {
        for (kind, query, glob) in [
            ("content", "absent_a,absent_b", "*.rs"),
            ("content", "^absent ", "*.rs"),
            ("content", "^use ", "*.md"),
            ("content", "parse_cargo,parse_go", "*.md"),
            ("content", "^use (", "*.rs"),
            ("content", "absent(a, b)", "*.rs"),
            ("content", "absent", "*.rs"),
            ("symbol", "absent", "*.rs"),
            ("regex", "^absent ", "*.rs"),
            ("regex", "absent", "*.rs"),
        ] {
            assert_eq!(notes(kind, query, glob), "", "{kind} {query} in {glob}");
        }
    }

    /// A comma list is for names: a symbol search splits it, and a text
    /// search takes its text as it is.
    #[test]
    fn a_comma_splits_names_and_no_text() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("m.rs"),
            "fn add(a: u8) {}\nadd(res, req);\n",
        )
        .unwrap();
        let headers = |kind: &str| -> Vec<String> {
            run_search(&serde_json::json!({
                "query": "res, req", "kind": kind, "scope": tmp.path(),
            }))
            .lines()
            .filter(|line| line.starts_with("# "))
            .map(|line| line.split('"').nth(1).unwrap().to_owned())
            .collect()
        };
        assert_eq!(headers("content"), ["res, req"]);
        assert_eq!(headers("symbol"), ["res", "req"]);
        assert_eq!(headers("callers"), ["res", "req"]);
    }

    /// `full` must reach both symbol dispatches. The handler hard-coded
    /// `false` for every kind, so an agent could never see past the 10-match
    /// cap that `--full` already lifts on the CLI. The cap is per query, so a
    /// comma search must widen every section, not share one budget.
    #[test]
    fn full_raises_symbol_match_cap_per_query() {
        let tmp = tempfile::tempdir().unwrap();
        spread(tmp.path(), "syma", 15, |_| {
            "pub fn AlphaThing() {}\n".to_string()
        });
        spread(tmp.path(), "symb", 15, |_| {
            "pub fn BetaThing() {}\n".to_string()
        });

        // Single query.
        let mut args = serde_json::json!({
            "query": "AlphaThing",
            "scope": tmp.path().to_str().unwrap(),
        });
        let capped = run_search(&args);
        assert_eq!(
            files_shown(&capped, "syma", 15),
            10,
            "default must render exactly the 10-match cap: {capped}"
        );
        args["full"] = Value::Bool(true);
        let widened = run_search(&args);
        assert!(
            files_shown(&widened, "syma", 15) > 10,
            "full must raise the symbol cap past 10: {widened}"
        );

        // Comma query — a separate dispatch with its own `full` argument.
        let mut multi = serde_json::json!({
            "query": "AlphaThing,BetaThing",
            "scope": tmp.path().to_str().unwrap(),
        });
        let capped_multi = run_search(&multi);
        assert_eq!(
            (
                files_shown(&capped_multi, "syma", 15),
                files_shown(&capped_multi, "symb", 15)
            ),
            (10, 10),
            "default must cap each comma section at 10: {capped_multi}"
        );
        multi["full"] = Value::Bool(true);
        let widened_multi = run_search(&multi);
        assert!(
            files_shown(&widened_multi, "syma", 15) > 10
                && files_shown(&widened_multi, "symb", 15) > 10,
            "full must raise the cap in every comma section: {widened_multi}"
        );
    }

    /// Same for `kind=content`, which dispatches through
    /// `search_content_expanded`'s own `full` parameter.
    #[test]
    fn full_raises_content_match_cap() {
        let tmp = tempfile::tempdir().unwrap();
        spread(tmp.path(), "cnt", 15, |_| {
            "fn f() { let _ = ScatteredNeedle; }\n".to_string()
        });

        let mut args = serde_json::json!({
            "query": "ScatteredNeedle",
            "kind": "content",
            "scope": tmp.path().to_str().unwrap(),
        });

        let capped = run_search(&args);
        assert_eq!(
            files_shown(&capped, "cnt", 15),
            10,
            "default must render exactly the 10-match cap: {capped}"
        );

        args["full"] = Value::Bool(true);
        let widened = run_search(&args);
        assert!(
            files_shown(&widened, "cnt", 15) > 10,
            "full must raise the content cap past 10: {widened}"
        );
    }

    /// `kind=content` is literal text: slashes are part of what it finds, and
    /// a regex goes through `kind=regex`.
    #[test]
    fn content_search_finds_slashes_as_text() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("route.rs"), "route(\"/users/\");\n").unwrap();
        std::fs::write(tmp.path().join("count.rs"), "let users = 3;\n").unwrap();

        let out = run_search(&serde_json::json!({
            "query": "/users/",
            "kind": "content",
            "scope": tmp.path().to_str().unwrap(),
        }));
        assert!(
            out.contains("route.rs:1"),
            "the literal match is missing: {out}"
        );
        assert!(!out.contains("count.rs"), "`users` alone matched: {out}");
    }

    /// `kind=regex` shares `content::search` with `kind=content` but pins the
    /// pattern as a regex. The query below matches only under regex
    /// semantics, so this pins the `is_regex` argument as well as the `full`
    /// one — the two are adjacent bools at the same call.
    #[test]
    fn full_raises_regex_match_cap() {
        let tmp = tempfile::tempdir().unwrap();
        spread(tmp.path(), "rgx", 15, |_| {
            "fn f() { let _ = NeedleQ7; }\n".to_string()
        });

        let mut args = serde_json::json!({
            "query": "Needle[A-Z][0-9]",
            "kind": "regex",
            "scope": tmp.path().to_str().unwrap(),
        });

        let capped = run_search(&args);
        assert_eq!(
            files_shown(&capped, "rgx", 15),
            10,
            "default must render exactly the 10-match cap, and only a regex \
             match reaches 10 at all: {capped}"
        );

        args["full"] = Value::Bool(true);
        let widened = run_search(&args);
        assert!(
            files_shown(&widened, "rgx", 15) > 10,
            "full must raise the regex cap past 10: {widened}"
        );
    }

    /// Same for both `kind=callers` dispatches, whose cap and walk budget
    /// both key off `full`. As with symbol search the cap is per target.
    #[test]
    fn full_raises_callers_match_cap_per_target() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("defs.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        spread(tmp.path(), "cala", 15, |i| {
            format!("fn a_uses_{i:02}() {{ alpha(); }}\n")
        });
        spread(tmp.path(), "calb", 15, |i| {
            format!("fn b_uses_{i:02}() {{ beta(); }}\n")
        });

        // Single target.
        let mut args = serde_json::json!({
            "query": "alpha",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let capped = run_search(&args);
        assert_eq!(
            files_shown(&capped, "cala", 15),
            10,
            "default must render exactly the 10-call-site cap: {capped}"
        );
        args["full"] = Value::Bool(true);
        let widened = run_search(&args);
        assert!(
            files_shown(&widened, "cala", 15) > 10,
            "full must raise the callers cap past 10: {widened}"
        );

        // Comma query — a separate dispatch with its own `full` argument.
        let mut multi = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let capped_multi = run_search(&multi);
        assert_eq!(
            (
                files_shown(&capped_multi, "cala", 15),
                files_shown(&capped_multi, "calb", 15)
            ),
            (10, 10),
            "default must cap each target bucket at 10: {capped_multi}"
        );
        multi["full"] = Value::Bool(true);
        let widened_multi = run_search(&multi);
        assert!(
            files_shown(&widened_multi, "cala", 15) > 10
                && files_shown(&widened_multi, "calb", 15) > 10,
            "full must raise the cap in every target bucket: {widened_multi}"
        );
    }

    /// The schema lists the kinds the reader takes.
    #[test]
    fn tilth_search_schema_lists_every_kind() {
        let search = crate::mcp::tools::tool_definitions(false)
            .into_iter()
            .find(|tool| tool["name"] == "tilth_search")
            .unwrap();
        assert_eq!(
            search["inputSchema"]["properties"]["kind"]["enum"],
            serde_json::json!(Kind::NAMED.map(|(name, _)| name))
        );
    }

    /// The schema must advertise `full`, or no agent can reach the widened cap.
    #[test]
    fn tilth_search_schema_advertises_full() {
        let search = crate::mcp::tools::tool_definitions(false)
            .into_iter()
            .find(|t| t.get("name").and_then(Value::as_str) == Some("tilth_search"))
            .expect("tilth_search definition");
        assert_eq!(
            search.pointer("/inputSchema/properties/full/type"),
            Some(&Value::from("boolean")),
            "tilth_search must advertise a boolean `full`: {search}"
        );
    }

    /// Each query of `pick` gets one answer through `tool_search` and through
    /// the CLI's library entry, at each of `expands` and at no budget, 300
    /// and 1,500, with every other argument the same. A failure names the
    /// first line that differs, per request.
    fn assert_doors_agree(pick: impl Fn(&Query) -> bool, expands: &[usize]) {
        let tree = Tree::new();
        let mut found = Vec::new();
        for query in QUERIES.iter().filter(|q| pick(q)) {
            for &expand in expands {
                for budget in [None, Some(300), Some(1500)] {
                    let mut args = serde_json::json!({
                        "query": query.text,
                        "kind": query.mcp_kind(),
                        "scope": tree.scope,
                        "expand": expand,
                        "full": query.full,
                    });
                    if let Some(budget) = budget {
                        args["budget"] = budget.into();
                    }
                    let mcp = run_search(&args);
                    let cli = cli(*query, &tree.scope, expand, budget);
                    if mcp == cli {
                        continue;
                    }
                    let at = mcp
                        .lines()
                        .zip(cli.lines())
                        .position(|(m, c)| m != c)
                        .unwrap_or_else(|| mcp.lines().count().min(cli.lines().count()));
                    let line = |text: &str| text.lines().nth(at).unwrap_or("<end>").to_owned();
                    found.push(format!(
                        "`{}` at expand {expand}, budget {budget:?}, line {}: MCP `{}`, CLI `{}`",
                        query.text,
                        at + 1,
                        line(&mcp),
                        line(&cli),
                    ));
                }
            }
        }
        assert!(found.is_empty(), "the doors differ:\n{}", found.join("\n"));
    }

    #[test]
    fn both_doors_give_one_answer_to_a_symbol_search() {
        assert_doors_agree(
            |q| matches!(q.kind, Kind::Symbol) && !q.text.contains(','),
            &[0, 2],
        );
    }

    #[test]
    fn both_doors_give_one_answer_to_a_several_name_search() {
        assert_doors_agree(
            |q| matches!(q.kind, Kind::Symbol) && q.text.contains(','),
            &[0, 2],
        );
    }

    #[test]
    fn both_doors_give_one_answer_to_a_text_search() {
        assert_doors_agree(|q| matches!(q.kind, Kind::Content), &[0, 2]);
    }

    #[test]
    fn both_doors_give_one_answer_to_a_regex_search() {
        assert_doors_agree(|q| matches!(q.kind, Kind::Regex), &[0, 2]);
    }

    #[test]
    fn both_doors_give_one_answer_to_an_expanded_regex_search() {
        assert_doors_agree(|q| matches!(q.kind, Kind::Regex), &[2]);
    }

    #[test]
    fn both_doors_give_one_answer_to_a_callers_search() {
        assert_doors_agree(|q| matches!(q.kind, Kind::Callers), &[0, 2]);
    }

    #[test]
    fn both_doors_give_one_answer_to_an_expanded_callers_search() {
        assert_doors_agree(|q| matches!(q.kind, Kind::Callers), &[2]);
    }
}
