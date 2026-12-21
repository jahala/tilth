//! Pinned answers of `tilth_diff` in every mode, on a repository the test
//! builds with fixed dates, so each commit has the same hash everywhere.

use std::path::Path;

use serde_json::{json, Value};
use tilth_core::{canonical, shown};

use super::{assert_pinned, tool_answer};
use crate::git::tests::{git, git_stderr, repo};

/// Every pinned diff: what it reaches, and the call's arguments. Four show
/// a fault #585 names, so the pull request that fixes it changes them.
fn pins() -> Vec<(&'static str, Value)> {
    let one_to_two = |scope: &str, budget: Option<u64>| {
        let mut args = json!({"source": "one..two", "scope": scope});
        if let Some(budget) = budget {
            args["budget"] = json!(budget);
        }
        args
    };
    vec![
        ("overview", json!({"source": "one..two"})),
        (
            "overview_expand2",
            json!({"source": "one..two", "expand": 2}),
        ),
        (
            "overview_blast",
            json!({"source": "one..two", "blast": true}),
        ),
        // Fault: one more line per file does not fit, so no symbol line
        // shows at either budget, though the second has room for several.
        (
            "overview_budget160",
            json!({"source": "two..wide", "budget": 160}),
        ),
        (
            "overview_budget260",
            json!({"source": "two..wide", "budget": 260}),
        ),
        // Fault: the warnings `blast` asked for are fitted like a file's
        // lines, and dropped.
        (
            "overview_blast_budget100",
            json!({"source": "one..two", "blast": true, "budget": 100}),
        ),
        ("file", one_to_two("src/shapes.rs", None)),
        // Fault: the unchanged symbols' headings crowd out the changed
        // symbols and every changed line.
        ("file_budget120", one_to_two("src/shapes.rs", Some(120))),
        ("function", one_to_two("src/shapes.rs:area", None)),
        (
            "function_not_found",
            one_to_two("src/shapes.rs:volume", None),
        ),
        ("function_ambiguous", one_to_two("src/runs.rs:run", None)),
        (
            "function_budget60",
            one_to_two("src/shapes.rs:area", Some(60)),
        ),
        ("generated", one_to_two("Cargo.lock", None)),
        ("binary", one_to_two("logo.png", None)),
        (
            "search",
            json!({"source": "one..two", "search": "perimeter"}),
        ),
        (
            "search_none",
            json!({"source": "one..two", "search": "volume"}),
        ),
        ("log", json!({"log": "two"})),
        (
            "log_function",
            json!({"log": "wide", "scope": "src/shapes.rs:perimeter"}),
        ),
        ("log_budget80", json!({"log": "wide", "budget": 80})),
        ("conflicts", json!({"scope": "src"})),
        // Fault: the conflict blocks join after the fit, and the whole text
        // is cut again by position.
        ("conflicts_budget85", json!({"scope": "src", "budget": 85})),
        // Of the 101 untracked files, the search keeps the one that holds
        // its term, so the count of those past the cap shows in a short
        // answer.
        (
            "untracked_past_cap",
            json!({"scope": "build", "search": "first"}),
        ),
        ("patch", json!({"patch": "fixtures/change.patch"})),
        (
            "file_pair",
            json!({"a": "fixtures/pair_a.rs", "b": "fixtures/pair_b.rs"}),
        ),
        (
            "unreadable_side",
            json!({"a": "fixtures/pair_a.rs", "b": "fixtures/latin1.rs"}),
        ),
    ]
}

pub(super) fn names() -> impl Iterator<Item = String> {
    pins().into_iter().map(|(what, _)| format!("diff_{what}"))
}

const SHAPES: &str = "\
pub fn unit_0() -> u32 { 0 }
pub fn unit_1() -> u32 { 1 }
pub fn unit_2() -> u32 { 2 }
pub fn unit_3() -> u32 { 3 }
pub fn unit_4() -> u32 { 4 }
pub fn unit_5() -> u32 { 5 }

pub fn area(w: u32, h: u32) -> u32 {
    w * h
}

pub fn perimeter(w: u32, h: u32) -> u32 {
    2 * (w + h)
}
";

const RUNS: &str = "\
pub struct A;
pub struct B;

impl A {
    pub fn run() -> u32 {
        1
    }
}

impl B {
    pub fn run() -> u32 {
        1
    }
}
";

const DRAW: &str = "\
use crate::shapes::area;

pub fn tile() -> u32 {
    area(1, 2) + area(3, 4)
}
";

const PATCH: &str = "\
diff --git a/src/draw.rs b/src/draw.rs
--- a/src/draw.rs
+++ b/src/draw.rs
@@ -3,3 +3,3 @@ use crate::shapes::area;
 pub fn tile() -> u32 {
-    area(1, 2) + area(3, 4)
+    area(1, 2) * area(3, 4)
 }
";

/// Writes each `(path, text)` under `root`.
fn write(root: &Path, files: &[(&str, &[u8])]) {
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// Commits every change under `message`.
fn commit(root: &Path, message: &str) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", message]);
}

