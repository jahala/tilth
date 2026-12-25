//! What each tool does with a server's root that holds every project: the
//! root of the file system or the home folder (#530).

use std::path::Path;

use serde_json::{Value, json};
use tilth_core::program::canonical;

use super::calls::{Services, dispatch_tool};
use super::tools::tool_definitions;
use crate::config::Config;
use crate::format::line_hash;
use crate::git::tests::{git, repo};
use crate::scope::{Scope, ServerRoot};

const LIB: &str = "pub fn target() {}";

/// A home folder that is a repository with a change to its `lib.rs`.
fn home() -> tempfile::TempDir {
    let home = repo();
    let lib = home.path().join("lib.rs");
    std::fs::write(&lib, "").unwrap();
    git(home.path(), &["add", "lib.rs"]);
    git(home.path(), &["commit", "-qm", "one"]);
    std::fs::write(&lib, LIB).unwrap();
    home
}

/// An edit-mode server the host started in `dir`, for a user at `home`.
fn started_in(dir: &Path, home: &Path) -> Services {
    let home = canonical::path(home).unwrap();
    let root = ServerRoot::found(dir.to_path_buf(), Some(&home));
    Services::new(Config::default(), true, Some(root))
}

/// Arguments for `tool` that leave the folder to the server, about the
/// `lib.rs` in `dir`. The write puts back what the line holds.
fn unplaced_call(tool: &str, dir: &Path) -> Value {
    match tool {
        "tilth_read" => json!({ "path": "lib.rs" }),
        "tilth_search" => json!({ "query": "target" }),
        "tilth_list" => json!({ "patterns": ["*.rs"] }),
        "tilth_deps" => json!({ "path": dir.join("lib.rs") }),
        "tilth_grok" => json!({ "target": "target" }),
        "tilth_diff" => json!({}),
        "tilth_write" => {
            let start = format!("1:{:03x}", line_hash(LIB.as_bytes()));
            json!({ "files": [
                { "path": "lib.rs", "edits": [{ "start": start, "content": LIB }] },
            ] })
        }
        other => panic!("give {other} a call here that leaves the folder to the server"),
    }
}

/// Each tool, with its answer to a call that leaves the folder to the server
/// `services`, but for the arguments in `also`.
fn answers(services: &Services, dir: &Path, also: &Value) -> Vec<(String, Result<String, String>)> {
    let tools = tool_definitions(true);
    let names = tools.iter().map(|tool| tool["name"].as_str().unwrap());
    names
        .map(|name| {
            let mut args = unplaced_call(name, dir);
            for (argument, value) in also.as_object().unwrap() {
                args[argument] = value.clone();
            }
            (name.to_string(), dispatch_tool(name, &args, services))
        })
        .collect()
}

#[test]
fn no_tool_looks_through_a_folder_that_holds_every_project_unasked() {
    let home = home();
    let top = home.path().ancestors().last().unwrap();
    for root in [top, home.path()] {
        let services = started_in(root, home.path());
        // So a tool that breaks the rule still walks nothing here.
        services.cancel.set();
        for (tool, answer) in answers(&services, home.path(), &json!({})) {
            assert!(
                answer
                    .as_ref()
                    .is_err_and(|e| e.contains("\"root\" to an absolute checkout directory")),
                "{tool} in {root:?} answered {answer:?}"
            );
        }
    }
}

#[test]
fn every_tool_answers_in_the_home_folder_for_a_call_that_names_it() {
    let home = home();
    let services = started_in(home.path(), home.path());
    for (tool, answer) in answers(&services, home.path(), &json!({ "root": home.path() })) {
        assert!(answer.is_ok(), "{tool} answered {answer:?}");
    }
}

/// A search of a file system's root the caller names is not refused. Its
/// scope is resolved and not walked.
#[test]
fn a_scope_that_names_the_file_systems_root_is_taken() {
    let home = home();
    let top = home.path().ancestors().last().unwrap();
    let services = started_in(top, home.path());
    let scope = crate::scope::mcp(
        top.to_str(),
        None,
        services.root.as_ref(),
        services.config.walk,
    );
    assert_eq!(scope, Ok((Scope::Dir(top.to_path_buf()), None)));
}

/// A search in a server at the file system's root, for a folder it names.
#[test]
fn a_scope_is_searched_whatever_the_servers_root() {
    let home = home();
    let top = home.path().ancestors().last().unwrap();
    let services = started_in(top, home.path());
    let args = json!({ "query": "target", "scope": home.path() });
    let answer = dispatch_tool("tilth_search", &args, &services).unwrap();
    assert!(answer.contains("lib.rs:1"), "{answer}");
}

/// A call whose absolute paths say where it works needs no folder besides.
/// Callers to count are looked for in one, so a blast does.
#[test]
fn absolute_paths_need_no_other_folder() {
    let home = home();
    let lib = home.path().join("lib.rs");
    let new = home.path().join("new.rs");
    let services = started_in(home.path(), home.path());
    let write =
        json!({ "files": [{ "path": new, "mode": "overwrite", "content": "fn f() {}\n" }] });
    let pair = json!({ "a": lib, "b": new });
    let scoped = json!({ "scope": lib });
    for (tool, args) in [
        ("tilth_write", write),
        ("tilth_diff", pair.clone()),
        ("tilth_diff", scoped),
    ] {
        let answer = dispatch_tool(tool, &args, &services);
        assert!(answer.is_ok(), "{tool} {args} answered {answer:?}");
    }
    let mut blast = pair;
    blast["blast"] = true.into();
    let refused = dispatch_tool("tilth_diff", &blast, &services).unwrap_err();
    assert!(refused.contains("the home folder"), "{refused}");
}
