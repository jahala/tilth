//! Pinned answers of `tilth_grok` and the CLI's grok on a small checkout.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{json, Value};
use tilth_core::canonical;
use tilth_core::search::walk::{Walk, WalkConfig};

use super::{assert_pinned, tool_answer, write_files};
use crate::config::Config;

/// Every pinned grok call: what it reaches, and the call's arguments.
fn pins() -> Vec<(&'static str, Value)> {
    vec![
        ("ambiguous", json!({"target": "render"})),
        ("delegate", json!({"target": "wrapper"})),
        ("by_name", json!({"target": "ping"})),
        ("skipped", json!({"target": "flush"})),
        (
            "scope_warning",
            json!({"target": "compute", "scope": "clac"}),
        ),
        ("full", json!({"target": "compute", "full": true})),
        // Fault, named in #585: the 24,000-token cap keeps as many lines of
        // each section, so `## callers (50 of 60)` stands over 30 callers,
        // its "... and 40 more" counts lines, and the body loses its tail.
        ("cap", json!({"target": "huge", "full": true})),
    ]
}

pub(super) fn names() -> impl Iterator<Item = String> {
    pins()
        .into_iter()
        .map(|(what, _)| format!("grok_{what}"))
        .chain(["grok_cli".to_owned()])
}

/// `compute`, called by a thin `wrapper` and seven jobs; two `render`s; a
/// method `ping` called on a value of unknown type; a `flush` that a file
/// over the size limit names; and `huge`, a JavaScript function of 300
/// lines of 4-byte characters with 60 callers.
fn checkout(root: &Path) {
    write_files(
        root,
        &[
            ("calc/__init__.py", b""),
            (
                "calc/core.py",
                b"def compute(x):\n    y = x * 2\n    return y + 1\n",
            ),
            (
                "calc/wrap.py",
                b"from calc.core import compute\n\n\ndef wrapper(x):\n    return compute(x)\n",
            ),
            ("views/a.py", b"def render(page):\n    return page\n"),
            (
                "views/b.py",
                b"def render(page, theme):\n    return theme\n",
            ),
            (
                "net/ping.py",
                b"class Pinger:\n    def ping(self, host):\n        return host\n",
            ),
            (
                "net/check.py",
                b"def check(pinger, host):\n    return pinger.ping(host)\n",
            ),
            ("store/flush.py", b"def flush(buffer):\n    return buffer\n"),
        ],
    );
    for i in 0..7 {
        let job =
            format!("from calc.core import compute\n\n\ndef job_{i}():\n    return compute({i})\n");
        write_files(root, &[(&format!("jobs/job_{i}.py"), job.as_bytes())]);
    }
    let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
    let big = "flush(buffer)\n".repeat(limit / 14 + 1);
    write_files(root, &[("store/big.py", big.as_bytes())]);
    let wide = "𝄞".repeat(400);
    let mut huge = String::from("function huge(a) {\n");
    for i in 0..300 {
        writeln!(huge, "  const v{i} = \"{wide}\";").unwrap();
    }
    huge.push_str("  return a;\n}\n");
    write_files(root, &[("web/huge.js", huge.as_bytes())]);
    for i in 0..60 {
        let caller = format!("function use{i}() {{\n  return huge({i});\n}}\n");
        write_files(root, &[(&format!("web/use_{i:02}.js"), caller.as_bytes())]);
    }
}

#[test]
fn grok_answers_match_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    checkout(&root);
    let config = Config::default();
    let walk = Walk::new(&root, WalkConfig::default());
    let cli = crate::run_grok("compute", walk, false, &config).unwrap();
    assert_pinned(
        pins()
            .into_iter()
            .map(|(what, mut args)| {
                args["root"] = json!(root);
                (
                    format!("grok_{what}"),
                    tool_answer("tilth_grok", &args, &root, false),
                )
            })
            .chain([("grok_cli".to_owned(), cli)]),
    );
}
