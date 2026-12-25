//! A tool call as a client makes it: within its time limit, past it, of a tool
//! the server does not have, and of a write whose files fail.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tilth_core::program::canonical;

use super::calls::{Services, call, dispatch_tool};
use crate::config::Config;
use crate::scope::ServerRoot;

/// What a call of `name` answers, and whether that is an error.
pub(super) fn call_tool(services: &Services, name: &str, arguments: &Value) -> (String, bool) {
    match call(name, arguments, services) {
        Ok(text) => (text, false),
        Err(text) => (text, true),
    }
}

/// An edit-mode server rooted at `root` whose calls have no time at all.
fn out_of_time(root: &Path) -> Services {
    let config = Config {
        request_timeout: Duration::ZERO,
        ..Config::default()
    };
    Services::new(
        config,
        true,
        Some(ServerRoot::named(canonical::path(root).unwrap())),
    )
}

/// A write that outlives the time limit must not be reported as timed
/// out, because it still lands and an agent that retries writes twice.
/// With no time at all, an append lands, says what it did, and the next
/// call sees exactly that: the anchor it echoed for the appended line
/// takes a hash edit.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: the test reads the file it checks directly"
)]
fn a_write_past_the_time_limit_lands_once_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("t.txt");
    std::fs::write(&file, "one\n").unwrap();
    let services = out_of_time(dir.path());

    let append = json!({
        "files": [{ "path": "t.txt", "mode": "append", "content": "two\n" }],
    });
    let (text, is_error) = call_tool(&services, "tilth_write", &append);
    assert!(
        !is_error,
        "a write that landed was reported as failed:\n{text}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");

    let anchor = text
        .lines()
        .find_map(|l| l.strip_suffix("|two"))
        .unwrap_or_else(|| panic!("no anchor for the appended line in:\n{text}"));
    let edit = json!({
        "files": [{ "path": "t.txt", "edits": [{ "start": anchor, "content": "three" }] }],
    });
    let (text, is_error) = call_tool(&services, "tilth_write", &edit);
    assert!(!is_error, "{text}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\nthree\n");
}

/// The blast-radius walk is the one part of a write the time limit
/// bounds. Out of time, the edit lands and its section says the callers
/// were not checked; with time, the same edit lists the caller.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: the test reads the file it checks directly"
)]
fn a_hash_edit_past_the_time_limit_lands_without_its_blast_radius() {
    let edit_target = |services: &dyn Fn(&Path) -> Services| {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib.rs");
        std::fs::write(&lib, "pub fn target(x: u32) -> u32 {\n    x\n}\n").unwrap();
        std::fs::write(
            dir.path().join("user.rs"),
            "fn user() {\n    target(1);\n}\n",
        )
        .unwrap();
        let anchor = crate::anchor::Anchor::of(1, "pub fn target(x: u32) -> u32 {");
        let edit = json!({
            "files": [{
                "path": "lib.rs",
                "edits": [{
                    "start": anchor.to_string(),
                    "content": "pub fn target(x: u64) -> u64 {",
                }],
            }],
        });
        let (text, is_error) = call_tool(&services(dir.path()), "tilth_write", &edit);
        assert!(!is_error, "{text}");
        assert!(
            std::fs::read_to_string(&lib)
                .unwrap()
                .starts_with("pub fn target(x: u64)"),
            "the edit did not land:\n{text}"
        );
        text
    };

    let text = edit_target(&out_of_time);
    assert!(
        text.ends_with(
            "── blast radius ──\ncallers of `target` not checked: \
             the search ran past the 0s time limit (TILTH_TIMEOUT)"
        ),
        "{text}"
    );

    let text = edit_target(&|root| {
        Services::new(
            Config::default(),
            true,
            Some(ServerRoot::named(canonical::path(root).unwrap())),
        )
    });
    assert!(text.contains("user.rs:2"), "{text}");
    assert!(!text.contains("not checked"), "{text}");
}

/// #587: a call that times out stops its walk, so its thread ends. More
/// such calls than the server refuses work at, one after another, leave
/// it ready for the next; each used to hold its thread until its walk
/// had run out.
#[test]
fn calls_whose_walks_stopped_leave_the_server_ready() {
    use crate::timeout::tests::{time_out_stalled_walk, wait_for_no_abandoned};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"), "fn f() {}\n").unwrap();
    let services = Services::new(
        Config::default(),
        false,
        Some(ServerRoot::named(canonical::path(dir.path()).unwrap())),
    );
    let tracker = &services.tracker;
    for _ in 0..=crate::timeout::MAX_ABANDONED_THREADS {
        let walk = time_out_stalled_walk(tracker);
        walk.go.send(()).unwrap();
        wait_for_no_abandoned(tracker);
    }
    let args = json!({ "query": "fn f", "kind": "content" });
    let (text, is_error) = call_tool(&services, "tilth_search", &args);
    assert!(!is_error, "{text}");
    assert!(text.contains("a.rs"), "{text}");
}

