//! A panic does not end the MCP server, checked on the built binary.
//!
//! The `panic-probe` feature, which only this test enables, makes the server
//! panic on purpose in two places: a tool call whose arguments hold
//! `panic_probe`, and the start-up overview of a root named
//! `tilth-panic-probe`. Each case checks that the server answers the call
//! that panicked and then the next one. `tilth overview` of that root has
//! nothing to print, which is a failure.
//! CI runs them in the release profile: it is the one that ships, and it
//! sets its own panic strategy.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: a test starts the binary, names paths to it and reads what it prints"
)]

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

use crate::server::{Run, Server, call, initialize};

/// `dir` with one source file that defines `probe_target_zq`.
#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn with_source(dir: &Path) {
    std::fs::write(dir.join("lib.rs"), "fn probe_target_zq() {}\n").unwrap();
}

fn search() -> Value {
    json!({ "query": "probe_target_zq" })
}

/// Call 1 panicked and got the error result, and call 2, a [`search`], was
/// answered.
fn assert_survived(run: &Run) {
    assert_eq!(
        run.result(1),
        &json!({
            "content": [{ "type": "text", "text": "tool panicked during execution" }],
            "isError": true,
        })
    );
    assert_answered(run, 2);
}

/// Call `id`, a [`search`], was answered.
fn assert_answered(run: &Run, id: u64) {
    let result = run.result(id);
    assert_eq!(result.get("isError"), None, "{result}");
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("lib.rs:1"), "{text}");
}

/// A tool call run on a worker thread, as all but writes are.
#[test]
fn a_tool_panic_is_an_error_result_and_the_next_call_is_answered() {
    let dir = tempfile::tempdir().unwrap();
    with_source(dir.path());
    let mut panicking = search();
    panicking["panic_probe"] = json!(true);
    let run = Server::at(dir.path()).run(&[
        initialize(false),
        call(1, "tilth_search", &panicking),
        call(2, "tilth_search", &search()),
    ]);
    assert_survived(&run);
}

/// A write, which runs on the server's own thread so it is never abandoned.
#[test]
fn a_write_panic_is_an_error_result_and_the_next_call_is_answered() {
    let dir = tempfile::tempdir().unwrap();
    with_source(dir.path());
    let write = json!({
        "files": [{ "path": "new.txt", "mode": "overwrite", "content": "x\n" }],
        "panic_probe": true,
    });
    let run = Server::at(dir.path()).args(&["--edit"]).run(&[
        initialize(false),
        call(1, "tilth_write", &write),
        call(2, "tilth_search", &search()),
    ]);
    assert_survived(&run);
}

/// An overview that panics is left out of the instructions, and the server
/// answers the next call. The root holds a manifest, since only a server
/// launched inside a project gives an overview.
#[test]
fn an_overview_panic_leaves_initialize_answered() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("tilth-panic-probe");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    with_source(&root);
    let run = Server::at(&root)
        .with_overview()
        .run(&[initialize(false), call(1, "tilth_search", &search())]);
    assert_eq!(
        run.result(0)["instructions"],
        include_str!("../../prompts/mcp-base.md")
    );
    assert_answered(&run, 1);
}

#[test]
fn an_overview_with_nothing_to_print_exits_1() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("tilth-panic-probe");
    std::fs::create_dir(&root).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .arg("overview")
        .current_dir(&root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(out.stdout.is_empty(), "printed a result");
    assert_eq!(
        stderr.lines().last(),
        Some("No project fingerprint could be generated.")
    );
}
