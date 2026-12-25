//! One session's answer to a call does not depend on what the session was
//! asked before (#554). For each file, every ordered pair of calls (a, b)
//! runs on one session, and b must answer as it does on a fresh one. The
//! session is the server's `Services`, which every call of a connection
//! shares; `full_size_cap` is 1,000 bytes, so a `full` read of each file
//! gets its outline. Grok is left out: it refuses a file over that cap, and
//! it holds no outline.
//!
//! Nor does an answer depend on what a file held when it was last asked
//! about: every tool that reads answers from the text a file holds now.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tilth_core::program::canonical;
use tilth_core::program::test_readers::set_modified;

use serde_json::{Value, json};

use super::calls::{Services, dispatch_tool};
use crate::config::Config;
use crate::scope::ServerRoot;

/// The files of every kind a read outlines, written once into a temporary
/// directory: each over the size a default read shows whole.
struct Fixture {
    /// Removes the files when the fixture drops.
    _dir: tempfile::TempDir,
    /// The directory, canonical, so every call names it alike.
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical::path(dir.path()).unwrap();
        for (name, text) in files() {
            std::fs::write(root.join(name), text).unwrap();
        }
        Self { _dir: dir, root }
    }

    /// Each pair of calls on `file` whose second call answered otherwise
    /// after the first than on a fresh session. Every call, alone, must
    /// show the file, or the pairs it is in would compare nothing.
    fn faults(&self, file: &File) -> Vec<String> {
        let calls = file.calls(&self.root);
        let fresh: Vec<_> = calls.iter().map(|b| b.run(&self.session())).collect();
        for (b, answer) in calls.iter().zip(&fresh) {
            assert!(
                answer.as_ref().is_ok_and(|text| text.contains(file.name)),
                "{}: {} does not show the file: {answer:?}",
                file.name,
                b.what
            );
        }
        let mut faults = Vec::new();
        for a in &calls {
            for (b, alone) in calls.iter().zip(&fresh) {
                let session = self.session();
                let _ = a.run(&session);
                let after = b.run(&session);
                if after != *alone {
                    faults.push(format!(
                        "{}: {} gave another answer after {} ({} lines alone, {} after)",
                        file.name,
                        b.what,
                        a.what,
                        line_count(alone),
                        line_count(&after),
                    ));
                }
            }
        }
        faults
    }

    fn session(&self) -> Services {
        let config = Config {
            full_size_cap: 1_000,
            ..Config::default()
        };
        Services::new(config, false, Some(ServerRoot::named(&self.root)))
    }
}

