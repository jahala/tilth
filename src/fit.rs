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
/// below one it holds for: a longer prefix never prints shorter. A debug
/// build panics when the step below the answer breaks that; a release build
/// still gives an `n` that fits, maybe not the largest.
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
        "{lo} steps fit and {} do not",
        lo - 1
    );
    Some(lo)
}

/// The text of the most first steps, of `steps`, that fit `budget` with the
/// lines that count the rest, as `cut` prints them; that of none when no
/// step fits.
///
/// Those lines shrink as more is kept, so with them a longer prefix can
/// print shorter. `bare` prints a prefix without them, where it cannot:
/// [`prefix`] finds the most steps that could fit there, and the few whose
/// room the lines need come off the end.
pub(crate) fn longest(
    steps: usize,
    budget: u64,
    bare: impl Fn(usize) -> String,
    cut: impl Fn(usize) -> String,
) -> String {
    let most = prefix(steps, |n| fits(&bare(n), budget)).unwrap_or(0);
    (1..=most)
        .rev()
        .map(&cut)
        .find(|text| fits(text, budget))
        .unwrap_or_else(|| cut(0))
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

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "2 steps fit and 1 do not")]
    fn prefix_panics_when_a_longer_prefix_prints_shorter() {
        prefix(4, |n| n == 0 || n == 2);
    }

    /// At every budget the answer is the longest text with its count line
    /// that fits, though that line can shrink by more than a step adds.
    #[test]
    fn longest_finds_the_most_steps_that_fit_with_their_count() {
        let bare = |n: usize| "-".repeat(n);
        let cut = |n: usize| match 11 - n {
            0 => bare(n),
            left => format!("{}{}", bare(n), "x".repeat(8 * left.to_string().len())),
        };
        assert!(cut(2).len() < cut(1).len());
        for budget in 0..=8 {
            let most = (0..=11).rev().find(|&n| fits(&cut(n), budget));
            let expected = cut(most.unwrap_or(0));
            assert_eq!(longest(11, budget, bare, cut), expected, "{budget}");
        }
    }
}
