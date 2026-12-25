//! The exact text of a fixed set of answers, pinned in `tests/answers/`,
//! one file per answer (see #555): searches and reads on the spec tree
//! here, diffs on a git repository in `diff`, writes in `write`, what
//! defines a name in `definitions`, and the rest of each tool's answers in
//! its own module. A change of
//! output fails here with the answer's name and the lines that changed. A
//! change meant to change output pins the new text with
//! `TILTH_PIN_ANSWERS=1 cargo test -p tilth --lib pinned`, and its pull
//! request shows the difference.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tilth_core::program::shown;

use super::calls::{Services, dispatch_tool};
use crate::config::{Config, env_var};
use crate::scope::ServerRoot;
use crate::search::Kind;
use crate::search::spec_tests::{Query, Tree, cli};

mod definitions;
mod deps;
mod diff;
mod grok;
mod list;
mod map;
mod read;
mod write;

/// One pinned answer: what its call is there to reach, and the call.
struct Pin {
    what: &'static str,
    call: Call,
}

enum Call {
    /// A search through the CLI's library entry.
    Search {
        query: Query,
        expand: usize,
        budget: Option<u64>,
    },
    /// A tool call through the MCP server's dispatch, rooted at the tree.
    Tool { tool: &'static str, args: Value },
}

const fn search(what: &'static str, query: Query, expand: usize, budget: Option<u64>) -> Pin {
    Pin {
        what,
        call: Call::Search {
            query,
            expand,
            budget,
        },
    }
}

const fn tool(what: &'static str, tool: &'static str, args: Value) -> Pin {
    Pin {
        what,
        call: Call::Tool { tool, args },
    }
}

const fn symbol(text: &'static str) -> Query {
    Query::new(text, Kind::Symbol)
}

const fn full(text: &'static str) -> Query {
    Query {
        full: true,
        ..symbol(text)
    }
}

/// Every pinned answer. The searches reach each kind of line an answer can
/// hold; the other tools are each called a few ways.
fn pins() -> Vec<Pin> {
    let several = symbol("Router,Context,Engine");
    let text = Query::new("Context::new()", Kind::Content);
    let grouped = Query::new("let step_1", Kind::Content);
    let regex = Query::new(r"fn use_\d+_0", Kind::Regex);
    let callers = Query::new("new", Kind::Callers);
    let callers_several = Query::new("new,route", Kind::Callers);
    let second_hop = Query::new("enqueue", Kind::Callers);
    let read = |what, args| tool(what, "tilth_read", args);
    let deps = |what, args| tool(what, "tilth_deps", args);
    let grok = |what, args| tool(what, "tilth_grok", args);
    let list = |what, args| tool(what, "tilth_list", args);
    let diff = |what, args| tool(what, "tilth_diff", args);
    // The budget picks how much of the outline fits.
    let outline = |what, budget: u64| {
        let args = json!({"path": "core/engine.rs", "budget": budget});
        tool(what, "tilth_read", args)
    };
    vec![
        search("symbol", symbol("Context"), 0, None),
        search("symbol", symbol("Context"), 2, None),
        search("symbol", symbol("Context"), 2, Some(300)),
        search("symbol", full("Context"), 0, Some(600)),
        search("symbol", full("Handle"), 2, Some(800)),
        search("symbol", full("Handle"), 2, Some(850)),
        search("impls", symbol("Router"), 0, None),
        search("impls", symbol("Router"), 2, Some(400)),
        search("file_overview", symbol("Engine"), 2, None),
        search("file_named", symbol("engine"), 0, None),
        search("gap_at_fence_end", symbol("settle"), 2, None),
        search("typedef_shown_above", symbol("Point"), 2, None),
        search("heading", symbol("Other"), 2, None),
        search("similar_file", symbol("tool"), 0, None),
        search("several", several, 0, Some(600)),
        search("several", several, 2, Some(300)),
        search("several_shown_above", symbol("run,Engine::run"), 2, None),
        search("text", text, 0, None),
        search("text", text, 2, Some(300)),
        search("text_grouped", grouped, 0, None),
        search("regex", regex, 0, None),
        search("regex", regex, 2, Some(300)),
        search("callers", callers, 0, None),
        search("callers", callers, 2, None),
        search("callers", callers, 2, Some(150)),
        search("callers_several", callers_several, 0, None),
        search("callers_several", callers_several, 2, Some(1500)),
        search("callers_second_hop", second_hop, 0, None),
        tool(
            "refused",
            "tilth_search",
            json!({"query": "(", "kind": "regex"}),
        ),
        read("whole", json!({"path": "core/context.rs"})),
        read(
            "mode_signature",
            json!({"path": "core/engine.rs", "mode": "signature"}),
        ),
        outline("outline_full", 135),
        outline("outline_signatures", 127),
        outline("outline_names", 125),
        outline("outline_some_names", 120),
        outline("outline_none", 80),
        read(
            "section_heading",
            json!({"path": "docs/guide.md", "section": "## Other"}),
        ),
        read(
            "sections",
            json!({"path": "core/engine.rs", "sections": ["1-3", "8-10"]}),
        ),
        read("refused", json!({"path": "core/contxt.rs"})),
        deps("by_name", json!({"path": "pkg_00/use_000.rs"})),
        deps("capped", json!({"path": "core/context.rs"})),
        grok("struct", json!({"target": "Engine"})),
        grok("function", json!({"target": "use_0_0"})),
        list("patterns", json!({"patterns": ["core/*.rs", "*.md"]})),
        list("depth1", json!({"patterns": ["**/*.rs"], "depth": 1})),
        diff(
            "two_files",
            json!({"a": "pkg_00/use_000.rs", "b": "pkg_00/use_001.rs"}),
        ),
    ]
}

impl Pin {
    /// The name of the answer's file: the tool and what the call reaches,
    /// and a search's arguments.
    fn name(&self) -> String {
        match &self.call {
            Call::Search {
                query,
                expand,
                budget,
            } => {
                let full = if query.full { "_full" } else { "" };
                let budget = budget.map_or_else(String::new, |b| format!("_budget{b}"));
                format!("search_{}{full}_expand{expand}{budget}", self.what)
            }
            Call::Tool { tool, .. } => {
                format!("{}_{}", tool.trim_start_matches("tilth_"), self.what)
            }
        }
    }

