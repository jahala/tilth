use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::config::Config;
use tilth_core::index::bloom::BloomFilterCache;
use tilth_core::WalkConfig;

use super::args::Args;
use crate::scope;

/// What a `tilth_grok` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    target: &'a str,
    scope: Option<&'a str>,
    root: Option<&'a Path>,
    full: bool,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            target: args
                .string("target")?
                .ok_or("missing required parameter: target")?,
            scope: args.string("scope")?,
            root: args.string("root")?.map(Path::new),
            full: args.boolean("full")?.unwrap_or(false),
        })
    }
}

pub(in crate::mcp) fn tool_grok(
    args: &Value,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig<'_>,
    config: &Config,
    server_root: Option<&Path>,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?;
    let (scope, fallback) = scope::mcp(request.scope, request.root, server_root, walk)?;
    let walk = scope.walk(None, walk)?;
    let caps = if request.full {
        crate::search::grok::GrokCaps::full()
    } else {
        crate::search::grok::GrokCaps::default()
    };

    let result = crate::search::grok::grok(request.target, walk, bloom, caps, config)
        .map_err(|e| e.to_string())?;
    Ok(crate::search::grok::format_grok_within(
        &result,
        walk.scope,
        &fallback.map(|f| f.to_string()).unwrap_or_default(),
        crate::budget::DEFAULT_BUDGET,
    ))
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
        let capped = tool_grok(&args, &bloom, config.walk, &config, Some(dir.path())).unwrap();
        let caps = crate::search::grok::GrokCaps::full();
        let result = crate::search::grok::grok(
            "huge",
            tilth_core::Walk::new(dir.path(), config.walk),
            &bloom,
            caps,
            &config,
        )
        .unwrap();
        let full = crate::search::grok::format_grok(&result, dir.path());
        super::super::assert_fitted(&capped, &full);
        assert!(capped.contains("\n## callers (1)\n"), "{capped:.400}");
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
