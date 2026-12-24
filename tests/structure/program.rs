//! The library's list for the program holds what the program uses, no more.
//!
//! `tilth_core::program` re-exports by name what the program uses beyond the
//! library's API. A re-export is a use to the compiler, so an item the program
//! no longer uses would stay on the list, and in the library, unseen.

use std::collections::BTreeSet;

use crate::source::{files, leaves, Token};

const LIBRARY: &str = "crates/tilth-core/src/lib.rs";
const PROGRAM: [&str; 2] = ["src/lib.rs", "src/main.rs"];

/// An item of the list, by its group and its name.
type Item = (String, String);

/// The items the list's `code` re-exports.
fn listed(code: &[Token]) -> BTreeSet<Item> {
    let mut group = "";
    let mut items = BTreeSet::new();
    for (at, token) in code.iter().enumerate() {
        match token.text {
            "mod" => group = code[at + 1].text,
            "use" => {
                let mut names = Vec::new();
                leaves(&code[at + 1..], &[], &mut names);
                let last = names
                    .into_iter()
                    .filter_map(|named| named.path.last().cloned());
                items.extend(last.map(|name| (group.to_owned(), name)));
            }
            _ => {}
        }
    }
    items
}

/// The items of the list `code` names: `source::read` as
/// `tilth_core::program::source::read`, in a `use` or not, or, in a file that
/// takes the group `source` in, as `source::read`.
fn used(code: &[Token]) -> BTreeSet<Item> {
    let mut names = Vec::new();
    for (at, token) in code.iter().enumerate() {
        if token.text == "tilth_core" {
            leaves(&code[at..], &[], &mut names);
        }
    }
    let mut groups = BTreeSet::new();
    let mut items = BTreeSet::new();
    for named in &names {
        match named.path.get(1..).unwrap_or_default() {
            [program, group] if program == "program" => {
                groups.insert(group.as_str());
            }
            [program, group, item, ..] if program == "program" => {
                if item == "self" {
                    groups.insert(group.as_str());
                }
                items.insert((group.clone(), item.clone()));
            }
            _ => {}
        }
    }
    for words in code.windows(3) {
        if words[1].text == "::" && groups.contains(words[0].text) {
            items.insert((words[0].text.to_owned(), words[2].text.to_owned()));
        }
    }
    items
}

#[test]
fn every_item_on_the_list_is_one_the_program_uses() {
    let library = files(LIBRARY);
    let list = library.iter().find(|file| file.module == ["program"]);
    let listed = list.map(|file| listed(&file.code())).unwrap_or_default();
    assert!(!listed.is_empty(), "the list is not read");

    let program = PROGRAM.into_iter().flat_map(files);
    let used: BTreeSet<Item> = program.flat_map(|file| used(&file.code())).collect();
    let unused: Vec<&Item> = listed.difference(&used).collect();
    assert!(unused.is_empty(), "the program uses none of {unused:?}");
}
