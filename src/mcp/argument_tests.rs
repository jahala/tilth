//! What every tool does with its arguments: a per-call `gitignore`, a value of
//! the wrong type or out of range, one that is empty, and a name the tool does
//! not take.

use std::path::Path;

use serde_json::{Value, json};
use tilth_core::program::{canonical, shown};

use super::call_tests::call_tool;
use super::calls::{Services, dispatch_tool};
use super::tools::tool_definitions;
use crate::config::Config;
use crate::scope::ServerRoot;

/// A call's `gitignore` argument decides for that call alone; without
/// one, the server's setting decides.
#[test]
fn a_calls_gitignore_argument_wins_over_the_server_setting() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("ignored")).unwrap();
    std::fs::write(tmp.path().join(".gitignore"), "ignored/\n").unwrap();
    std::fs::write(tmp.path().join("ignored/hidden.rs"), "fn needle() {}\n").unwrap();
    let scope = tmp.path().to_str().unwrap();
    let calls = [
        (
            "tilth_list",
            json!({ "scope": scope, "patterns": ["*.rs"] }),
        ),
        ("tilth_search", json!({ "scope": scope, "query": "needle" })),
    ];
    for (tool, args) in calls {
        let hidden_found = |server: bool, call: Option<bool>| {
            let mut config = Config::default();
            config.walk.respect_gitignore = server;
            let mut args = args.clone();
            if let Some(call) = call {
                args["gitignore"] = call.into();
            }
            dispatch_tool(tool, &args, &Services::new(config, false, None))
                .unwrap()
                .contains("hidden.rs")
        };
        assert!(hidden_found(false, None), "{tool}");
        assert!(!hidden_found(true, None), "{tool}");
        assert!(hidden_found(true, Some(false)), "{tool}");
        assert!(!hidden_found(false, Some(true)), "{tool}");
    }
}

/// A tree where `.gitignore` hides the only caller of `target`, so a walk
/// that honours it sees a different project than one that does not.
fn tree_with_an_ignored_caller() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("src")).unwrap();
    std::fs::create_dir(dir.join("ignored")).unwrap();
    std::fs::write(dir.join(".gitignore"), "ignored/\n").unwrap();
    std::fs::write(dir.join("src/lib.rs"), LIB).unwrap();
    std::fs::write(
        dir.join("src/next.rs"),
        "pub fn target() -> u8 {\n    1\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("ignored/caller.rs"),
        "use crate::lib::target;\n\nfn call() {\n    target();\n}\n",
    )
    .unwrap();
    tmp
}

/// What `src/lib.rs` holds before a call writes to it.
const LIB: &str = "pub fn target() {}\n";

