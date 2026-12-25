//! `garden.json` says what tilth is to the tools that install it beside
//! others. Each fact in it that the code decides is checked here.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: a test reads the files it checks and starts the binary"
)]

use std::path::Path;

use serde_json::{Value, json};

use crate::server::{Server, initialize, request};

#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn file(path: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap()
}

#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn manifest() -> Value {
    serde_json::from_str(&file("garden.json")).unwrap()
}

#[test]
fn the_manifest_names_this_version_and_a_skill_that_exists() {
    let manifest = manifest();
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    let skill = file(manifest["faces"]["skill"].as_str().unwrap());
    assert!(skill.starts_with("---\nname: tilth\n"), "{skill}");
}

/// A session pays for the server's instructions, its tools and the skill's
/// description before it asks anything. The manifest rounds that up, by no
/// more than 200 tokens, at four bytes each.
#[test]
fn the_manifest_says_how_many_tools_there_are_and_what_a_session_pays() {
    let manifest = manifest();
    let mcp = &manifest["faces"]["mcp"];
    // The driver starts the server as the manifest says. Without the
    // overview, whose length is the project's.
    assert_eq!(mcp["args"], json!(["--mcp"]));
    let run = Server::at(Path::new(env!("CARGO_MANIFEST_DIR")))
        .run(&[initialize(false), request(1, "tools/list", &json!({}))]);
    let tools = run.result(1)["tools"].as_array().unwrap();
    assert_eq!(mcp["tools"], tools.len());

    let skill = file(manifest["faces"]["skill"].as_str().unwrap());
    let description = skill
        .lines()
        .find(|line| line.starts_with("description:"))
        .unwrap();
    let schemas: usize = tools
        .iter()
        .map(|tool| {
            ["name", "description", "inputSchema"]
                .map(|part| tool[part].to_string().len())
                .iter()
                .sum::<usize>()
        })
        .sum();
    let paid = (run.instructions().len() + schemas + description.len()) / 4;
    let declared = manifest["context"]["upfront_tokens"].as_u64().unwrap() as usize;
    assert!(
        (paid..=paid + 200).contains(&declared),
        "garden.json declares {declared} tokens, and a session pays {paid}"
    );
}
