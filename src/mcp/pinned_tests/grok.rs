//! Pinned answers of `tilth_grok` and the CLI's grok on a small checkout.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};
use tilth_core::program::canonical;
use tilth_core::{BloomFilterCache, WalkConfig};

use super::{assert_pinned, tool_answer, write_files};
use crate::config::Config;
use crate::grok::{self, answer::Answer, print::print};
use crate::scope::{self, Scope};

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
        // Over the default budget, with rows past the caps too.
        ("cap", json!({"target": "huge", "full": true})),
        ("budget200", json!({"target": "settle", "budget": 200})),
        ("budget400", json!({"target": "settle", "budget": 400})),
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
/// over the size limit names; `settle`, with rows in every section and a
/// body of 70 lines; and `huge`, a JavaScript function of 300 lines of
/// 4-byte characters with 60 callers.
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
    let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
    let big = "flush(buffer)\n".repeat(limit / 14 + 1);
    write_files(root, &[("store/big.py", big.as_bytes())]);
    let mut settle = String::from(
        "def opened(book):\n    return book\n\n\ndef closed(book):\n    return book\n\n\ndef settle(book):\n    total = opened(book)\n",
    );
    for i in 0..67 {
        writeln!(settle, "    total += book[{i}]").unwrap();
    }
    settle.push_str("    return closed(total)\n");
    let calls = |what: &str| -> String {
        (0..4).fold("from books.settle import settle\n".to_owned(), |text, i| {
            format!("{text}\n\ndef {what}_{i}(book):\n    settle(book)\n")
        })
    };
    write_files(
        root,
        &[
            ("books/settle.py", settle.as_bytes()),
            ("books/days.py", calls("day").as_bytes()),
            ("tests/test_settle.py", calls("test_settle").as_bytes()),
        ],
    );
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
    let cli = grok::grok(
        &request(&root, "compute", false),
        &BloomFilterCache::new(),
        WalkConfig::default(),
        &Config::default(),
    )
    .unwrap();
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

/// The question the CLI asks about `target` in the checkout at `root`, with
/// no budget.
fn request(root: &Path, target: &str, full: bool) -> grok::Request {
    grok::Request {
        target: target.to_owned(),
        scope: Scope::Dir(root.to_path_buf()),
        fallback: None,
        full,
        budget: None,
    }
}

/// An answer prints the same text, whole and fitted, with and without the
/// scope note, after the checkout it was read from is deleted: the printer
/// reads nothing.
#[test]
fn a_grok_answer_prints_the_same_after_its_checkout_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    checkout(&root);
    let walk = WalkConfig::default();
    let config = Config::default();
    let (_, fallback) = scope::mcp(Some("clac"), Some(&root), None, walk).unwrap();
    let answers: Vec<Answer> = [
        ("render", false),
        ("wrapper", false),
        ("ping", false),
        ("flush", false),
        ("compute", true),
        ("huge", true),
    ]
    .into_iter()
    .map(|(target, full)| {
        let request = request(&root, target, full);
        grok::answer(&request, &BloomFilterCache::new(), walk, &config).unwrap()
    })
    .collect();
    let mut requests = [None, fallback].map(|fallback| grok::Request {
        fallback,
        ..request(&root, "", false)
    });
    let mut print_all = || {
        let mut prints = Vec::new();
        for budget in [Some(u64::MAX), None, Some(400), Some(60)] {
            for request in &mut requests {
                request.budget = budget;
                prints.extend(answers.iter().map(|answer| print(answer, request)));
            }
        }
        prints
    };
    let before = print_all();
    for read in [
        "> ambiguous:",
        "## delegate body",
        "> By name: what a call of `ping`",
        "was not searched: store/big.py",
        "scope \"clac\"",
        "left out (budget: 24000)",
    ] {
        assert!(
            before.iter().any(|text| text.contains(read)),
            "no answer holds {read:?}"
        );
    }
    dir.close().unwrap();
    assert!(!root.exists());
    assert_eq!(print_all(), before);
}
