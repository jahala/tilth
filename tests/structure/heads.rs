//! Every module opens with a heading that says what it is for.
//!
//! No other place says it: `CLAUDE.md` names the folders and points here, so
//! a module without a heading is one a reader has to open to know.

use crate::source::{File, files};

const CRATES: [&str; 3] = ["src/lib.rs", "src/main.rs", "crates/tilth-core/src/lib.rs"];

/// Whether `source` opens with a `//!` line that has words.
fn has_heading(source: &str) -> bool {
    let first = source.lines().next().unwrap_or_default();
    first
        .strip_prefix("//!")
        .is_some_and(|heading| !heading.trim().is_empty())
}

#[test]
fn every_module_opens_with_a_heading() {
    let modules: Vec<File> = CRATES.into_iter().flat_map(files).collect();
    assert!(modules.len() > CRATES.len(), "the modules are not read");
    let without: Vec<_> = modules
        .iter()
        .filter(|module| !has_heading(&module.source))
        .map(|module| &module.path)
        .collect();
    assert!(
        without.is_empty(),
        "say what each of these is for in a `//!` line at its top: {without:#?}"
    );
}

#[test]
fn a_heading_is_the_first_line_and_has_words() {
    assert!(has_heading("//! What it is for.\n"));
    assert!(!has_heading(""));
    assert!(!has_heading("use std::fmt;\n"));
    assert!(!has_heading("//!\n"));
    assert!(!has_heading("/// The item below.\n"));
    assert!(!has_heading("\n//! What it is for.\n"));
}
