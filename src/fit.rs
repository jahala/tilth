//! What every tool's fit to a budget shares: whether a text fits, the line
//! that says what a cut left out, and the longest prefix of steps that fits.
//! Each tool keeps its own order of steps and its own printer.

use crate::format::noun;
use crate::types::estimate_tokens;

/// Whether `text` fits in `budget` tokens, by tilth's own estimate.
pub(crate) fn fits(text: &str, budget: u64) -> bool {
    estimate_tokens(text.len() as u64) <= budget
}

/// The most bytes [`fits`] allows in `budget` tokens.
pub(crate) fn bytes(budget: u64) -> usize {
    usize::try_from(budget.saturating_mul(4)).unwrap_or(usize::MAX)
}

/// The last line of a response a budget cut: what was left out, and how to
/// get it.
pub(crate) fn left_out(what: &str, budget: u64, how: &str) -> String {
    format!("... truncated: {what} left out (budget: {budget}). {how}")
}

/// Each count of `counts` that is not zero with its noun, singular or
/// plural, as a list: `7 matches, 2 expansions and 1 section`.
pub(crate) fn counted<const N: usize>(counts: [(usize, (&str, &str)); N]) -> String {
    let mut what: Vec<String> = counts
        .into_iter()
        .filter(|&(n, _)| n > 0)
        .map(|(n, (one, many))| format!("{n} {}", noun(n, one, many)))
        .collect();
    let last = what.pop().unwrap_or_default();
    if what.is_empty() {
        last
    } else {
        format!("{} and {last}", what.join(", "))
    }
}

/// The largest `n` in `0..=steps` for which `fits(n)` holds, or `None` when
/// `fits(0)` does not. A binary search, so `fits` must hold for every `n`
/// below one it holds for: a longer prefix never prints shorter. A `fits`
/// that breaks this still gets an `n` that fits, maybe not the largest;
/// debug builds panic when the one below the answer does not fit.
pub(crate) fn prefix(steps: usize, fits: impl Fn(usize) -> bool) -> Option<usize> {
    if !fits(0) {
        return None;
    }
    let (mut lo, mut hi) = (0, steps);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    debug_assert!(
        lo == 0 || fits(lo - 1),
        "the first {lo} steps fit and the first {} do not: a longer prefix printed shorter",
        lo - 1
    );
    Some(lo)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Over every `steps` up to 24 and every threshold up to one past it,
    /// the answer is the threshold capped at `steps`: it fits, and one more
    /// fits only past `steps`. When nothing fits there is no answer.
    #[test]
    fn prefix_finds_the_largest_n_that_fits() {
        for steps in 0..=24 {
            for threshold in 0..=steps + 1 {
                assert_eq!(
                    prefix(steps, |n| n <= threshold),
                    Some(threshold.min(steps)),
                    "steps {steps}, threshold {threshold}"
                );
            }
            assert_eq!(prefix(steps, |_| false), None, "steps {steps}");
        }
    }

    /// A `fits` that holds at 2 but not at 1 breaks the contract at the
    /// boundary the search lands on.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a longer prefix printed shorter")]
    fn prefix_rejects_a_fits_that_holds_above_a_gap() {
        let _ = prefix(4, |n| n != 1 && n != 3);
    }
}
