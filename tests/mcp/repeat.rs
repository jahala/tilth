//! The same tool call gives the same answer, whoever sends it and however
//! often, checked on the built binary (#434).
//!
//! A host can run one tilth process for every agent on a project: a chat,
//! the subagents it starts, other chats on the same project. And an agent's
//! context can drop what it was sent. So the server cannot know what a
//! reader still holds, and a call must not leave a body out because an
//! earlier call showed it.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};

use crate::server::{Server, call, initialize, roots_answer};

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

/// A server in the project, sent `messages`, gives calls 1 and 2 the same
/// answer, with the whole body.
fn assert_repeats(messages: impl Fn(&Path) -> Vec<Value>) {
    let dir = project();
    let run = Server::at(dir.path())
        .with_overview()
        .run(&messages(dir.path()));
    let (first, second) = (run.text(1), run.text(2));
    assert!(first.contains(LAST_STEP), "{first}");
    assert_eq!(first, second, "the same call gave another answer");
}

#[test]
fn a_repeated_search_shows_the_body_again() {
    let search = json!({ "query": "settle", "expand": 1 });
    assert_repeats(|_| [1, 2].map(|id| call(id, "tilth_search", &search)).into());
}

#[test]
fn a_repeated_grok_shows_the_body_again() {
    let grok = json!({ "target": "settle" });
    assert_repeats(|_| [1, 2].map(|id| call(id, "tilth_grok", &grok)).into());
}

/// What one tool showed does not change what another shows: a search after
/// a grok of the same definition still holds its body, and the reverse.
#[test]
fn search_and_grok_do_not_hide_each_others_bodies() {
    let dir = project();
    let grok = json!({ "target": "settle" });
    let search = json!({ "query": "settle", "expand": 1 });
    let run = Server::at(dir.path()).with_overview().run(&[
        call(1, "tilth_grok", &grok),
        call(2, "tilth_search", &search),
        call(3, "tilth_grok", &grok),
    ]);
    for id in 1..=3 {
        assert!(
            run.text(id).contains(LAST_STEP),
            "call {id}: {}",
            run.text(id)
        );
    }
}

/// With a client root the server once held the project's overview back for
/// the next tool result, so the first call of a session answered with more
/// than the same call after it (#437).
#[test]
fn a_repeated_call_gives_the_same_answer_with_client_roots() {
    let search = json!({ "query": "settle", "expand": 1 });
    assert_repeats(|root| {
        vec![
            initialize(true),
            roots_answer(1, root),
            call(1, "tilth_search", &search),
            call(2, "tilth_search", &search),
        ]
    });
}
