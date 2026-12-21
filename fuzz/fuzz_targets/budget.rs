#![no_main]
//! Fuzz the two budget fitters. For any text and any budget:
//!
//! - `apply` keeps a prefix of its input and adds a note, and the whole
//!   fits unless it kept the first line alone: then that line and its note
//!   are over the budget by themselves;
//! - `Sections::fit` fits unless it kept the head alone, and every line it
//!   shows is a whole line of the response or a line it adds to count what
//!   it left out.

use std::collections::HashSet;

use libfuzzer_sys::fuzz_target;
use tilth::__fuzz::{apply, fit_sections, fits};

/// Where the note `apply` ends a cut with begins.
const APPLY_NOTE: &str = "\n\n... truncated (";

fuzz_target!(|input: (String, Vec<(String, Vec<String>)>, u16)| {
    let (text, sections, budget) = input;
    let budget = u64::from(budget);
    check_apply(&text, budget);
    check_fit(text, sections, budget);
});

fn check_apply(text: &str, budget: u64) {
    let out = apply(text, budget);
    let kept = out
        .rsplit_once(APPLY_NOTE)
        .map_or(out.as_str(), |(kept, _)| kept);
    let first_line = text.split_once('\n').map_or("", |(line, _)| line);
    assert!(text.starts_with(kept), "budget {budget}: {out:?}");
    assert!(
        fits(&out, budget) || kept == first_line,
        "budget {budget}: {out:?}"
    );
}

fn check_fit(head: String, sections: Vec<(String, Vec<String>)>, budget: u64) {
    let head = ending_in_a_break(head);
    let sections = sections
        .into_iter()
        .map(|(heading, entries)| (ending_in_a_break(heading), entries))
        .collect();
    let (whole, out) = fit_sections(head.clone(), sections, budget);
    let head_alone = out
        .strip_prefix(&head)
        .and_then(|rest| rest.strip_prefix('\n'))
        .is_some_and(|note| !note.contains('\n'));
    assert!(fits(&out, budget) || head_alone, "budget {budget}: {out:?}");
    let shown: HashSet<&str> = whole.lines().collect();
    let added = |line: &str| {
        line.is_empty() || line.starts_with("  ... ") || line.starts_with("... truncated: ")
    };
    for line in out.lines() {
        assert!(
            shown.contains(line) || added(line),
            "budget {budget}: {line:?} is not a whole line of {whole:?}"
        );
    }
}

/// `text`, which `Sections` keeps whole, as its head and headings end.
fn ending_in_a_break(mut text: String) -> String {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}