/// The token-accounting tool was removed outright, with no alias: a call by
/// its old name gets the generic unknown-tool error. Absence from
/// tools/list is pinned by `tilth_savings_is_not_advertised`.
/// `tilth_files` was folded into `tilth_list` in v0.10.0 and kept a
/// dispatch alias for one release. The alias is gone; the old name gets the
/// generic unknown-tool error.
#[test]
fn tilth_files_is_not_dispatched() {
    let args = json!({ "patterns": ["*.rs"] });
    let services = Services::new(Config::default(), false, None);
    let err =
        dispatch_tool("tilth_files", &args, &services).expect_err("tilth_files must not dispatch");
    assert!(
        err.contains("unknown tool"),
        "expected unknown-tool error: {err}"
    );
}

#[test]
fn tilth_savings_is_not_dispatched() {
    let args = json!({});
    for edit_mode in [false, true] {
        let services = Services::new(Config::default(), edit_mode, None);
        let err = dispatch_tool("tilth_savings", &args, &services)
            .expect_err("tilth_savings must not dispatch");
        assert!(
            err.contains("unknown tool"),
            "expected unknown-tool error (edit_mode={edit_mode}): {err}"
        );
    }
}

/// #408: `tilth_session` reported counters no other code read, and no
/// schema advertised it. It was removed with the counters.
#[test]
fn tilth_session_is_not_dispatched() {
    for action in ["summary", "reset"] {
        let args = json!({ "action": action });
        for edit_mode in [false, true] {
            let services = Services::new(Config::default(), edit_mode, None);
            let err = dispatch_tool("tilth_session", &args, &services)
                .expect_err("tilth_session must not dispatch");
            assert_eq!(err, "unknown tool: tilth_session");
        }
    }
}

/// `tilth_write` is an error when every file failed, whatever the way
/// each failed, and not when one file was written.
#[test]
fn a_write_is_an_error_when_every_file_failed() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    std::fs::write(root.join("old.txt"), "old\n").unwrap();
    let services = Services::new(Config::default(), true, Some(ServerRoot::named(root)));
    let exists = json!({ "path": "old.txt", "mode": "overwrite", "content": "x" });
    let no_edits = json!({ "path": "old.txt" });
    let outside = json!({ "path": "/elsewhere/x.txt", "mode": "append", "content": "x" });
    let written = json!({ "path": "new.txt", "mode": "append", "content": "x" });
    let rows = [
        (vec![&exists], true),
        (vec![&no_edits], true),
        (vec![&outside], true),
        (vec![&no_edits, &outside], true),
        (vec![&exists, &written], false),
        (vec![&written], false),
    ];
    for (files, failed) in rows {
        let arguments = json!({ "files": files });
        let (text, is_error) = call_tool(&services, "tilth_write", &arguments);
        assert_eq!(is_error, failed, "{arguments}:\n{text}");
        if files.contains(&&exists) {
            assert!(
                text.contains("error: "),
                "{arguments}: no failure named in:\n{text}"
            );
        }
    }
}

/// A relative `root` names no folder, as the server cannot see where the
/// caller stands. Every tool refuses it, also where it would place nothing:
/// an answer from the server's own checkout would pass for one from the
/// caller's.
#[test]
fn every_tool_refuses_a_relative_root() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("x.rs");
    std::fs::write(&file, "fn x() {}\n").unwrap();
    let new = dir.path().join("new.rs");
    let config = Config::default();
    let services = Services::new(config, true, Some(ServerRoot::named(dir.path())));
    for (tool, mut arguments) in [
        ("tilth_search", json!({ "query": "x" })),
        ("tilth_read", json!({ "path": file })),
        ("tilth_list", json!({ "patterns": ["*"] })),
        ("tilth_deps", json!({ "path": file })),
        ("tilth_grok", json!({ "target": "x" })),
        ("tilth_diff", json!({ "a": file, "b": file })),
        (
            "tilth_write",
            json!({ "files": [{ "path": new, "mode": "overwrite", "content": "" }] }),
        ),
    ] {
        arguments["root"] = "some/checkout".into();
        let (text, is_error) = call_tool(&services, tool, &arguments);
        assert!(is_error, "{tool}: {text}");
        assert_eq!(
            text, "root must be an absolute path, got \"some/checkout\"",
            "{tool}"
        );
    }
    assert!(!new.exists());
}
