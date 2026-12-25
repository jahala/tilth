//! Pinned answers of `tilth_read` over its budget, and of the CLI's read to
//! a terminal and to a pipe, on the spec tree; and two reads of files unlike
//! any it holds.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::json;
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::{canonical, shown};
use tilth_core::{Walk, WalkConfig};

use super::{Pin, assert_pinned, tool, tool_answer, write_files};
use crate::search::Kind;
use crate::search::spec_tests::{Query, Tree, cli};

/// Every pinned `tilth_read` call.
fn pins() -> Vec<Pin> {
    let read = |what, args| tool(what, "tilth_read", args);
    let batch = |budget: u64| {
        json!({
            "paths": ["core/engine.rs", "docs/guide.md", "core/context.rs", "core/router.rs"],
            "budget": budget,
        })
    };
    vec![
        // Not even the headers fit: the last line names the files left out.
        read("batch_budget200", batch(200)),
        read("batch_budget800", batch(800)),
        read(
            "batch_missing",
            json!({"paths": ["core/context.rs", "core/contxt.rs"]}),
        ),
        read(
            "sections_overflow",
            json!({"path": "core/engine.rs", "sections": ["1-100", "110-112", "128-131"], "budget": 300}),
        ),
        read(
            "full_budget200",
            json!({"path": "core/engine.rs", "full": true, "budget": 200}),
        ),
        read(
            "signature_budget85",
            json!({"path": "core/engine.rs", "mode": "signature", "budget": 85}),
        ),
        read(
            "signature_budget92",
            json!({"path": "core/engine.rs", "mode": "signature", "budget": 92}),
        ),
        read(
            "stripped_budget200",
            json!({"path": "core/engine.rs", "mode": "stripped", "budget": 200}),
        ),
        // The header and the closing line, over the budget.
        read(
            "outline_budget60",
            json!({"path": "docs/guide.md", "budget": 60}),
        ),
        // The hint naming the related files fits under neither outline.
        read(
            "related_budget100",
            json!({"path": "jobs/report.py", "budget": 100}),
        ),
        read(
            "related_budget160",
            json!({"path": "jobs/report.py", "budget": 160}),
        ),
    ]
}

/// The CLI's reads: an outlined file to a terminal, and a file piped with a
/// budget, which reads it whole and cuts it.
const CLI: [&str; 2] = ["read_cli_terminal", "read_cli_piped_budget400"];

/// The read of a test file too long to show whole: its suites and cases,
/// the one view no read of the spec tree shows.
const TEST_FILE: &str = "read_test_file";

/// An outline over its budget by its docs alone. In the spec tree the docs are
/// shorter than the words that say they are left out.
const SIGNATURES: &str = "read_outline_signatures";

pub(super) fn names() -> impl Iterator<Item = String> {
    pins()
        .into_iter()
        .map(|pin| pin.name())
        .chain(CLI.map(str::to_owned))
        .chain([TEST_FILE, SIGNATURES].map(str::to_owned))
}

/// What the CLI prints for `tilth jobs/report.py` to a terminal: no flag
/// reads it whole.
fn terminal(tree: &Tree) -> String {
    let walk = Walk::new(&tree.scope, WalkConfig::default());
    let flags = crate::Flags::default();
    crate::run("jobs/report.py", walk, flags, &OutlineCache::new()).unwrap()
}

/// What `tilth_read` answers for a test file of three suites of four cases.
fn test_file() -> String {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    let mut spec = String::from("import { greet } from \"./greet\";\n");
    for suite in 0..3 {
        writeln!(spec, "\ndescribe(\"suite {suite}\", () => {{").unwrap();
        for case in 0..4 {
            writeln!(spec, "  it(\"greets case {case}\", () => {{").unwrap();
            for k in 0..60 {
                writeln!(spec, "    expect(greet(\"n{k}\")).toBe(\"hello n{k}\");").unwrap();
            }
            spec.push_str("  });\n");
        }
        spec.push_str("});\n");
    }
    write_files(&root, &[("web/greet.test.ts", spec.as_bytes())]);
    let args = json!({"path": "web/greet.test.ts", "root": root});
    tool_answer("tilth_read", &args, &root, false).replace(&shown::path(&root).to_string(), "TREE")
}

/// What `tilth_read` answers in a budget for four long functions, each with a
/// doc.
fn documented() -> String {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    let mut source = String::new();
    for name in ["opens", "reads", "writes", "closes"] {
        writeln!(
            source,
            "/// Takes the queue, {name} it, and gives back what is in it."
        )
        .unwrap();
        writeln!(source, "pub fn {name}(queue: &mut Queue) -> usize {{").unwrap();
        source.push_str(&"    queue.step();\n".repeat(300));
        source.push_str("}\n");
    }
    write_files(&root, &[("queue.rs", source.as_bytes())]);
    let args = json!({"path": "queue.rs", "root": root, "budget": 150});
    tool_answer("tilth_read", &args, &root, false).replace(&shown::path(&root).to_string(), "TREE")
}

