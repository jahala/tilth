//! `tilth_grok`'s door: reads a call's arguments, and hands them on as a
//! request to `grok`.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::config::Config;
use tilth_core::{BloomFilterCache, WalkConfig};

use super::args::Args;
use crate::grok;
use crate::scope::{self, ServerRoot};

/// What a `tilth_grok` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    target: &'a str,
    scope: Option<&'a str>,
    root: Option<&'a Path>,
    full: bool,
    budget: Option<u64>,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            target: args
                .string("target")?
                .ok_or("missing required parameter: target")?,
            scope: args.string("scope")?,
            root: args.root()?,
            full: args.boolean("full")?.unwrap_or(false),
            budget: args.whole_number("budget", 1)?,
        })
    }
}

pub(in crate::mcp) fn tool_grok(
    args: &Value,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig<'_>,
    config: &Config,
    server_root: Option<&ServerRoot>,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?;
    let (scope, fallback) =
        scope::mcp(request.scope, request.root, server_root, walk).map_err(|e| e.to_string())?;
    grok::grok(
        &grok::Request {
            target: request.target.to_owned(),
            scope,
            fallback,
            full: request.full,
            budget: request.budget,
        },
        bloom,
        walk,
        config,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    /// #422: the body cap counts lines, not bytes, so a function of long
    /// lines in a file under the size gate answered with ~96,000 tokens. A
    /// line longer than the line width now shows its start, but a window
    /// counts characters, so a body of lines of multi-byte text within the
    /// width can still pass the cap. With no `budget` it fits the default
    /// cap, keeps whole lines and says what it left out.
    #[test]
    fn grok_without_budget_fits_the_default_cap() {
        let dir = tempfile::tempdir().unwrap();
        let long = "日".repeat(300);
        let mut src = String::from("// a\n// b\nfunction huge(a) {\n");
        for i in 0..150 {
            let _ = writeln!(src, "  const v{i} = \"{long}\";");
        }
        src.push_str("  return a;\n}\nfunction caller() { return huge(1); }\n");
        std::fs::write(dir.path().join("big.js"), src).unwrap();
        let args = serde_json::json!({ "target": "huge", "full": true });
        let bloom = Arc::new(BloomFilterCache::new());
        let config = Config::default();
        let capped = tool_grok(
            &args,
            &bloom,
            config.walk,
            &config,
            Some(&ServerRoot::named(dir.path())),
        )
        .unwrap();
        let request = grok::Request {
            target: "huge".to_owned(),
            scope: scope::Scope::Dir(dir.path().to_path_buf()),
            fallback: None,
            full: true,
            budget: Some(u64::MAX),
        };
        let full = grok::grok(&request, &bloom, config.walk, &config).unwrap();
        super::super::assert_fitted(&capped, &full);
        assert!(capped.contains("\n## callers (1)\n"), "{capped:.400}");
    }

    #[test]
    fn a_grok_fits_the_budget_of_its_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut src = String::from("function big() {\n");
        for i in 0..50 {
            let _ = writeln!(src, "  const v{i} = {i};");
        }
        std::fs::write(dir.path().join("big.js"), src + "}\n").unwrap();
        let args = serde_json::json!({ "target": "big", "budget": 100 });
        let config = Config::default();
        let bloom = Arc::new(BloomFilterCache::new());
        let out = tool_grok(
            &args,
            &bloom,
            config.walk,
            &config,
            Some(&ServerRoot::named(dir.path())),
        )
        .unwrap();
        assert!(crate::fit::fits(&out, 100), "{out}");
        assert!(out.contains(" left out (budget: 100). "), "{out}");
    }

    /// #515: a file as `scope` groks the target defined in that file, and
    /// its callers within it. It used to be refused; before that (#195) it
    /// fell back to the whole root.
    #[test]
    fn file_scope_resolves_the_target_in_that_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        for name in ["x.py", "y.py"] {
            std::fs::write(
                tmp.path().join("src").join(name),
                "def needle():\n    pass\n\nneedle()\n",
            )
            .unwrap();
        }
        let bloom = Arc::new(BloomFilterCache::new());
        for name in ["x.py", "y.py"] {
            let args = serde_json::json!({
                "target": "needle",
                "scope": format!("src/{name}"),
                "root": tmp.path().to_str().unwrap(),
            });
            let out = tool_grok(
                &args,
                &bloom,
                WalkConfig::default(),
                &Config::default(),
                None,
            )
            .unwrap();
            assert!(
                out.starts_with(&format!("# grok: needle [{name}:1]")),
                "{out}"
            );
            assert!(!out.contains("ambiguous"), "{out}");
            let other = if name == "x.py" { "y.py" } else { "x.py" };
            assert!(!out.contains(other), "{out}");
        }
    }
}
