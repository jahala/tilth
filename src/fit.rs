//! What every tool's fit to a budget shares: whether a text fits, the line
//! that says what a cut left out, and the longest prefix of steps that fits.
//! Each tool keeps its own order of steps and its own printer.

use tilth_core::LineRange;

use crate::format::{self, argument, noun, section};
use crate::types::estimate_tokens;

/// Default cap on every MCP tool response when the call gives no `budget`.
/// The tools ask the host to show longer answers than this whole
/// (`mcp::tools::definitions`), so tilth decides what is left out, and says
/// it. Each tool keeps the longest prefix of its own steps that fits, but
/// `tilth_write` leaves out the echo of what it wrote, never the write or the
/// statement of it. The CLI has the same default, except for a file read and `--map`,
/// which have none.
pub const DEFAULT_BUDGET: u64 = 24_000;

/// Whether `text` fits in `budget` tokens, by tilth's own estimate.
pub(crate) fn fits(text: &str, budget: u64) -> bool {
    estimate_tokens(text.len() as u64) <= budget
}

/// The most bytes [`fits`] allows in `budget` tokens.
pub(crate) fn bytes(budget: u64) -> usize {
    usize::try_from(budget.saturating_mul(4)).unwrap_or(usize::MAX)
}

/// What a part of an answer may print in: the tokens it may take, and the
/// `budget` of the call, which the line on what it leaves out names. A larger
/// one is what shows more, whatever share of it the part had.
#[derive(Clone, Copy)]
pub struct Room {
    pub tokens: u64,
    pub budget: u64,
}

impl Room {
    /// The room of an answer of one part.
    pub(crate) fn whole(budget: u64) -> Self {
        Self {
            tokens: budget,
            budget,
        }
    }
}

/// The line on what an answer left out: what and how much, the `budget` when
/// that is what cut it, so that a larger one shows more, and how to get it.
pub(crate) fn left_out(what: &str, budget: Option<u64>, how: &str) -> String {
    let budget = budget.map_or_else(String::new, |budget| format!(" (budget: {budget})"));
    format!("... truncated: {what} left out{budget}. {how}")
}

/// [`left_out`] for `lines` of a file, each called `noun`, that an answer
/// shows the lines around of. It names the file by `path` where the answer
/// is no read of it.
pub(crate) fn lines_left_out(lines: LineRange, noun: (&str, &str), path: Option<&str>) -> String {
    let file = path.map_or_else(String::new, |path| {
        format!("{} and ", argument("path", "paths", &[path.to_owned()]))
    });
    let them = format::noun(lines.count(), "it", "them");
    let how = format!("Read {them} with {file}{}.", section(&[lines]));
    left_out(&counted([(lines.count() as usize, noun)]), None, &how)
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

/// The most each part of an answer may take so that all of them fit in
/// `budget`, where each takes no less than the first and no more than the
/// second of its `costs`: what the small parts leave is split evenly between
/// the bigger ones. `None` when the least of each does not fit. It never
/// shrinks as `budget` grows, so neither does what a part shows.
pub(crate) fn fair_share(costs: &[(u64, u64)], budget: u64) -> Option<u64> {
    let largest = costs.iter().map(|&(_, most)| most).max().unwrap_or(0);
    let total = |share: u64| -> u64 {
        let costs = costs.iter();
        costs.map(|&(least, most)| share.clamp(least, most)).sum()
    };
    prefix(largest as usize, |share| total(share as u64) <= budget).map(|share| share as u64)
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

    #[test]
    fn fair_share_caps_only_the_parts_over_it() {
        let small = (40, 100);
        assert_eq!(fair_share(&[(60, 5_000), small], 24_000), Some(5_000));
        assert_eq!(fair_share(&[(60, 30_000), small], 24_000), Some(23_900));
        let big = (60, 20_000);
        assert_eq!(fair_share(&[big, small, big], 24_000), Some(11_950));
        // The least of each comes first: 100 of 160 leaves the others 30.
        assert_eq!(
            fair_share(&[(100, 900), (10, 900), (10, 900)], 160),
            Some(30)
        );
        assert_eq!(fair_share(&[big, small, big], 159), None);
    }

    /// What a part may take never shrinks as the budget grows,
    /// whatever the sizes beside it, and is the most that fits.
    #[test]
    fn a_fair_share_never_shrinks_as_the_budget_grows() {
        let mut seed: u64 = 605;
        let mut random = |below: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % below
        };
        for parts in 1..=20 {
            for _ in 0..20 {
                let costs: Vec<(u64, u64)> = (0..parts)
                    .map(|_| (random(60), random(300)))
                    .map(|(least, more)| (least, least + more))
                    .collect();
                let total = |share: u64| -> u64 {
                    let costs = costs.iter();
                    costs.map(|&(least, most)| share.clamp(least, most)).sum()
                };
                let mut before = None;
                for budget in 0..=total(u64::MAX) {
                    let share = fair_share(&costs, budget);
                    assert!(share >= before, "{costs:?} in {budget}");
                    match share {
                        Some(share) => {
                            assert!(total(share) <= budget, "{costs:?} in {budget}");
                            let more = total(share + 1);
                            assert!(
                                more > budget || more == total(share),
                                "{costs:?} in {budget}"
                            );
                        }
                        None => assert!(total(0) > budget, "{costs:?} in {budget}"),
                    }
                    before = share;
                }
            }
        }
    }
}