/// A file of the fixture, and what besides reads shows it.
struct File {
    name: &'static str,
    /// The two names a search for the file asks for: its stem, which shows
    /// its overview, and a name it uses, which shows the scope around the
    /// use. `None` for a file over the size search skips.
    searches: Option<[&'static str; 2]>,
    /// Whether deps reads the file.
    deps: bool,
}

/// One tool call, and how a failure names it.
struct Call {
    what: String,
    tool: &'static str,
    args: Value,
}

impl Call {
    fn run(&self, session: &Services) -> Result<String, String> {
        dispatch_tool(self.tool, &self.args, session)
    }
}

impl File {
    /// Every call whose answer shows this file: four reads, its searches
    /// and its deps.
    fn calls(&self, root: &Path) -> Vec<Call> {
        let path = root.join(self.name);
        let path = path.to_str().unwrap();
        let scope = root.to_str().unwrap();
        let call = |what: String, tool, args| Call { what, tool, args };
        let mut calls = vec![
            call("a read".into(), "tilth_read", json!({ "path": path })),
            call(
                "a full read".into(),
                "tilth_read",
                json!({ "path": path, "full": true }),
            ),
            call(
                "a signature read".into(),
                "tilth_read",
                json!({ "path": path, "mode": "signature" }),
            ),
            call(
                "a read at budget 300".into(),
                "tilth_read",
                json!({ "path": path, "budget": 300 }),
            ),
        ];
        for query in self.searches.into_iter().flatten() {
            calls.push(call(
                format!("a search for `{query}`"),
                "tilth_search",
                json!({ "query": query, "scope": scope }),
            ));
        }
        if self.deps {
            calls.push(call(
                "a deps".into(),
                "tilth_deps",
                json!({ "path": path, "scope": scope }),
            ));
        }
        calls
    }
}

fn line_count(answer: &Result<String, String>) -> usize {
    match answer {
        Ok(text) | Err(text) => text.lines().count(),
    }
}

fn repeat(n: usize, line: impl Fn(usize) -> String) -> String {
    (0..n).map(line).collect()
}

/// Each file's name and text. `engine.rs` has imports, doc comments and an
/// `impl` with methods; `huge.rs` is over 500 KB, so its outline is capped
/// and search skips it, and it has more functions than the cap; the Go
/// file is a test file; `shape.h` is C++ behind a byte-order mark.
fn files() -> [(&'static str, String); 7] {
    let steps = repeat(400, |i| {
        format!(
            "    /// Step {i} of the run.\n    pub fn step_{i}(&self) -> u32 {{\n        self.ignite() + {i}\n    }}\n\n"
        )
    });
    let engine = format!(
        "//! The engine.\n\nuse std::collections::HashMap;\nuse std::sync::{{Arc, Mutex}};\n\n\
         /// What runs.\npub struct Engine {{\n    state: Arc<Mutex<HashMap<u32, u32>>>,\n}}\n\n\
         impl Engine {{\n    /// Start it.\n    pub fn ignite(&self) -> u32 {{\n        \
         self.state.lock().map_or(0, |s| s.len() as u32)\n    }}\n\n{steps}}}\n"
    );
    let huge = repeat(150, |i| {
        format!("/// Adds {i}.\npub fn huge_{i}(x: u32) -> u32 {{\n    x + {i}\n}}\n\n")
    }) + &format!("/*\n{}*/\n", "padding past the size limit\n".repeat(20_000));
    let tests = repeat(300, |i| {
        format!(
            "func TestIgnite{i}(t *testing.T) {{\n\tif ignite() != {i} {{\n\t\tt.Fatalf(\"step {i}\")\n\t}}\n}}\n\n"
        )
    });
    let shapes = repeat(300, |i| {
        format!(
            "class Shape{i} {{\npublic:\n    double area() const;\n    double perimeter() const;\n}};\n\n"
        )
    });
    let sections = repeat(300, |i| {
        let prose = format!("Some prose about section {i}. ").repeat(10);
        format!("## Section {i}\n\n{prose}\n\n```rust\nfn example() {{}}\n```\n\n")
    });
    let services = (0..600)
        .map(|i| {
            format!("    \"svc_{i}\": {{ \"timeout\": {i}, \"retries\": 3, \"host\": \"svc-{i}.internal\" }}")
        })
        .collect::<Vec<_>>()
        .join(",\n");
    let log = repeat(1_000, |i| {
        format!("2026-12-21T10:00:00Z INFO request {i} served by ignite in 12ms\n")
    });
    [
        ("engine.rs", engine),
        ("huge.rs", huge),
        (
            "engine_test.go",
            format!("package engine\n\nimport \"testing\"\n\n{tests}"),
        ),
        (
            "shape.h",
            format!("\u{feff}#include <vector>\n\nnamespace geo {{\n\n{shapes}}}\n"),
        ),
        ("guide.md", sections),
        (
            "config.json",
            format!("{{\n  \"services\": {{\n{services}\n  }}\n}}\n"),
        ),
        ("app.log", log),
    ]
}

/// Fails, naming every pair of calls on `file` whose second call answered
/// otherwise after the first, unless none did.
fn assert_order_free(file: &File) {
    let faults = Fixture::new().faults(file);
    assert!(
        faults.is_empty(),
        "{} pairs:\n{}",
        faults.len(),
        faults.join("\n")
    );
}

#[test]
fn rust_answers_do_not_depend_on_earlier_calls() {
    assert_order_free(&File {
        name: "engine.rs",
        searches: Some(["engine", "ignite"]),
        deps: true,
    });
}

#[test]
fn answers_on_a_file_over_the_size_limit_do_not_depend_on_earlier_calls() {
    assert_order_free(&File {
        name: "huge.rs",
        searches: None,
        deps: true,
    });
}

#[test]
fn test_file_answers_do_not_depend_on_earlier_calls() {
    assert_order_free(&File {
        name: "engine_test.go",
        searches: Some(["engine_test", "TestIgnite7"]),
        deps: true,
    });
}

#[test]
fn cpp_header_answers_do_not_depend_on_earlier_calls() {
    assert_order_free(&File {
        name: "shape.h",
        searches: Some(["shape", "Shape7"]),
        deps: true,
    });
}

#[test]
fn log_answers_do_not_depend_on_earlier_calls() {
    assert_order_free(&File {
        name: "app.log",
        searches: Some(["app", "ignite"]),
        deps: false,
    });
}

#[test]
fn markdown_answers_do_not_depend_on_earlier_calls() {
    assert_order_free(&File {
        name: "guide.md",
        searches: Some(["guide", "Section"]),
        deps: false,
    });
}

#[test]
fn structured_data_answers_do_not_depend_on_earlier_calls() {
    assert_order_free(&File {
        name: "config.json",
        searches: Some(["config", "timeout"]),
        deps: false,
    });
}

/// A project whose names all hold `word`. With words of one length, two
/// versions differ in no file's length.
fn project(word: &str) -> [(String, String); 5] {
    let steps = repeat(1_200, |i| format!("    let step_{i} = {i};\n"));
    let engine = format!(
        "use crate::{word}_parts::part;\n\npub struct Engine;\n\nimpl Engine {{\n    \
         pub fn {word}_start(&self) -> u32 {{\n{steps}        part()\n    }}\n}}\n\n\
         pub fn {word}_ignite() -> u32 {{\n    Engine.{word}_start()\n}}\n"
    );
    let run = format!(
        "use crate::engine;\n\npub fn {word}_run() -> u32 {{\n    engine::{word}_ignite()\n}}\n"
    );
    let guide = repeat(300, |i| {
        format!("## The {word} part {i}\n\n{}\n\n", "prose ".repeat(20))
    });
    let part = "pub fn part() -> u32 {\n    1\n}\n";
    [
        ("src/engine.rs".into(), engine),
        ("src/run.rs".into(), run),
        ("src/old_parts.rs".into(), part.into()),
        ("src/new_parts.rs".into(), part.into()),
        ("guide.md".into(), guide),
    ]
}

/// A call of each tool that reads, and of each search, for what the version
/// of [`project`] with `word` holds.
fn calls_about(word: &str, root: &Path) -> Vec<Call> {
    let root = root.to_str().unwrap();
    let call = |what: &str, tool, mut args: Value| {
        args["root"] = root.into();
        let what = what.into();
        Call { what, tool, args }
    };
    let ignite = format!("{word}_ignite");
    vec![
        call(
            "an expanded search",
            "tilth_search",
            json!({ "query": ignite, "expand": 3 }),
        ),
        call(
            "a text search",
            "tilth_search",
            json!({ "query": "step_7 ", "kind": "content" }),
        ),
        call(
            "a search that shows an overview",
            "tilth_search",
            json!({ "query": "guide" }),
        ),
        call(
            "a callers search",
            "tilth_search",
            json!({ "query": ignite, "kind": "callers" }),
        ),
        call("a grok", "tilth_grok", json!({ "target": ignite })),
        call("a deps", "tilth_deps", json!({ "path": "src/engine.rs" })),
        call(
            "a read of code",
            "tilth_read",
            json!({ "path": "src/engine.rs" }),
        ),
        call(
            "a signature read",
            "tilth_read",
            json!({ "path": "src/engine.rs", "mode": "signature" }),
        ),
        call(
            "a read of Markdown",
            "tilth_read",
            json!({ "path": "guide.md" }),
        ),
        call(
            "a diff",
            "tilth_diff",
            json!({ "a": "src/run.rs", "b": "src/engine.rs" }),
        ),
    ]
}

/// A copy that keeps times, and an unpacked archive, change what a file
/// holds and leave its length and its modification time as they were.
#[test]
fn a_file_rewritten_with_its_time_set_back_is_answered_from_its_new_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    let write = |word| {
        for (name, text) in project(word) {
            let path = root.join(name);
            std::fs::write(&path, text).unwrap();
            set_modified(&path, SystemTime::UNIX_EPOCH);
        }
    };
    let session = || Services::new(Config::default(), false, Some(ServerRoot::named(&root)));

    write("old");
    let long = session();
    for call in calls_about("old", &root) {
        let answer = call.run(&long).unwrap();
        assert!(answer.contains("old"), "{}: {answer}", call.what);
    }
    write("new");
    let stale: Vec<String> = calls_about("new", &root)
        .iter()
        .filter_map(|call| {
            let (now, fresh) = (call.run(&long).unwrap(), call.run(&session()).unwrap());
            assert!(fresh.contains("new"), "{}: {fresh}", call.what);
            (now != fresh).then(|| format!("{}:\n{now}", call.what))
        })
        .collect();
    assert!(stale.is_empty(), "stale:\n{}", stale.join("\n"));
}
