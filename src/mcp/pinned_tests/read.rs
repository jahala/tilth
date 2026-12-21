//! Pinned answers of `tilth_read` over its budget, and of the CLI's read to
//! a terminal and to a pipe, on the spec tree.

use serde_json::json;
use tilth_core::cache::OutlineCache;
use tilth_core::search::walk::{Walk, WalkConfig};
use tilth_core::shown;

use super::{assert_pinned, tool, Pin};
use crate::search::spec_tests::{cli, Kind, Query, Tree};

/// Every pinned `tilth_read` call. Four show a fault #585 names, so the
/// pull request that fixes it changes them.
fn pins() -> Vec<Pin> {
    let read = |what, args| tool(what, "tilth_read", args);
    let batch = |budget: u64| {
        json!({
            "paths": ["core/engine.rs", "docs/guide.md", "core/context.rs", "core/router.rs"],
            "budget": budget,
        })
    };
    vec![
        // Fault: the batch is fitted, then cut again by position, so the
        // last files are gone and not named.
        read("batch_budget200", batch(200)),
        read("batch_budget800", batch(800)),
        read(
            "batch_missing",
            json!({"paths": ["core/context.rs", "core/contxt.rs"]}),
        ),
        // Fault: the first range overflows, and the later ones vanish
        // unnamed.
        read(
            "sections_overflow",
            json!({"path": "core/engine.rs", "sections": ["1-100", "110-112", "128-131"], "budget": 300}),
        ),
        read(
            "full_budget200",
            json!({"path": "core/engine.rs", "full": true, "budget": 200}),
        ),
        read(
            "signature_budget85",
            json!({"path": "core/engine.rs", "mode": "signature", "budget": 85}),
        ),
        read(
            "stripped_budget200",
            json!({"path": "core/engine.rs", "mode": "stripped", "budget": 200}),
        ),
        // Fault: the outline's closing line, which says what it left out,
        // is cut away.
        read(
            "outline_budget60",
            json!({"path": "docs/guide.md", "budget": 60}),
        ),
        // Fault: the hint naming the related files is cut away with the
        // outline's closing line; at 160 both show.
        read(
            "related_budget100",
            json!({"path": "jobs/report.py", "budget": 100}),
        ),
        read(
            "related_budget160",
            json!({"path": "jobs/report.py", "budget": 160}),
        ),
    ]
}

/// The CLI's reads: an outlined file to a terminal, and a file piped with a
/// budget, which reads it whole and cuts it.
const CLI: [&str; 2] = ["read_cli_terminal", "read_cli_piped_budget400"];

pub(super) fn names() -> impl Iterator<Item = String> {
    pins()
        .into_iter()
        .map(|pin| pin.name())
        .chain(CLI.map(str::to_owned))
}

/// What the CLI prints for `tilth jobs/report.py` to a terminal: no flag
/// reads it whole.
fn terminal(tree: &Tree) -> String {
    let walk = Walk::new(&tree.scope, WalkConfig::default());
    let flags = crate::Flags::default();
    crate::run("jobs/report.py", walk, flags, &OutlineCache::new()).unwrap()
}

#[test]
fn read_answers_match_their_files() {
    let tree = Tree::new();
    let piped = cli(
        Query::new("core/engine.rs", Kind::Symbol),
        &tree.scope,
        0,
        Some(400),
    );
    let tree_path = shown::path(&tree.scope).to_string();
    let cli = [terminal(&tree), piped].map(|text| text.replace(&tree_path, "TREE"));
    assert_pinned(
        pins()
            .iter()
            .map(|pin| (pin.name(), pin.answer(&tree)))
            .chain(CLI.map(str::to_owned).into_iter().zip(cli)),
    );
}
