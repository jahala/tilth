//! `tilth_read`'s door: reads a call's arguments into a request to `read`,
//! and refuses the combinations that request cannot hold.

use std::path::Path;

use serde_json::Value;

use crate::config::Config;
use crate::read::{Related, Show, View};
use tilth_core::program::cache::OutlineCache;

use super::args::Args;

/// What a `tilth_read` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    path: Option<&'a Path>,
    paths: Option<Vec<&'a str>>,
    section: Option<&'a str>,
    sections: Option<Vec<&'a str>>,
    full: bool,
    mode: Mode,
    budget: Option<u64>,
    root: Option<&'a Path>,
}

/// How a read shows a file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Full,
    Signature,
    Stripped,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        const MODES: [(&str, Mode); 4] = [
            ("auto", Mode::Auto),
            ("full", Mode::Full),
            ("signature", Mode::Signature),
            ("stripped", Mode::Stripped),
        ];
        Ok(Self {
            path: args.string("path")?.map(Path::new),
            paths: args.strings("paths")?,
            section: args.string("section")?,
            sections: args.strings("sections")?,
            full: args.boolean("full")?.unwrap_or(false),
            mode: args.one_of("mode", &MODES)?.unwrap_or(Mode::Auto),
            budget: args.whole_number("budget", 1)?,
            root: args.root()?,
        })
    }

    /// The read this call asks for, or why its arguments name none: the
    /// combinations [`crate::read::Request`] cannot hold are refused here.
    fn read(self, config: &Config, edit_mode: bool) -> Result<crate::read::Request, String> {
        let budget = Some(self.budget.unwrap_or(crate::fit::DEFAULT_BUDGET));
        // Signature and stripped win over `full`, so `full: true` beside
        // `mode: signature` yields signatures, not the whole file.
        let view = match self.mode {
            Mode::Signature => View::Signature,
            Mode::Stripped => View::Stripped,
            Mode::Full => View::Full {
                cap: config.full_size_cap,
                anchors: edit_mode,
            },
            Mode::Auto if self.full => View::Full {
                cap: config.full_size_cap,
                anchors: edit_mode,
            },
            Mode::Auto => View::Auto { anchors: edit_mode },
        };

        // Multi-file batch read (capped at 20 to bound I/O)
        if let Some(paths) = self.paths {
            if paths.len() > 20 {
                return Err(format!(
                    "batch read limited to 20 files (got {})",
                    paths.len()
                ));
            }
            // `paths` names every file of a batch, so a `path` beside it would
            // be dropped, and the caller not told.
            if self.path.is_some() {
                return Err(
                    "`path` cannot be combined with `paths`: put every file in `paths`."
                        .to_string(),
                );
            }
            // A section names lines of one file; applied to each file of a batch
            // it is rarely what the caller means, and dropped it is a silent loss.
            let with = if self.section.is_some() {
                Some("section")
            } else {
                self.sections.as_ref().map(|_| "sections")
            };
            if let Some(name) = with {
                return Err(format!(
                    "`paths` cannot be combined with `{name}`: a section names lines of one file. \
                     Read each file with its own `path` and `section`, or several ranges of one \
                     file with `path` and `sections`."
                ));
            }
            // The deadline is checked between files, so a single massive file can
            // still exceed it. The per-request timeout (handle_tool_call) catches
            // that case. A deadline beyond the range of Instant means no batch limit.
            let deadline = std::time::Instant::now().checked_add(config.batch_timeout);
            let paths = paths
                .iter()
                .map(|path| super::resolve_read_path(Path::new(path), self.root))
                .collect::<Result<_, _>>()?;
            return Ok(crate::read::Request::Batch {
                paths,
                view,
                budget,
                deadline,
            });
        }

        let path = self
            .path
            .ok_or("missing required parameter: path (or use paths for batch read)")?;
        let path = super::resolve_read_path(path, self.root)?;

        if self.section.is_some() && self.sections.is_some() {
            return Err("provide either section (single) or sections (array), not both".into());
        }

        // signature/stripped reshape the whole file; a section selection has no
        // meaning there. Error rather than silently dropping the mode.
        if matches!(view, View::Signature | View::Stripped)
            && (self.section.is_some() || self.sections.is_some())
        {
            let mode = if view == View::Signature {
                "signature"
            } else {
                "stripped"
            };
            return Err(format!(
                "mode={mode} cannot be combined with section/sections — \
                 {mode} reshapes the whole file. Drop section/sections or pick mode=auto/full."
            ));
        }

        let show = if let Some(ranges) = self.sections {
            if ranges.len() > 20 {
                return Err(format!(
                    "sections limited to 20 per call (got {})",
                    ranges.len()
                ));
            }
            Show::Sections {
                ranges: ranges.into_iter().map(str::to_owned).collect(),
                anchors: edit_mode,
            }
        } else if let Some(range) = self.section {
            Show::Section {
                range: range.to_owned(),
                anchors: edit_mode,
            }
        } else {
            Show::View {
                view,
                related: Related::AsRead,
            }
        };
        Ok(crate::read::Request::One { path, show, budget })
    }
}

