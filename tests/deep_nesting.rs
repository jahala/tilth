//! A file nested thousands of levels deep does not end the MCP server,
//! checked on the built binary (#607).
//!
//! A walk of a syntax tree by recursion takes stack for each level, and a
//! stack overflow aborts the process: no guard against a panic catches it,
//! and every session on that server ends with it. Generated fixtures and
//! bundles hold such nesting. Each case is one tool that walks the tree of
//! such a file, on a server of its own, so one crash does not hide another.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: a test starts the binary, names paths to it and reads what it prints"
)]

use std::io::Write as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use serde_json::{json, Value};

/// Deeper than any walk by recursion reached on a thread's stack.
const LEVELS: usize = 20_000;

/// A server started in `root`, with the messages that ask it for one call
/// already sent, and its answer still to come.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn ask(root: &Path, tool: &str, arguments: &Value) -> Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .args(["--mcp", "--edit"])
        .env("TILTH_NO_OVERVIEW", "1")
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start tilth");
    let mut stdin = child.stdin.take().expect("stdin");
    let initialize = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": { "capabilities": {} },
    });
    let call = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    write!(stdin, "{initialize}\n{call}\n").expect("write the messages");
    child
}

/// The text of the answer `server` gives to its call, or how it ended
/// without one.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn answer(server: Child) -> Result<String, String> {
    let out = server.wait_with_output().expect("run tilth");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("a JSON-RPC line"))
        .find(|response| response["id"] == 1)
        .and_then(|response| {
            let text = response["result"]["content"][0]["text"].as_str()?;
            Some(text.to_owned())
        })
        .ok_or_else(|| format!("no answer; the server ended with {}", out.status))
}

/// A file whose text nests: `first`, a line of its own, then some levels of
/// `open`, `inner`, and as many of `close`.
struct Nest {
    name: &'static str,
    first: &'static str,
    open: &'static str,
    inner: &'static str,
    close: &'static str,
}

impl Nest {
    fn text(&self, levels: usize) -> String {
        let (open, close) = (self.open.repeat(levels), self.close.repeat(levels));
        format!("{}\n{open}{}{close}\n", self.first, self.inner)
    }
}

const fn nest(
    name: &'static str,
    first: &'static str,
    [open, inner, close]: [&'static str; 3],
) -> Nest {
    Nest {
        name,
        first,
        open,
        inner,
        close,
    }
}

/// One file for each shape of nesting a walk of a tree goes down: a test
/// file's calls, an expression, blocks, declarations, what a wrapper
/// wraps, and Markdown.
const NESTS: [Nest; 7] = [
    nest(
        "calls.test.js",
        "describe(\"outer\", () => {});",
        ["[", "", "]"],
    ),
    nest("expression.py", "outer = 1", ["(", "1", ")"]),
    nest("blocks.rs", "fn outer() {}", ["fn f() {", "", "}"]),
    nest("functions.js", "let outer;", ["function f() {", "", "}"]),
    nest("declarations.rs", "mod outer {}", ["mod m {", "", "}"]),
    nest(
        "wrappers.c",
        "int outer;",
        ["#if A\n", "int inner;\n", "#endif\n"],
    ),
    nest("quotes.md", "# outer", ["> ", "text", ""]),
];

/// The calls that walk the tree of the file `name` in `root`.
#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn calls(root: &Path, name: &str, text: &str) -> Vec<(&'static str, Value)> {
    let path = root.join(name);
    let changed = root.join(format!("changed-{name}"));
    std::fs::write(&path, text).unwrap();
    std::fs::write(&changed, format!("{text}\n")).unwrap();
    let search = |kind: &str| json!({ "query": "outer", "kind": kind, "glob": name, "expand": 3 });
    let read = |mode: &str| json!({ "path": path, "mode": mode });
    let edited = format!("edited-{name}");
    std::fs::write(root.join(&edited), text).unwrap();
    let first = text.lines().next().unwrap();
    let edit = json!({ "start": format!("1:{}", line_hash(first)), "content": first });
    vec![
        ("tilth_search", search("symbol")),
        ("tilth_search", search("content")),
        ("tilth_search", search("callers")),
        ("tilth_read", read("auto")),
        ("tilth_read", read("signature")),
        ("tilth_read", read("stripped")),
        ("tilth_read", json!({ "path": path, "section": "# oter" })),
        ("tilth_deps", json!({ "path": path })),
        (
            "tilth_grok",
            json!({ "target": format!("{}:1", path.to_string_lossy()) }),
        ),
        ("tilth_diff", json!({ "a": path, "b": changed })),
        (
            "tilth_write",
            json!({ "files": [{ "path": root.join(edited), "edits": [edit] }] }),
        ),
    ]
}

/// The hash `tilth_write` anchors a line by, as a read prints it.
fn line_hash(line: &str) -> String {
    let hash = line.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!("{:03x}", hash & 0xFFF)
}

/// Asserts that every call about each file of [`NESTS`], nested as many
/// levels as `levels` says, gets its answer.
#[expect(
    clippy::unwrap_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn assert_answers(levels: impl Fn(&Nest) -> usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut crashed = Vec::new();
    for nest in &NESTS {
        // The calls about one file run side by side: each has its server.
        let running: Vec<_> = calls(&root, nest.name, &nest.text(levels(nest)))
            .into_iter()
            .map(|(tool, arguments)| (ask(&root, tool, &arguments), tool, arguments))
            .collect();
        for (server, tool, arguments) in running {
            if let Err(ended) = answer(server) {
                crashed.push(format!("{tool} {arguments}: {ended}"));
            }
        }
    }
    assert!(crashed.is_empty(), "{}", crashed.join("\n"));
}

#[test]
fn a_deeply_nested_file_does_not_end_the_server() {
    assert_answers(|_| LEVELS);
}

/// The deepest file that still gets a tree: every walk of it fits its
/// stack. A walk that comes to take more stack a level fails here. In the
/// release profile alone, which ships: a debug build takes about four times
/// the stack.
#[cfg(not(debug_assertions))]
#[test]
fn the_deepest_tree_a_file_gets_fits_every_walk() {
    use tilth_core::lang::detect_file_type;
    use tilth_core::outline;
    use tilth_core::types::FileType;

    assert_answers(|nest| {
        let has_tree = |levels: usize| {
            let text = nest.text(levels);
            match detect_file_type(Path::new(nest.name)) {
                FileType::Code(lang) => tilth_core::Parsed::new(text, lang).is_some(),
                _ => outline::parse_markdown(&text).is_some(),
            }
        };
        // The Markdown grammar stops nesting long before the bound.
        if has_tree(LEVELS) {
            return LEVELS;
        }
        let (mut kept, mut refused) = (1, LEVELS);
        assert!(has_tree(kept), "{}", nest.name);
        while refused - kept > 1 {
            let middle = usize::midpoint(kept, refused);
            if has_tree(middle) {
                kept = middle;
            } else {
                refused = middle;
            }
        }
        kept
    });
}
