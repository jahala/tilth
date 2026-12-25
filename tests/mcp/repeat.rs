//! The same tool call gives the same answer, whoever sends it and however
//! often, checked on the built binary (#434).
//!
//! A host can run one tilth process for every agent on a project: a chat,
//! the subagents it starts, other chats on the same project. And an agent's
//! context can drop what it was sent. So the server cannot know what a
//! reader still holds, and a call must not leave a body out because an
//! earlier call showed it.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: a test starts the binary, names paths to it and reads what it prints"
)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// Run `tilth --mcp` from `launch`, with its start-up overview on, send it
/// `messages`, close its stdin, and return the text of each tool result, by
/// request id.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn tool_results(launch: &Path, messages: &[Value]) -> Vec<(u64, String)> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .env_remove("TILTH_NO_OVERVIEW")
        .arg("--mcp")
        .current_dir(launch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start tilth");
    let mut stdin = child.stdin.take().expect("stdin");
    for message in messages {
        writeln!(stdin, "{message}").expect("write a message");
    }
    drop(stdin);
    let out = child.wait_with_output().expect("run tilth");
    assert!(out.status.success(), "tilth exited with {:?}", out.status);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("a JSON-RPC line"))
        .filter_map(|response| {
            let text = response["result"]["content"][0]["text"].as_str()?;
            Some((response["id"].as_u64()?, text.to_string()))
        })
        .collect()
}

/// The `initialize` request of a client that names its root, and its answer
/// to the server's first roots/list request, naming `root`.
fn initialize_with_root(root: &Path) -> [Value; 2] {
    [
        json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": { "capabilities": { "roots": {} } },
        }),
        json!({
            "jsonrpc": "2.0", "id": "tilth_roots_1",
            "result": { "roots": [{ "uri": format!("file://{}", root.to_string_lossy()) }] },
        }),
    ]
}

fn call(id: u64, tool: &str, arguments: &Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    })
}

/// A project whose `settle` has a body of 20 statements, longer than any
/// length a repeat used to be cut at, and one caller in another file.
#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    let steps = (0..20).fold(String::new(), |mut steps, i| {
        let _ = writeln!(steps, "    let step_{i} = total + {i};");
        steps
    });
    std::fs::write(
        root.join("src/ledger.rs"),
        format!("pub fn settle(total: u32) -> u32 {{\n{steps}    step_19\n}}\n"),
    )
    .unwrap();
    std::fs::write(
        root.join("src/main.rs"),
        "mod ledger;\n\nfn main() {\n    ledger::settle(1);\n}\n",
    )
    .unwrap();
    dir
}

/// The last statement of `settle`'s body: a response that holds it shows
/// the body to its end.
const LAST_STEP: &str = "let step_19 = total + 19;";

#[test]
fn a_repeated_search_shows_the_body_again() {
    let dir = project();
    let search = json!({ "query": "settle", "expand": 1 });
    let results = tool_results(
        dir.path(),
        &[
            call(1, "tilth_search", &search),
            call(2, "tilth_search", &search),
        ],
    );
    let [(1, first), (2, second)] = results.as_slice() else {
        panic!("two tool results, in order: {results:?}");
    };
    assert!(first.contains(LAST_STEP), "{first}");
    assert_eq!(first, second, "the same call gave another answer");
}

#[test]
fn a_repeated_grok_shows_the_body_again() {
    let dir = project();
    let grok = json!({ "target": "settle" });
    let results = tool_results(
        dir.path(),
        &[call(1, "tilth_grok", &grok), call(2, "tilth_grok", &grok)],
    );
    let [(1, first), (2, second)] = results.as_slice() else {
        panic!("two tool results, in order: {results:?}");
    };
    assert!(first.contains(LAST_STEP), "{first}");
    assert_eq!(first, second, "the same call gave another answer");
}

/// What one tool showed does not change what another shows: a search after
/// a grok of the same definition still holds its body, and the reverse.
#[test]
fn search_and_grok_do_not_hide_each_others_bodies() {
    let dir = project();
    let results = tool_results(
        dir.path(),
        &[
            call(1, "tilth_grok", &json!({ "target": "settle" })),
            call(
                2,
                "tilth_search",
                &json!({ "query": "settle", "expand": 1 }),
            ),
            call(3, "tilth_grok", &json!({ "target": "settle" })),
        ],
    );
    assert_eq!(results.len(), 3, "{results:?}");
    for (id, text) in &results {
        assert!(text.contains(LAST_STEP), "call {id}: {text}");
    }
}

/// With a client root the server once held the project's overview back for
/// the next tool result, so the first call of a session answered with more
/// than the same call after it (#437).
#[test]
fn a_repeated_call_gives_the_same_answer_with_client_roots() {
    let dir = project();
    let search = json!({ "query": "settle", "expand": 1 });
    let mut messages = initialize_with_root(dir.path()).to_vec();
    messages.extend([
        call(1, "tilth_search", &search),
        call(2, "tilth_search", &search),
    ]);
    let results = tool_results(dir.path(), &messages);
    let [(1, first), (2, second)] = results.as_slice() else {
        panic!("two tool results, in order: {results:?}");
    };
    assert!(first.contains(LAST_STEP), "{first}");
    assert_eq!(first, second, "the same call gave another answer");
}
