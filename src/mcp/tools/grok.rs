use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::config::Config;
use tilth_core::index::bloom::BloomFilterCache;

use super::args::Args;
use super::resolve_scope;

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
    config: &Config,
    server_root: Option<&Path>,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?;
    let (scope, scope_warning) = resolve_scope(
        request.scope,
        request.root,
        server_root,
        crate::FileScopeHint::Directory,
        config.walk,
    )?;
    let caps = if request.full {
        crate::search::grok::GrokCaps::full()
    } else {
        crate::search::grok::GrokCaps::default()
    };

    let result = crate::search::grok::grok(request.target, &scope, bloom, caps, config)
        .map_err(|e| e.to_string())?;
    Ok(crate::search::grok::format_grok_within(
        &result,
        &scope,
        &scope_warning.unwrap_or_default(),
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
        let capped = tool_grok(&args, &bloom, &config, Some(dir.path())).unwrap();
        let caps = crate::search::grok::GrokCaps::full();
        let result = crate::search::grok::grok("huge", dir.path(), &bloom, caps, &config).unwrap();
        let full = crate::search::grok::format_grok(&result, dir.path());
        super::super::assert_fitted(&capped, &full);
        assert!(capped.contains("\n## callers (1)\n"), "{capped:.400}");
    }

    /// #195: a file passed as `scope` used to fall back to the whole root.
    /// `tilth_grok` has no glob parameter, so the hint names only the directory.
    #[test]
    fn file_scope_with_root_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/x.py"), "def needle():\n    pass\n").unwrap();
        let args = serde_json::json!({
            "target": "needle",
            "scope": "src/x.py",
            "root": tmp.path().to_str().unwrap(),
        });
        let bloom = Arc::new(BloomFilterCache::new());
        let err = tool_grok(&args, &bloom, &Config::default(), None)
            .expect_err("a file scope must be refused, not widened to root");
        assert!(
            err.contains("scope \"src/x.py\" is a file")
                && err.contains("scope to its directory (\"src\")"),
            "refusal must name the file and its directory: {err}"
        );
        assert!(
            !err.contains("glob"),
            "tilth_grok has no glob parameter to suggest: {err}"
        );
    }
}