/// One call to every tool that does not advertise `gitignore`, on `dir`,
/// each with whether its answer depends on what a walk sees.
fn calls_without_gitignore(dir: &Path) -> [(&'static str, bool, Value); 5] {
    let scope = dir.to_str().unwrap();
    let lib = dir.join("src/lib.rs");
    let lib = lib.to_str().unwrap();
    let next = dir.join("src/next.rs");
    let anchor = crate::anchor::Anchor::of(1, LIB.trim_end()).to_string();
    [
        ("tilth_read", false, json!({ "path": lib })),
        (
            "tilth_grok",
            true,
            json!({ "target": "target", "scope": scope }),
        ),
        ("tilth_deps", true, json!({ "path": lib, "scope": scope })),
        (
            "tilth_diff",
            true,
            json!({ "a": lib, "b": next.to_str().unwrap(), "blast": true, "root": scope }),
        ),
        (
            "tilth_write",
            true,
            json!({ "root": scope, "files": [{
                "path": "src/lib.rs",
                "edits": [{ "start": anchor, "content": "pub fn target() -> u8 {\n    1\n}" }],
            }] }),
        ),
    ]
}

/// #407: the server's setting decides what the walk of a tool that does
/// not advertise `gitignore` sees, and (#513) a per-call `gitignore`, of
/// any value, is refused as an argument the tool does not take.
#[test]
fn tools_that_do_not_advertise_gitignore_refuse_it() {
    let tmp = tree_with_an_ignored_caller();
    let answer = |tool: &str, args: &Value, server: bool| {
        std::fs::write(tmp.path().join("src/lib.rs"), LIB).unwrap();
        let mut config = Config::default();
        config.walk.respect_gitignore = server;
        dispatch_tool(tool, args, &Services::new(config, true, None))
    };
    for (tool, walks, args) in calls_without_gitignore(tmp.path()) {
        let [off, on] = [false, true].map(|server| answer(tool, &args, server).unwrap());
        assert_eq!(
            off != on,
            walks,
            "{tool}: the server's setting must decide what a walk sees"
        );
        for call in [Value::Bool(false), Value::Bool(true), "yes".into()] {
            let mut args = args.clone();
            args["gitignore"] = call.clone();
            let refusal = answer(tool, &args, false).unwrap_err();
            assert!(
                refusal.starts_with(&format!("unknown argument \"gitignore\"; {tool} takes \"")),
                "{tool} with gitignore {call}: {refusal}"
            );
        }
    }
}

/// #407: only the tools that advertise `gitignore` refuse a value that is
/// not a boolean.
#[test]
fn only_the_tools_that_advertise_gitignore_refuse_a_non_boolean_one() {
    let tmp = tree_with_an_ignored_caller();
    let scope = tmp.path().to_str().unwrap();
    let calls = [
        (
            "tilth_list",
            json!({ "scope": scope, "patterns": ["*.rs"], "gitignore": "yes" }),
        ),
        (
            "tilth_search",
            json!({ "scope": scope, "query": "target", "gitignore": "yes" }),
        ),
    ];
    for (tool, args) in calls {
        assert_eq!(
            dispatch_tool(tool, &args, &Services::new(Config::default(), false, None)),
            Err("gitignore must be a boolean, got \"yes\"".to_string()),
            "{tool}"
        );
    }
}

/// One call to every tool on `dir` that succeeds as given, on a server
/// rooted at `dir`. The write puts back what the file holds, so every
/// call of it answers the same.
fn valid_calls(dir: &Path) -> [(&'static str, Value); 7] {
    let lib = dir.join("src/lib.rs");
    let next = dir.join("src/next.rs");
    [
        ("tilth_search", json!({ "query": "target" })),
        ("tilth_read", json!({ "path": lib })),
        ("tilth_list", json!({ "patterns": ["*.rs"] })),
        ("tilth_deps", json!({ "path": lib })),
        ("tilth_grok", json!({ "target": "target" })),
        ("tilth_diff", json!({ "a": lib, "b": next })),
        (
            "tilth_write",
            json!({ "files": [{
                "path": lib, "mode": "overwrite", "overwrite": true, "content": LIB,
            }] }),
        ),
    ]
}

/// Values an argument its schema describes as `property` refuses: first
/// values of another type, then values of its type out of its range.
fn refused_values(property: &Value) -> Vec<Value> {
    let mut values = match property["type"].as_str() {
        Some("string") => vec![json!(5), json!(true)],
        Some("number") => vec![json!("300"), json!(true), json!(-1), json!(2.5)],
        Some("boolean") => vec![json!("yes"), json!(1)],
        Some("array") => vec![json!("*.rs"), json!([5])],
        other => panic!("no refused values for a property of type {other:?}"),
    };
    if property.get("enum").is_some() {
        values.push(json!("nope"));
    }
    values
}

/// Every argument of every tool refuses a value of the wrong type or out
/// of range, with a message that names the argument and what was sent.
/// Before #350 most of these answered as if the argument were absent.
#[test]
fn every_argument_refuses_a_wrong_type_or_an_out_of_range_value() {
    let tmp = tree_with_an_ignored_caller();
    let services = Services::new(Config::default(), true, Some(ServerRoot::named(tmp.path())));
    let schemas = tool_definitions(true);
    for (tool, base) in valid_calls(tmp.path()) {
        dispatch_tool(tool, &base, &services).unwrap_or_else(|e| panic!("{tool}: {e}"));
        let schema = schemas.iter().find(|t| t["name"] == tool).unwrap();
        let properties = schema["inputSchema"]["properties"].as_object().unwrap();
        for (name, property) in properties {
            for value in refused_values(property) {
                let mut args = base.clone();
                args[name] = value.clone();
                let answer = dispatch_tool(tool, &args, &services);
                let named = answer.as_ref().is_err_and(|e| {
                    e.starts_with(&format!("{name} must be "))
                        && e.ends_with(&format!(", got {value}"))
                });
                assert!(named, "{tool} with {name}: {value} answered {answer:.200?}");
            }
        }
    }
}

/// `null`, an empty string and an empty array read as an argument not
/// given, since some clients send one for every optional argument.
#[test]
fn null_and_empty_arguments_read_as_absent() {
    let tmp = tree_with_an_ignored_caller();
    let services = Services::new(Config::default(), true, Some(ServerRoot::named(tmp.path())));
    let schemas = tool_definitions(true);
    for (tool, base) in valid_calls(tmp.path()) {
        let schema = schemas.iter().find(|t| t["name"] == tool).unwrap();
        for name in schema["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
        {
            let mut absent = base.clone();
            absent.as_object_mut().unwrap().remove(name);
            let expected = dispatch_tool(tool, &absent, &services);
            for empty in [Value::Null, "".into(), json!([])] {
                let mut args = absent.clone();
                args[name] = empty.clone();
                assert_eq!(
                    dispatch_tool(tool, &args, &services),
                    expected,
                    "{tool} with {name}: {empty}"
                );
            }
        }
    }
}

/// Every tool refuses a `root` that is no folder, in the same words. A path
/// mistyped, or to a worktree since removed, would answer that the symbol or
/// the file does not exist.
#[test]
fn every_tool_refuses_a_root_that_is_no_folder() {
    let tmp = tree_with_an_ignored_caller();
    let services = Services::new(Config::default(), true, Some(ServerRoot::named(tmp.path())));
    for (tool, mut args) in valid_calls(tmp.path()) {
        for root in [tmp.path().join("removed"), tmp.path().join("src/lib.rs")] {
            args["root"] = json!(root);
            assert_eq!(
                dispatch_tool(tool, &args, &services),
                Err(format!(
                    "root \"{}\" is not a valid directory. Set \"root\" to an absolute \
                     checkout directory.",
                    shown::path(&root)
                )),
                "{tool}"
            );
        }
    }
}

/// Arguments that are not an object are refused; absent ones are none.
#[test]
fn arguments_that_are_not_an_object_are_refused() {
    let services = Services::new(Config::default(), false, None);
    let answer = dispatch_tool("tilth_diff", &json!(["a"]), &services);
    assert_eq!(
        answer,
        Err("arguments must be an object, got [\"a\"]".to_string())
    );
    assert_eq!(
        dispatch_tool("tilth_search", &Value::Null, &services),
        Err("missing required parameter: query".to_string())
    );
}

/// The arguments a refusal says `tool` takes: the quoted names after
/// its `takes`, on each line.
fn named_in(refusal: &str, tool: &str) -> Vec<String> {
    refusal
        .lines()
        .flat_map(|line| {
            let (_, takes) = line
                .split_once(&format!("; {tool} takes "))
                .unwrap_or_else(|| panic!("not a refusal of {tool}: {line}"));
            takes
                .split(", ")
                .map(|name| name.trim_matches('"').to_string())
        })
        .collect()
}

/// Every tool refuses a name its schema does not list, before it does
/// anything else, and names arguments the tool takes: the nearest of the
/// same meaning, or every one when none is near.
#[test]
fn every_tool_refuses_an_argument_its_schema_does_not_list() {
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(Config::default(), true, Some(ServerRoot::named(dir.path())));
    for tool in tool_definitions(true) {
        let name = tool["name"].as_str().unwrap();
        let takes: Vec<&String> = tool["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        for sent in ["zzz", "file", "ref", "type", "dir", "offset", "q"] {
            let arguments = json!({ sent: "x" });
            let (text, is_error) = call_tool(&services, name, &arguments);
            assert!(is_error, "{name} {arguments}: {text}");
            assert!(
                text.starts_with(&format!("unknown argument \"{sent}\"; {name} takes \"")),
                "{name} {arguments}: {text}"
            );
            for named in named_in(&text, name) {
                assert!(
                    takes.contains(&&named),
                    "{name} does not take {named}: {text}"
                );
            }
        }
    }
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "a refused call wrote a file"
    );
}

/// The reproductions of #513, each refused with the argument it meant.
#[test]
fn each_reproduction_is_refused_with_the_argument_it_meant() {
    let services = Services::new(Config::default(), true, None);
    let rows = [
        (
            "tilth_diff",
            json!({ "ref": "HEAD~1" }),
            "unknown argument \"ref\"; tilth_diff takes \"source\"",
        ),
        (
            "tilth_read",
            json!({ "path": "/x/context.go", "offset": 100, "limit": 10 }),
            "unknown arguments \"limit\", \"offset\"; tilth_read takes \"section\"",
        ),
        (
            "tilth_search",
            json!({ "query": "ServeHTTP", "type": "callers" }),
            "unknown argument \"type\"; tilth_search takes \"kind\"",
        ),
        (
            "tilth_search",
            json!({ "query": "x", "path": "gin.go" }),
            "unknown argument \"path\"; tilth_search takes \"glob\"",
        ),
    ];
    for (tool, arguments, refusal) in rows {
        assert_eq!(
            call_tool(&services, tool, &arguments),
            (refusal.to_string(), true),
            "{tool} {arguments}"
        );
    }
}

/// Two unknown names with different nearest arguments, and one with
/// none near, are refused in one answer, a line each.
#[test]
fn every_unknown_argument_is_refused_in_one_answer() {
    let services = Services::new(Config::default(), true, None);
    let arguments = json!({ "query": "x", "type": "regex", "path": "a.go", "zzz": 1 });
    assert_eq!(
        call_tool(&services, "tilth_search", &arguments).0,
        "unknown argument \"path\"; tilth_search takes \"glob\"\n\
         unknown argument \"type\"; tilth_search takes \"kind\"\n\
         unknown argument \"zzz\"; tilth_search takes \"budget\", \"context\", \
         \"expand\", \"full\", \"gitignore\", \"glob\", \"kind\", \"query\", \"root\", \"scope\""
    );
}

/// A tool a mode does not offer is unknown, whatever its arguments.
#[test]
fn a_tool_the_mode_does_not_offer_is_unknown_before_its_arguments() {
    let services = Services::new(Config::default(), false, None);
    let arguments = json!({ "zzz": 1 });
    assert_eq!(
        call_tool(&services, "tilth_write", &arguments),
        ("unknown tool: tilth_write".to_string(), true)
    );
}

/// An unknown name in a `files` entry, or in one of its `edits`, fails
/// that file alone, in its own section.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: the test reads the files it checks directly"
)]
fn an_unknown_name_in_an_entry_fails_that_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    std::fs::write(root.join("e.txt"), "one\n").unwrap();
    let services = Services::new(Config::default(), true, Some(ServerRoot::named(&root)));
    let anchor = crate::anchor::Anchor::of(1, "one").to_string();
    let arguments = json!({
        "files": [
            { "path": "a.txt", "mode": "overwrite", "contents": "a\n" },
            { "path": "e.txt", "edits": [{ "line": anchor, "content": "two" }] },
            { "file": "b.txt", "mode": "overwrite", "content": "b\n" },
            { "path": "c.txt", "mode": "overwrite", "content": "c\n" },
        ],
    });
    let (text, is_error) = call_tool(&services, "tilth_write", &arguments);
    assert!(!is_error, "{text}");
    for section in [
        "## e.txt\nerror: edit[0]: unknown argument \"line\"; edits[] takes \"start\"",
        "## a.txt\nerror: unknown argument \"contents\"; files[] takes \"content\"",
        "## files[2]\nerror: unknown argument \"file\"; files[] takes \"path\"",
    ] {
        assert!(text.contains(section), "no {section:?} in:\n{text}");
    }
    assert_eq!(std::fs::read_to_string(root.join("c.txt")).unwrap(), "c\n");
    assert_eq!(
        std::fs::read_to_string(root.join("e.txt")).unwrap(),
        "one\n"
    );
    assert!(!root.join("a.txt").exists() && !root.join("b.txt").exists());
}
