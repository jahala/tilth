//! Pinned answers of the CLI's `--map`, which no MCP tool offers: a small
//! tree of several languages, whole and cut by a budget.

use tilth_core::WalkConfig;
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::{canonical, shown};

use super::{assert_pinned, write_files};

/// Each answer's name and the budget of its map.
const PINS: [(&str, Option<u64>); 2] = [("map_cli", None), ("map_cli_budget60", Some(60))];

/// The length of the root's path as printed, on every machine.
const ROOT_LEN: usize = 120;

pub(super) fn names() -> impl Iterator<Item = String> {
    PINS.map(|(name, _)| name.to_owned()).into_iter()
}

/// A Rust crate with a struct and its impl, a TypeScript module of
/// exported bindings and a re-export, a file of `require` bindings, a Kotlin
/// file of an object and a class, and a guide. One file per folder: the map
/// lists a folder's files in the order the file system gives them.
const FILES: [(&str, &[u8]); 6] = [
    (
        "src/lib.rs",
        b"use std::fmt;\n\npub struct Engine;\n\nimpl Engine {\n    pub fn run(&self) {}\n}\n\nconst LIMIT: u8 = 8;\n",
    ),
    (
        "web/handler.ts",
        b"import { db } from \"./db\";\n\nexport const handler = () => db;\nexport let count = 0;\nexport { handler as main } from \"./self\";\n",
    ),
    (
        "api/server.js",
        b"const express = require(\"express\");\n\nconst app = express();\n\nfunction listen() {}\n",
    ),
    (
        "app/App.kt",
        b"fun main() {}\n\nobject Registry {\n    fun add(x: Int) {}\n}\n\nclass Engine {\n    fun run() {}\n}\n",
    ),
    ("app/nested/deep/Far.kt", b"class Far\n"),
    ("README.md", b"# Tree\n\nA small tree for the map.\n"),
];

#[test]
fn map_answers_match_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let base = canonical::path(dir.path()).unwrap();
    // The header prints the root's path, and the budget counts it: the
    // root's name takes up what the temp folder leaves of a fixed length, so
    // the cut lands on the same line on every machine.
    let width = ROOT_LEN - shown::path(&base).to_string().len() - 1;
    let root = base.join(format!("{:_<width$}", "a_tree"));
    write_files(&root, &FILES);
    let tree_path = shown::path(&root).to_string();
    assert_pinned(PINS.map(|(name, budget)| {
        let map = crate::map::generate(
            &root,
            3,
            budget,
            &OutlineCache::new(),
            WalkConfig::default(),
        );
        (name.to_owned(), map.replace(&tree_path, "TREE"))
    }));
}
