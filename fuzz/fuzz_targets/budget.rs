#![no_main]
//! Fuzz what cuts a response to its budget. For any budget:
//!
//! - `apply` keeps a prefix of any text and adds a note, and the whole
//!   fits unless it kept the first line alone: then that line and its note
//!   are over the budget by themselves;
//! - `prefix` finds the most first steps of any sizes that fit, or none
//!   when what prints before them does not.

use libfuzzer_sys::fuzz_target;
use tilth::__fuzz::{apply, fits, prefix};

/// Where the note `apply` ends a cut with begins.
const APPLY_NOTE: &str = "\n\n... truncated (";

fuzz_target!(|input: (String, Vec<u16>, u16)| {
    let (text, sizes, budget) = input;
    check_apply(&text, u64::from(budget));
    check_prefix(&sizes, u64::from(budget));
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

/// The first of `sizes` is what prints with no step, and each other what a
/// step adds, which may be nothing.
fn check_prefix(sizes: &[u16], budget: u64) {
    let Some(steps) = sizes.len().checked_sub(1) else {
        return;
    };
    let printed = |n: usize| sizes[..=n].iter().copied().map(u64::from).sum::<u64>();
    let longest = (0..=steps).take_while(|&n| printed(n) <= budget).last();
    assert_eq!(
        prefix(steps, |n| printed(n) <= budget),
        longest,
        "budget {budget}: {sizes:?}"
    );
}
