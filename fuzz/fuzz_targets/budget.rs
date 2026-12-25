#![no_main]
//! Fuzz what cuts a response to its budget: for any budget, `prefix` finds
//! the most first steps of any sizes that fit, or none when what prints
//! before them does not.

use libfuzzer_sys::fuzz_target;
use tilth::__fuzz::prefix;

fuzz_target!(|input: (Vec<u16>, u16)| {
    let (sizes, budget) = input;
    check_prefix(&sizes, u64::from(budget));
});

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