pub(in crate::mcp) fn tool_read(
    args: &Value,
    cache: &OutlineCache,
    edit_mode: bool,
    config: &Config,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?.read(config, edit_mode)?;
    crate::read::read(&request, cache).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::path::PathBuf;
    use tilth_core::program::shown;

    use crate::mcp::tools::tool_definitions;

    #[test]
    fn tool_read_signature_mode_emits_hash_prefixed_signatures() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signature.rs");
        std::fs::write(
            &path,
            "fn signature_target() {\n    let body_marker = 42;\n}\n",
        )
        .unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
        });
        let cache = OutlineCache::new();

        let out = tool_read(&args, &cache, false, &Config::default()).expect("signature read");

        assert!(
            out.contains("[signature]"),
            "signature header missing: {out}"
        );
        assert!(
            out.lines()
                .any(|l| l.starts_with("1:") && l.contains("fn signature_target")),
            "hash-prefixed signature line missing: {out}"
        );
        assert!(
            !out.contains("body_marker"),
            "signature mode should omit function body: {out}"
        );
    }

    /// An export clause is one outline entry per specifier; its line prints
    /// once in signature mode.
    #[test]
    fn tool_read_signature_mode_prints_an_export_clause_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("barrel.ts");
        std::fs::write(&path, "export { a, b as c } from \"./y\";\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
        });
        let out = tool_read(&args, &OutlineCache::new(), false, &Config::default())
            .expect("signature read");
        assert_eq!(
            out.lines().filter(|l| l.starts_with("1:")).count(),
            1,
            "{out}"
        );
    }

    #[test]
    fn tool_read_stripped_mode_drops_comments_and_keeps_doc_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stripped.rs");
        std::fs::write(
            &path,
            "/// keep docs\nfn keep() {\n    // drop plain comment\n    dbg!(1);\n    println!(\"keep\");\n}\n",
        )
        .unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "stripped",
        });
        let cache = OutlineCache::new();

        let out = tool_read(&args, &cache, true, &Config::default()).expect("stripped read");

        assert!(out.contains("[stripped]"), "stripped header missing: {out}");
        assert!(out.contains("/// keep docs"), "doc comment missing: {out}");
        assert!(out.contains("println!"), "kept code missing: {out}");
        assert!(
            !out.contains("drop plain comment"),
            "plain comment should be stripped: {out}"
        );
        assert!(!out.contains("dbg!"), "debug log should be stripped: {out}");
        assert!(
            !out.lines().any(|l| l.contains(':') && l.contains('|')),
            "stripped output must not expose hash anchors: {out}"
        );
    }

    #[test]
    fn tool_read_unknown_mode_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("any.rs");
        std::fs::write(&path, "fn f() {}\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "outline",
        });
        let cache = OutlineCache::new();

        let err = tool_read(&args, &cache, false, &Config::default())
            .expect_err("unknown mode must error");
        assert_eq!(
            err,
            "mode must be one of auto, full, signature, stripped, got \"outline\""
        );
    }

    #[test]
    fn tool_read_signature_mode_non_code_falls_back_to_normal_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "alpha line\nbeta line\ngamma line\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
        });
        let cache = OutlineCache::new();

        let out =
            tool_read(&args, &cache, false, &Config::default()).expect("signature read on text");

        // Non-code falls back to the normal read: no signature header, full content.
        assert!(
            !out.contains("[signature]"),
            "non-code must not emit signature header: {out}"
        );
        assert!(out.contains("alpha line"), "content must survive: {out}");
        assert!(out.contains("gamma line"), "content must survive: {out}");
    }

    #[test]
    fn tool_read_stripped_mode_non_code_falls_back_to_normal_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "alpha line\nbeta line\ngamma line\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "stripped",
        });
        let cache = OutlineCache::new();

        let out =
            tool_read(&args, &cache, false, &Config::default()).expect("stripped read on text");

        assert!(
            !out.contains("[stripped]"),
            "non-code must not emit stripped header: {out}"
        );
        assert!(out.contains("alpha line"), "content must survive: {out}");
        assert!(out.contains("gamma line"), "content must survive: {out}");
    }

    #[test]
    fn tool_read_full_flag_is_legacy_alias_for_mode_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aliased.rs");
        // Body must exceed TOKEN_THRESHOLD (6k tokens ≈ 24KB) AND compress well
        // so `auto` returns an outline rather than full content — making the
        // alias equivalence observable, not a trivial small-file match where
        // auto and full coincide. Functions have large bodies so the outline
        // (signatures only) is a small fraction of the full-file token cost,
        // so the outline saves enough to show and auto != full.
        let mut src = String::from("// header comment\n");
        for i in 0..80 {
            let _ = writeln!(src, "fn f_{i}() {{");
            // Large body: many statements so the outline compresses well
            for j in 0..30 {
                let _ = writeln!(src, "    let local_var_{j}_in_fn_{i}: u64 = {j} + {i};");
            }
            src.push_str("}\n");
        }
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();

        let via_flag = tool_read(
            &serde_json::json!({ "path": path.to_str().unwrap(), "full": true }),
            &cache,
            false,
            &Config::default(),
        )
        .expect("full:true read");
        let via_mode = tool_read(
            &serde_json::json!({ "path": path.to_str().unwrap(), "mode": "full" }),
            &cache,
            false,
            &Config::default(),
        )
        .expect("mode:full read");
        let via_auto = tool_read(
            &serde_json::json!({ "path": path.to_str().unwrap() }),
            &cache,
            false,
            &Config::default(),
        )
        .expect("auto read");

        assert_eq!(
            via_flag, via_mode,
            "full:true must be a byte-identical alias for mode='full'"
        );
        assert!(
            via_flag.contains("[full]"),
            "alias must force full view: {}",
            &via_flag[..via_flag.len().min(80)]
        );
        assert_ne!(
            via_auto, via_flag,
            "auto must outline a large file, differing from forced full"
        );
    }

    #[test]
    fn tool_read_signature_beats_full_flag() {
        // full:true + mode:signature must resolve to a signature view, not a full
        // dump. If a future change flips the dispatch order this test fails loudly.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("precedence.rs");
        std::fs::write(
            &path,
            "fn precedence_target() {\n    let body_marker = 99;\n}\n",
        )
        .unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
            "full": true,
        });
        let cache = OutlineCache::new();

        let out = tool_read(&args, &cache, false, &Config::default()).expect("signature+full read");

        assert!(
            out.contains("[signature]"),
            "signature must win over full:true (header): {out}"
        );
        assert!(
            !out.contains("body_marker"),
            "signature must win over full:true (body omitted): {out}"
        );
    }

    #[test]
    fn tool_read_signature_mode_rejects_section() {
        // Combining a reshaping mode with section must error, not silently drop the
        // mode (which would return a section slice and ignore signature entirely).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conflict.rs");
        std::fs::write(&path, "fn a() {}\nfn b() {}\n").unwrap();
        let args = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mode": "signature",
            "section": "1-1",
        });
        let cache = OutlineCache::new();

        let err = tool_read(&args, &cache, false, &Config::default())
            .expect_err("signature + section must error");
        assert!(
            err.contains("signature") && err.contains("section"),
            "error must name the conflict: {err}"
        );
    }

    #[test]
    fn tilth_read_schema_lists_stripped_mode() {
        let tools = tool_definitions(false);
        let read = tools
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some("tilth_read"))
            .expect("tilth_read definition");
        let modes = read
            .pointer("/inputSchema/properties/mode/enum")
            .and_then(Value::as_array)
            .expect("mode enum");

        assert!(
            modes.iter().any(|v| v.as_str() == Some("stripped")),
            "mode enum must advertise stripped: {read}"
        );
    }

    #[test]
    fn root_param_anchors_relative_path_under_root() {
        // Guards #78: tilth_read with a relative path + root must read from
        // <root>/<path>, not from <cwd>/<path>. Prevents worktree agents from
        // silently reading the wrong checkout.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("hello.rs"), "fn hello() {}").unwrap();

        let cache = OutlineCache::new();
        let args = serde_json::json!({
            "paths": ["hello.rs"],
            "mode": "full",
            "root": root.to_str().unwrap()
        });
        let result = tool_read(&args, &cache, false, &Config::default()).unwrap();
        assert!(
            result.contains("fn hello()"),
            "expected file content via root-anchored path, got: {result}"
        );
    }

    #[test]
    fn root_param_absolute_path_unaffected() {
        // Absolute paths must be used as-is even when root is set.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let abs_file = root.join("abs.rs");
        std::fs::write(&abs_file, "fn abs() {}").unwrap();

        let unrelated_root = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        let args = serde_json::json!({
            "paths": [abs_file.to_str().unwrap()],
            "mode": "full",
            "root": unrelated_root.path().to_str().unwrap()
        });
        let result = tool_read(&args, &cache, false, &Config::default()).unwrap();
        assert!(
            result.contains("fn abs()"),
            "absolute path must resolve independently of root, got: {result}"
        );
    }

    #[test]
    fn no_root_reads_absolute_path_unchanged() {
        // Omitting root must behave identically to before #78: absolute paths
        // resolve as-is regardless of whether root is set or not.
        let tmp = tempfile::tempdir().unwrap();
        let abs_file = tmp.path().join("check.rs");
        std::fs::write(&abs_file, "fn check() {}").unwrap();

        let cache = OutlineCache::new();
        let args = serde_json::json!({
            "paths": [abs_file.to_str().unwrap()],
            "mode": "full"
        });
        let result = tool_read(&args, &cache, false, &Config::default()).unwrap();
        assert!(
            result.contains("fn check()"),
            "no-root regression: absolute path must be readable without root, got: {result}"
        );
    }

    #[test]
    fn relative_path_no_root_errors() {
        // WHY: a relative path + no root silently resolved against the frozen
        // server cwd before this spec — the worktree bug. It must now refuse
        // with a message naming the path and the absolute-root escape hatch.
        let cache = OutlineCache::new();
        let args = serde_json::json!({ "paths": ["src/foo.rs"], "mode": "full" });
        let err = tool_read(&args, &cache, false, &Config::default()).unwrap_err();
        assert!(
            err.contains("src/foo.rs") && err.contains("root"),
            "relative path without root must refuse with an actionable message: {err}"
        );
    }

    /// A JS file with one function per line: its outline is nearly as long
    /// as the file, and both are far over the default budget.
    fn write_dense_js(dir: &Path, name: &str) -> PathBuf {
        let function = |i| {
            format!(
                "export function functionNumber{i:05}(alpha, beta) {{ return alpha + beta; }}\n"
            )
        };
        let functions: String = (0..6000).map(function).collect();
        write_js_importing(dir, name, &["helper"], &functions)
    }

    /// `functions` as a JS file that imports one function from each of `helpers`,
    /// written beside it as `<helper>.js`.
    fn write_js_importing(dir: &Path, name: &str, helpers: &[&str], functions: &str) -> PathBuf {
        let mut src = String::new();
        for helper in helpers {
            let _ = writeln!(src, "import {{ {helper} }} from './{helper}';");
            std::fs::write(
                dir.join(format!("{helper}.js")),
                format!("export function {helper}() {{}}\n"),
            )
            .unwrap();
        }
        src.push_str(functions);
        let path = dir.join(name);
        std::fs::write(&path, src).unwrap();
        path
    }

    fn read_args(args: &Value) -> String {
        tool_read(args, &OutlineCache::new(), false, &Config::default()).unwrap()
    }

    /// With no `budget`, the read skipped the outline fit: the full view
    /// came back and the default cap cut it after the first functions,
    /// hiding the rest. It reads like an explicit default budget now.
    #[test]
    fn tool_read_without_a_budget_fits_the_outline_to_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_dense_js(dir.path(), "dense.js");
        let path = path.to_str().unwrap();
        let implicit = read_args(&serde_json::json!({ "path": path }));
        let explicit = read_args(&serde_json::json!({
            "path": path,
            "budget": crate::fit::DEFAULT_BUDGET,
        }));
        assert_eq!(implicit, explicit);
        assert!(implicit.contains("[outline]"), "{}", &implicit[..200]);
    }

    /// A whole file far over the default budget, read with no `budget`, is
    /// cut there.
    #[test]
    fn tool_read_without_a_budget_caps_a_full_read_at_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        let oversized = "filler content that repeats and repeats\n".repeat(20_000);
        std::fs::write(&path, &oversized).unwrap();
        let out = read_args(&serde_json::json!({ "path": path.to_str().unwrap(), "full": true }));
        assert!(
            out.len() < oversized.len(),
            "not cut below the default budget"
        );
        assert!(out.contains("... truncated"), "{}", tail(&out));
    }

    /// The `> Related:` line took its room out of the outline's. A cut
    /// outline has all of the budget, and ends with what it leaves out.
    #[test]
    fn tool_read_related_line_takes_no_entry_of_an_outline() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_dense_js(dir.path(), "dense.js");
        let out = read_args(&serde_json::json!({
            "path": path.to_str().unwrap(),
            "budget": 24_000,
        }));
        let last = out.lines().last().unwrap();
        assert!(
            last.contains(" left out (budget: 24000)."),
            "{}",
            tail(&out)
        );
        let tokens = crate::types::estimate_tokens(out.len() as u64);
        assert!((23_980..=24_000).contains(&tokens), "{tokens} tokens");
    }

    /// The `> Related:` line named the first eight local imports and said
    /// nothing of the rest, so a file with twelve read as one with eight.
    #[test]
    fn tool_read_related_line_counts_the_imports_it_leaves_out() {
        let related_line = |helpers: &[&str]| {
            let dir = tempfile::tempdir().unwrap();
            let function = format!(
                "export function run() {{\n{}}}\n",
                "  go();\n".repeat(4_000)
            );
            let path = write_js_importing(dir.path(), "long.js", helpers, &function);
            let out = read_args(&serde_json::json!({ "path": path.to_str().unwrap() }));
            let names = |shown: &[&str]| {
                shown
                    .iter()
                    .map(|h| shown::path(&dir.path().join(format!("{h}.js"))).to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let line = out
                .lines()
                .find(|l| l.starts_with("> Related: "))
                .unwrap_or_else(|| panic!("no Related line: {}", tail(&out)))
                .to_string();
            (line, names(&helpers[..helpers.len().min(8)]))
        };
        let helpers: Vec<String> = (0..12).map(|i| format!("helper{i:02}")).collect();
        let helpers: Vec<&str> = helpers.iter().map(String::as_str).collect();

        let (line, shown) = related_line(&helpers);
        assert_eq!(line, format!("> Related: {shown}, and 4 more"));

        let (line, shown) = related_line(&helpers[..8]);
        assert_eq!(line, format!("> Related: {shown}"));
    }

    #[test]
    fn tool_read_batch_with_the_largest_timeout_reads_both_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn first() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn second() {}\n").unwrap();
        let args = serde_json::json!({ "root": dir.path(), "paths": ["a.rs", "b.rs"] });
        let config =
            Config::from_env(|name| (name == "TILTH_BATCH_TIMEOUT").then(|| u64::MAX.to_string()));
        let out = tool_read(&args, &OutlineCache::new(), false, &config).unwrap();
        assert!(out.contains("fn first()"), "{out}");
        assert!(out.contains("fn second()"), "{out}");
    }

    /// A batch gave each file the whole budget, so the first big file used
    /// it up and the next was cut off. Each ends with what it leaves out of
    /// the budget of the call, whatever its share of it.
    #[test]
    fn tool_read_batch_shares_the_budget_between_files() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_dense_js(dir.path(), "a.js");
        let b = write_dense_js(dir.path(), "b.js");
        let out = read_args(&serde_json::json!({
            "paths": [a.to_str().unwrap(), b.to_str().unwrap()],
        }));
        assert!(out.contains("b.js"), "{}", tail(&out));
        let left = " entries, all signatures and docs left out (budget: 24000). ";
        assert_eq!(out.matches(left).count(), 2, "{}", tail(&out));
        assert_eq!(out.matches("... truncated").count(), 2, "{}", tail(&out));
    }

    /// Each file in a batch got an equal share of the budget up front, so a
    /// 5k-token file next to nine small ones came back outlined although
    /// the whole batch is about 6k tokens. A batch that fits keeps every
    /// file as a lone read shows it.
    #[test]
    fn tool_read_batch_keeps_files_whole_when_the_batch_fits() {
        let dir = tempfile::tempdir().unwrap();
        let mut big = String::new();
        for i in 0..240 {
            let _ = writeln!(
                big,
                "export function handler{i:03}(request, response) {{ return response.send(request.body); }}"
            );
        }
        std::fs::write(dir.path().join("big.js"), &big).unwrap();
        let big_tokens = crate::types::estimate_tokens(big.len() as u64);
        assert!((4_500..6_000).contains(&big_tokens), "{big_tokens} tokens");
        let mut paths = vec![dir.path().join("big.js")];
        for i in 0..9 {
            let path = dir.path().join(format!("small{i}.js"));
            std::fs::write(&path, format!("export const value{i} = {i};\n").repeat(20)).unwrap();
            paths.push(path);
        }
        let names: Vec<&str> = paths.iter().map(|p| p.to_str().unwrap()).collect();
        let out = read_args(&serde_json::json!({ "paths": names }));
        for path in &names {
            let alone = read_args(&serde_json::json!({ "path": path }));
            assert!(
                out.contains(&alone),
                "{path} changed in the batch:\n{}",
                tail(&out)
            );
        }
    }

    /// Over the budget, the biggest files shrink first and the small ones
    /// stay whole.
    #[test]
    fn tool_read_batch_over_the_budget_shrinks_the_biggest_file_first() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_dense_js(dir.path(), "a.js");
        let small = dir.path().join("small.js");
        std::fs::write(&small, "export const answer = 42;\n").unwrap();
        let out = read_args(&serde_json::json!({
            "paths": [a.to_str().unwrap(), small.to_str().unwrap()],
        }));
        let alone = read_args(&serde_json::json!({ "path": small.to_str().unwrap() }));
        assert!(out.contains(&alone), "{}", tail(&out));
        assert_eq!(out.matches("... truncated").count(), 1, "{}", tail(&out));
        let tokens = crate::types::estimate_tokens(out.len() as u64);
        assert!(tokens <= crate::fit::DEFAULT_BUDGET, "{tokens} tokens");
    }

    /// `sections` with no budget had no cap at all. They share the default
    /// now.
    #[test]
    fn tool_read_sections_without_a_budget_stay_under_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_dense_js(dir.path(), "dense.js");
        let out = read_args(&serde_json::json!({
            "path": path.to_str().unwrap(),
            "sections": ["1-3000", "3001-6000"],
        }));
        let tokens = crate::types::estimate_tokens(out.len() as u64);
        assert!(tokens <= crate::fit::DEFAULT_BUDGET, "{tokens} tokens");
    }

    /// A `path` beside `paths` was dropped without a word: the call read
    /// the files of `paths` and never said the other was left out.
    #[test]
    fn tool_read_refuses_path_with_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn one() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn two() {}\n").unwrap();
        let args = serde_json::json!({ "root": dir.path(), "path": "a.rs", "paths": ["b.rs"] });
        let err = tool_read(&args, &OutlineCache::new(), false, &Config::default())
            .expect_err("path with paths must be refused");
        assert!(err.contains("`path`") && err.contains("`paths`"), "{err}");

        // Arguments that name nothing are not a conflict.
        let args = serde_json::json!({
            "root": dir.path(), "paths": ["b.rs"], "path": "", "section": "", "sections": [],
        });
        let out = tool_read(&args, &OutlineCache::new(), false, &Config::default()).unwrap();
        assert!(out.contains("fn two()"), "{out}");
    }

    /// `paths` with `section` or `sections` read every file whole and said
    /// nothing, so a caller who asked for two lines got every line. The pair
    /// is refused, by a message that names both arguments, for a line range
    /// and a heading alike.
    #[test]
    fn tool_read_refuses_paths_with_a_section() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn one() {}\nfn two() {}\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# Top\ntext\n").unwrap();
        let cases = [
            ("section", serde_json::json!("2-3")),
            ("section", serde_json::json!("# Top")),
            ("sections", serde_json::json!(["1-1", "2-2"])),
            ("sections", serde_json::json!(["# Top"])),
        ];
        for (name, value) in cases {
            let mut args = serde_json::json!({ "root": dir.path(), "paths": ["a.rs", "b.md"] });
            args[name] = value;
            let err = tool_read(&args, &OutlineCache::new(), false, &Config::default())
                .expect_err("paths with a section must be refused");
            assert!(
                err.contains("`paths`") && err.contains(&format!("`{name}`")),
                "{name}: {err}"
            );
        }
    }

    /// What an agent reads when a read call is wrong, word for word.
    #[test]
    fn tool_read_refusals_say_exactly_what_is_wrong() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn one() {}\n").unwrap();
        let root = dir.path();
        let names = |n: usize| (0..n).map(|i| format!("{i}.rs")).collect::<Vec<_>>();
        let cases = [
            (
                serde_json::json!({ "root": root, "path": "a.rs", "section": "1", "sections": ["1"] }),
                "provide either section (single) or sections (array), not both",
            ),
            (
                serde_json::json!({ "root": root, "paths": names(21) }),
                "batch read limited to 20 files (got 21)",
            ),
            (
                serde_json::json!({ "root": root, "path": "a.rs", "paths": ["a.rs"] }),
                "`path` cannot be combined with `paths`: put every file in `paths`.",
            ),
            (
                serde_json::json!({ "root": root, "paths": ["a.rs"], "sections": ["1"] }),
                "`paths` cannot be combined with `sections`: a section names lines of one file. \
                 Read each file with its own `path` and `section`, or several ranges of one \
                 file with `path` and `sections`.",
            ),
            (
                serde_json::json!({ "root": root, "path": "a.rs", "sections": names(21) }),
                "sections limited to 20 per call (got 21)",
            ),
            (
                serde_json::json!({ "root": root }),
                "missing required parameter: path (or use paths for batch read)",
            ),
        ];
        for (args, refusal) in cases {
            let err = tool_read(&args, &OutlineCache::new(), false, &Config::default());
            assert_eq!(err.unwrap_err(), refusal, "{args}");
        }
    }

    fn tail(out: &str) -> &str {
        &out[out.floor_char_boundary(out.len().saturating_sub(400))..]
    }
}