    /// The answer, with the tree's path as `TREE`; a refusal is marked as one.
    fn answer(&self, tree: &Tree) -> String {
        let text = match &self.call {
            Call::Search {
                query,
                expand,
                budget,
            } => cli(*query, &tree.scope, *expand, *budget),
            Call::Tool { tool, args } => {
                let mut args = args.clone();
                args["root"] = json!(tree.scope);
                tool_answer(tool, &args, &tree.scope, false)
            }
        };
        text.replace(&shown::path(&tree.scope).to_string(), "TREE")
    }
}

/// What `tool` answers through the MCP server's dispatch on a server whose
/// root is `root`, in edit mode or not.
fn tool_answer(tool: &str, args: &Value, root: &Path, edit_mode: bool) -> String {
    let services = Services::new(Config::default(), edit_mode, Some(ServerRoot::named(root)));
    pinned_text(dispatch_tool(tool, args, &services))
}

/// A tool's result as it is pinned: an error result is marked as one.
fn pinned_text(result: Result<String, String>) -> String {
    result.unwrap_or_else(|e| format!("[refused]\n{e}"))
}

/// Writes each `(path, text)` under `root`, making its folders.
fn write_files(root: &Path, files: &[(&str, &[u8])]) {
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn answers_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/answers")
}

/// The lines that differ between `pinned` and `now`, each marked `-` or `+`
/// with its line number, along a longest common subsequence.
fn line_diff(pinned: &str, now: &str) -> String {
    let a: Vec<&str> = pinned.split('\n').collect();
    let b: Vec<&str> = now.split('\n').collect();
    // common[i][j]: how many lines a[i..] and b[j..] keep in common.
    let mut common = vec![vec![0_usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            common[i][j] = if a[i] == b[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, String::new());
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            (i, j) = (i + 1, j + 1);
        } else if j == b.len() || (i < a.len() && common[i + 1][j] >= common[i][j + 1]) {
            writeln!(out, "  {:>4} - {}", i + 1, a[i]).unwrap();
            i += 1;
        } else {
            writeln!(out, "  {:>4} + {}", j + 1, b[j]).unwrap();
            j += 1;
        }
    }
    out
}

/// Compares each `(name, answer)` with its file in `tests/answers/`, or
/// writes the file when `TILTH_PIN_ANSWERS` is set, and fails naming every
/// answer that changed.
fn assert_pinned(answers: impl IntoIterator<Item = (String, String)>) {
    let pin_all = env_var("TILTH_PIN_ANSWERS").is_some();
    let dir = answers_dir();
    let mut faults = Vec::new();
    for (name, now) in answers {
        let path = dir.join(format!("{name}.txt"));
        let pinned = tilth_core::program::source::read_source(&path)
            .ok()
            .flatten();
        if pinned.as_deref() == Some(now.as_str()) {
            continue;
        }
        if pin_all {
            std::fs::write(&path, &now).unwrap();
            continue;
        }
        faults.push(pinned.map_or_else(
            || format!("`{name}` has no file {}", shown::path(&path)),
            |pinned| format!("`{name}` changed:\n{}", line_diff(&pinned, &now)),
        ));
    }
    assert!(
        faults.is_empty(),
        "{}\n\nIf the change is meant, pin it with `TILTH_PIN_ANSWERS=1 cargo test -p tilth --lib pinned`, and commit tests/answers/.",
        faults.join("\n\n")
    );
}

#[test]
fn pinned_answers_match_their_files() {
    let tree = Tree::new();
    assert_pinned(pins().iter().map(|pin| (pin.name(), pin.answer(&tree))));
}

#[test]
fn pinned_answer_files_each_have_a_pin() {
    let named: HashSet<String> = pins()
        .iter()
        .map(Pin::name)
        .chain(definitions::names())
        .chain(deps::names())
        .chain(diff::names())
        .chain(grok::names())
        .chain(list::names())
        .chain(map::names())
        .chain(read::names())
        .chain(write::names())
        .map(|name| format!("{name}.txt"))
        .collect();
    let stray: Vec<String> = std::fs::read_dir(answers_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|file| !file.to_str().is_some_and(|f| named.contains(f)))
        .map(|file| shown::path(&file).to_string())
        .collect();
    assert!(
        stray.is_empty(),
        "no pinned answer names {}: delete the file, or add its pin",
        stray.join(", ")
    );
}