/// The repository the pins read. Commits `one`, `two` and `wide` on `main`:
/// `two` changes a signature that `src/draw.rs` calls, two methods of one
/// name, a generated and a binary file; `wide` adds eight files of three
/// functions. Then a merge of `topic` that stops on a conflict in
/// `perimeter`, and 101 untracked files under `build/`.
fn build(root: &Path) {
    let runs_two = RUNS
        .replacen("        1", "        2", 1)
        .replacen("        1", "        3", 1);
    let shapes_two = SHAPES
        .replace("area(w: u32, h: u32) -> u32", "area(w: u64, h: u64) -> u64")
        .replace("2 * (w + h)", "(w + h) * 2")
        + "\npub fn diagonal(w: u32, h: u32) -> u32 {\n    w + h\n}\n";
    write(
        root,
        &[
            ("src/shapes.rs", SHAPES.as_bytes()),
            ("src/runs.rs", RUNS.as_bytes()),
            ("src/draw.rs", DRAW.as_bytes()),
            ("Cargo.lock", b"version = 3\n"),
            ("logo.png", b"PNG\0one\n"),
            ("fixtures/change.patch", PATCH.as_bytes()),
            ("fixtures/pair_a.rs", b"pub fn one() -> u32 {\n    1\n}\n"),
            (
                "fixtures/pair_b.rs",
                b"pub fn one() -> u32 {\n    2\n}\n\npub fn two() -> u32 {\n    2\n}\n",
            ),
            // Text git diffs, but not UTF-8, which the structural diff reads
            // strictly.
            (
                "fixtures/latin1.rs",
                b"pub fn one() -> u32 {\n    2 // \xe9\n}\n",
            ),
        ],
    );
    commit(root, "add the shapes");
    git(root, &["tag", "one"]);
    write(
        root,
        &[
            ("src/shapes.rs", shapes_two.as_bytes()),
            ("src/runs.rs", runs_two.as_bytes()),
            ("Cargo.lock", b"version = 4\n"),
            ("logo.png", b"PNG\0two\n"),
        ],
    );
    commit(root, "change the shapes");
    git(root, &["tag", "two"]);
    let parts: Vec<(String, String)> = (0..8)
        .map(|i| {
            let fns = ["a", "b", "c"].map(|f| format!("pub fn p{i}_{f}() {{}}\n"));
            (format!("src/parts/p{i}.rs"), fns.concat())
        })
        .collect();
    let parts: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_bytes()))
        .collect();
    write(root, &parts);
    commit(root, "add the parts");
    git(root, &["tag", "wide"]);

    git(root, &["checkout", "-q", "-b", "topic"]);
    let topic = shapes_two.replace("(w + h) * 2", "2 * w + 2 * h");
    write(root, &[("src/shapes.rs", topic.as_bytes())]);
    commit(root, "spell out the perimeter");
    git(root, &["checkout", "-q", "main"]);
    let main = shapes_two.replace("(w + h) * 2", "w + w + h + h");
    write(root, &[("src/shapes.rs", main.as_bytes())]);
    commit(root, "add up the perimeter");
    git_stderr(root, &["merge", "-q", "topic"]);

    let untracked: Vec<String> = (0..101).map(|i| format!("build/out_{i:03}.txt")).collect();
    let mut untracked: Vec<(&str, &[u8])> =
        untracked.iter().map(|p| (p.as_str(), &b""[..])).collect();
    untracked[0].1 = b"first\n";
    write(root, &untracked);
}

/// The log prints each commit's age, read from the clock, so the age is
/// masked until #585 moves that read to the door and the pins fix `now`.
fn mask_ages(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let age = line
                .find(" ago, @")
                .and_then(|ago| Some((line[..ago].rfind(" (")?, ago)));
            match age {
                Some((open, ago)) if line.starts_with("## ") => {
                    format!("{} (AGE{}", &line[..open], &line[ago + " ago".len()..])
                }
                _ => line.to_owned(),
            }
        })
        .collect()
}

/// An answer that names the repository's path counts that path in its
/// header's token figure, which then differs by machine: masked as `N`.
fn mask_size(text: &str) -> String {
    match text.find("(~").zip(text.find(" tokens)")) {
        Some((open, close)) => format!("{}(~N{}", &text[..open], &text[close..]),
        None => text.to_owned(),
    }
}

#[test]
fn diff_answers_match_their_files() {
    let dir = repo();
    let root = canonical::path(dir.path()).unwrap();
    build(&root);
    let shown_root = shown::path(&root).to_string();
    assert_pinned(pins().into_iter().map(|(what, mut args)| {
        args["root"] = json!(root);
        let text = tool_answer("tilth_diff", &args, &root, false);
        let masked = text.replace(&shown_root, "REPO");
        let masked = if text.contains(&shown_root) {
            mask_size(&masked)
        } else {
            masked
        };
        (format!("diff_{what}"), mask_ages(&masked))
    }));
}
