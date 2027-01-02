//! Pinned answers of `tilth_write` in every mode, each call on a fresh copy
//! of one small checkout.

use std::path::Path;

use serde_json::{Value, json};
use tilth_core::program::{canonical, shown};

use super::{assert_pinned, tool_answer};
use crate::anchor::Anchor;
use crate::git::tests::{git, repo};

const GEOMETRY: &str = "pub fn area(w: u32, h: u32) -> u32 {\n    w * h\n}\n";
const PLOT: &str = "use crate::geometry::area;\n\npub fn plot() -> u32 {\n    area(1, 2)\n}\n";
const NOTES: &str = "one\ntwo\n";

/// The anchor of `GEOMETRY`'s line `n`, as `tilth_read` prints it.
fn anchor(n: u32) -> String {
    Anchor::of(n, GEOMETRY.lines().nth(n as usize - 1).unwrap()).to_string()
}

/// A hash edit of `GEOMETRY`'s line `n` to `content`.
fn edit(n: u32, content: &str) -> Value {
    json!({"path": "src/geometry.rs", "edits": [{"start": anchor(n), "content": content}]})
}

fn overwrite(path: &str, content: &str, replace: bool) -> Value {
    json!({"path": path, "mode": "overwrite", "content": content, "overwrite": replace})
}

/// Every pinned write: what it reaches, and the call's arguments.
fn pins() -> Vec<(&'static str, Value)> {
    let files = |files: Vec<Value>| json!({ "files": files });
    let mismatch =
        json!({"path": "src/geometry.rs", "edits": [{"start": "2:000", "content": "    h * w"}]});
    let created = overwrite("src/fresh.rs", "pub fn fresh() {}\n", false);
    let exists = overwrite("notes.txt", "uno\n", false);
    // One echo over the budget alone, so it is shortened and the small one
    // is not.
    let big = "a line of the large file, echoed unless the budget is spent\n".repeat(6000);
    let alike = "| GET | `/api/v1/invoices` | viewer | 120 a minute |\n\
                 | GET | `/api/v1/invoices/{id}` | viewer | 240 a minute |\n\
                 | POST | `/api/v1/invoices` | editor | 30 a minute |\n";
    vec![
        ("hash", files(vec![edit(2, "    h * w")])),
        ("overwrite_created", files(vec![created.clone()])),
        (
            "overwrite_long_lines",
            files(vec![overwrite("routes.md", alike, false)]),
        ),
        (
            "overwrite_replaced",
            files(vec![overwrite("notes.txt", "uno\ndos\n", true)]),
        ),
        (
            "overwrite_unchanged",
            files(vec![overwrite("notes.txt", NOTES, true)]),
        ),
        (
            "append",
            files(vec![
                json!({"path": "notes.txt", "mode": "append", "content": "three\n"}),
            ]),
        ),
        (
            "diff",
            json!({
                "diff": true,
                "files": [edit(2, "    h * w"), overwrite("notes.txt", "uno\ndos\n", true)],
            }),
        ),
        (
            "blast",
            files(vec![edit(1, "pub fn area(w: u64, h: u64) -> u64 {")]),
        ),
        ("hash_mismatch", files(vec![mismatch.clone()])),
        (
            "partial",
            files(vec![created, mismatch.clone(), exists.clone()]),
        ),
        ("all_failed", files(vec![mismatch, exists])),
        (
            "echo_shortened",
            files(vec![
                overwrite("big.txt", &big, false),
                overwrite("small.txt", "hi\n", false),
            ]),
        ),
        (
            "cross_worktree",
            files(vec![overwrite("vendor/new.txt", "x\n", false)]),
        ),
    ]
}

pub(super) fn names() -> impl Iterator<Item = String> {
    pins().into_iter().map(|(what, _)| format!("write_{what}"))
}

/// A checkout with a function, its caller and a text file, and inside it
/// `vendor/`, a repository of its own.
fn checkout(root: &Path) {
    for (path, text) in [
        ("src/geometry.rs", GEOMETRY),
        ("src/plot.rs", PLOT),
        ("notes.txt", NOTES),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let vendor = root.join("vendor");
    std::fs::create_dir(&vendor).unwrap();
    git(&vendor, &["init", "-q"]);
}

#[test]
fn write_answers_match_their_files() {
    assert_pinned(pins().into_iter().map(|(what, args)| {
        let dir = repo();
        let root = canonical::path(dir.path()).unwrap();
        checkout(&root);
        let text = tool_answer("tilth_write", &args, &root, true);
        (
            format!("write_{what}"),
            text.replace(&shown::path(&root).to_string(), "TREE"),
        )
    }));
}