#[test]
fn read_answers_match_their_files() {
    let tree = Tree::new();
    let piped = cli(
        Query::new("core/engine.rs", Kind::Symbol),
        &tree.scope,
        0,
        Some(400),
    );
    let tree_path = shown::path(&tree.scope).to_string();
    let cli = [terminal(&tree), piped].map(|text| text.replace(&tree_path, "TREE"));
    assert_pinned(
        pins()
            .iter()
            .map(|pin| (pin.name(), pin.answer(&tree)))
            .chain(CLI.map(str::to_owned).into_iter().zip(cli))
            .chain([
                (TEST_FILE.to_owned(), test_file()),
                (SIGNATURES.to_owned(), documented()),
            ]),
    );
}

/// A tree with a file of every kind a read shows: code small and large,
/// Markdown, a log, structured data, an empty file, a binary, a generated
/// file and a directory.
fn every_kind(root: &Path) {
    let mut big = String::from("import { helper } from \"./helper\";\n");
    for i in 0..1_500 {
        writeln!(
            big,
            "/** Adds {i}. */\nexport function add{i}(a, b) {{ return a + b + {i}; }}"
        )
        .unwrap();
    }
    let mut log = String::new();
    for i in 0..3_000 {
        writeln!(log, "2026-12-21T12:00:00 INFO request {i} served").unwrap();
    }
    let mut keys = String::new();
    for i in 0..2_000 {
        writeln!(keys, "key{i}: value {i}").unwrap();
    }
    let small = "// A comment.\nfn one() {\n    dbg!(1);\n}\n\nfn two() {}\n";
    write_files(
        root,
        &[
            ("big.js", big.as_bytes()),
            ("helper.js", b"export function helper() {}\n"),
            ("small.rs", small.as_bytes()),
            (
                "guide.md",
                b"# Guide\n\n## Install\n\nRun it.\n\n## Use\n\nCall it.\n",
            ),
            ("app.log", log.as_bytes()),
            ("config.yaml", keys.as_bytes()),
            ("empty.txt", b""),
            ("blob.bin", b"ab\0cd"),
            ("Cargo.lock", b"# generated\n[[package]]\nname = \"x\"\n"),
            ("sub/inner.rs", b"fn inner() {}\n"),
        ],
    );
}

/// Every kind of read answer prints the same text, at each budget, after
/// the tree it was read from is deleted: the printer reads nothing.
#[test]
fn a_read_answer_prints_the_same_after_its_tree_is_gone() {
    use crate::read::{self, Related, Request, Show, View};
    use std::path::PathBuf;

    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    every_kind(&root);
    let one = |path: &str, show: Show, budget: Option<u64>| Request::One {
        path: root.join(path),
        show,
        budget,
    };
    let view = |view: View, related: Related| Show::View { view, related };
    let auto = View::Auto { anchors: false };
    let full = View::Full {
        cap: 50_000,
        anchors: false,
    };
    let mut requests = Vec::new();
    for budget in [None, Some(60), Some(300), Some(3_000)] {
        for path in [
            "big.js",
            "small.rs",
            "guide.md",
            "app.log",
            "config.yaml",
            "empty.txt",
        ] {
            for v in [auto, full, View::Signature, View::Stripped] {
                requests.push(one(path, view(v, Related::AsRead), budget));
            }
        }
        requests.push(one(
            "big.js",
            view(auto, Related::RelativeTo(root.clone())),
            budget,
        ));
        let range = |range: &str| Show::Section {
            range: range.into(),
            anchors: false,
        };
        requests.push(one("guide.md", range("## Install"), budget));
        let ranges = Show::Sections {
            ranges: vec!["1-40".into(), "90-95".into()],
            anchors: false,
        };
        requests.push(one("big.js", ranges, budget));
        let paths: Vec<PathBuf> = [
            "big.js",
            "small.rs",
            "blob.bin",
            "Cargo.lock",
            "sub",
            "missing.rs",
        ]
        .map(|path| root.join(path))
        .to_vec();
        for v in [View::Auto { anchors: true }, View::Stripped] {
            requests.push(Request::Batch {
                paths: paths.clone(),
                view: v,
                budget,
                deadline: None,
            });
        }
    }
    let cache = OutlineCache::new();
    let answers: Vec<read::Answer> = requests
        .iter()
        .map(|request| read::answer(request, &cache).unwrap())
        .collect();
    let before: Vec<String> = answers.iter().map(read::print).collect();
    for shown in [
        "[outline]",
        "[keys]",
        "[signature]",
        "[stripped]",
        "[section]",
        "[empty]",
        "[generated — skipped]",
        "(binary, ",
        "> Related: ",
        "─── lines 90-95 ───",
        "missing.rs — error: ",
        "inner.rs",
    ] {
        assert!(
            before.iter().any(|text| text.contains(shown)),
            "no answer holds {shown:?}"
        );
    }
    dir.close().unwrap();
    assert!(!root.exists());
    assert_eq!(answers.iter().map(read::print).collect::<Vec<_>>(), before);
}
