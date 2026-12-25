//! `garden.json` says what tilth is to the tools that install it beside
//! others. Each fact in it that the code decides is checked here.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: a test reads the files it checks and starts the binary"
)]

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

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

/// What a server started as the manifest says answers to `initialize` and
/// `tools/list`, without the overview, whose length is the project's.
#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn session_start(args: &Value) -> [Value; 2] {
    let args = args.as_array().unwrap().iter().map(|a| a.as_str().unwrap());
    let mut server = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .args(args)
        .arg("--no-overview")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    for method in ["initialize", "tools/list"] {
        let ask = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": {} });
        writeln!(stdin, "{ask}").unwrap();
    }
    drop(stdin);
    let out = String::from_utf8(server.wait_with_output().unwrap().stdout).unwrap();
    let mut answers = out.lines().map(|line| {
        let answer: Value = serde_json::from_str(line).unwrap();
        answer["result"].clone()
    });
    [answers.next().unwrap(), answers.next().unwrap()]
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
    let [start, listed] = session_start(&mcp["args"]);
    let tools = listed["tools"].as_array().unwrap();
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
    let paid = (start["instructions"].as_str().unwrap().len() + schemas + description.len()) / 4;
    let declared = manifest["context"]["upfront_tokens"].as_u64().unwrap() as usize;
    assert!(
        (paid..=paid + 200).contains(&declared),
        "garden.json declares {declared} tokens, and a session pays {paid}"
    );
}
