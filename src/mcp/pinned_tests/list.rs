//! Pinned answers of `tilth_list`'s tree over its budget, and of the CLI's
//! flat list of a glob, on the spec tree.

use serde_json::json;
use tilth_core::shown;

use super::{assert_pinned, tool, Pin};
use crate::search::spec_tests::{cli, Kind, Query, Tree};

/// The tree of every Rust file at budgets that cut it. Fault, named in
/// #585: the tree is cut by position, so each shows one corner and names
/// none of the folders after it.
fn pins() -> Vec<Pin> {
    let tree = |what, budget: u64| {
        let args = json!({"patterns": ["**/*.rs"], "budget": budget});
        tool(what, "tilth_list", args)
    };
    vec![
        tree("tree_budget50", 50),
        tree("tree_budget150", 150),
        tree("tree_budget400", 400),
    ]
}

/// The CLI's flat list: a glob over more files than it lists, the same at
/// a budget, and a glob that matches nothing. Fault, named in #585: at the
/// budget the header still says 20 files over 2, and the line counting the
/// rest is cut away.
const CLI: [(&str, &str, Option<u64>); 3] = [
    ("list_cli", "*.rs", None),
    ("list_cli_budget80", "*.rs", Some(80)),
    ("list_cli_none", "*.zig", None),
];

pub(super) fn names() -> impl Iterator<Item = String> {
    pins()
        .into_iter()
        .map(|pin| pin.name())
        .chain(CLI.map(|(name, ..)| name.to_owned()))
}

#[test]
fn list_answers_match_their_files() {
    let tree = Tree::new();
    let tree_path = shown::path(&tree.scope).to_string();
    // The CLI reads a query with a glob's characters as a glob.
    let flat = CLI.map(|(name, glob, budget)| {
        let text = cli(Query::new(glob, Kind::Symbol), &tree.scope, 0, budget);
        (name.to_owned(), text.replace(&tree_path, "TREE"))
    });
    assert_pinned(
        pins()
            .iter()
            .map(|pin| (pin.name(), pin.answer(&tree)))
            .chain(flat),
    );
}
