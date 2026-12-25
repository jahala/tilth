//! Cuts a grok answer to its budget. Everything past the answer's floor is
//! one order of steps, and the fit keeps the longest prefix of it that fits,
//! so a larger budget keeps all a smaller one kept. It reads nothing, and
//! prints only to measure.

use std::iter::repeat_n;

use super::answer::Answer;
use crate::fit::longest;

/// One thing a budget keeps or leaves out: the next of its kind, in the
/// order the answer holds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    BodyLine,
    DelegateLine,
    Callee,
    Caller,
    Sibling,
    Test,
}

impl Step {
    /// Every kind, in print order.
    pub(super) const ALL: [Self; 6] = [
        Self::BodyLine,
        Self::DelegateLine,
        Self::Callee,
        Self::Caller,
        Self::Sibling,
        Self::Test,
    ];

    /// The nouns after a count of these steps, for one and for more.
    pub(super) fn nouns(self) -> (&'static str, &'static str) {
        match self {
            Self::BodyLine => ("body line", "body lines"),
            Self::DelegateLine => ("delegate body line", "delegate body lines"),
            Self::Callee => ("callee", "callees"),
            Self::Caller => ("caller", "callers"),
            Self::Sibling => ("sibling", "siblings"),
            Self::Test => ("test", "tests"),
        }
    }
}

impl Answer {
    /// How many of `step` the answer holds.
    pub(super) fn held(&self, step: Step) -> usize {
        let delegate = self.delegate_body.as_ref();
        match step {
            Step::BodyLine => self.body.lines.len(),
            Step::DelegateLine => delegate.map_or(0, |(_, body)| body.lines.len()),
            Step::Callee => self.callees_internal.rows.len() + self.callees_external.rows.len(),
            Step::Caller => self.callers.rows.len(),
            Step::Sibling => self.siblings.rows.len(),
            Step::Test => self.tests.rows.len(),
        }
    }

    /// How many of `step` the caps left out of the answer.
    pub(super) fn capped(&self, step: Step) -> usize {
        let delegate = self.delegate_body.as_ref();
        match step {
            Step::BodyLine => self.body.left_out,
            Step::DelegateLine => delegate.map_or(0, |(_, body)| body.left_out),
            Step::Callee => self.callees_internal.left_out() + self.callees_external.left_out(),
            Step::Caller => self.callers.left_out(),
            Step::Sibling => self.siblings.left_out(),
            Step::Test => self.tests.left_out(),
        }
    }
}

/// How many of `steps` are `step`.
pub(super) fn count(steps: &[Step], step: Step) -> usize {
    steps.iter().filter(|&&s| s == step).count()
}

/// Everything of `answer` a budget can leave out, in the order it is kept:
/// one row of each section, so each shows what it holds; then the bodies,
/// which are what a grok is asked for; then the sections' other rows in
/// turn.
pub(super) fn steps(answer: &Answer) -> Vec<Step> {
    let held = |step| answer.held(step);
    let sections = [Step::Caller, Step::Callee, Step::Test, Step::Sibling];
    let turn = |i: usize| sections.into_iter().filter(move |&step| i < held(step));
    let turns = sections.map(held).into_iter().max().unwrap_or(0);
    let bodies = [Step::BodyLine, Step::DelegateLine];
    turn(0)
        .chain(
            bodies
                .into_iter()
                .flat_map(|step| repeat_n(step, held(step))),
        )
        .chain((1..turns).flat_map(turn))
        .collect()
}

/// `answer` whole when it fits `budget`; otherwise the most of its first
/// steps that fit, or none when the rest is over the budget alone. `print`
/// writes the steps it is given first, and counts the ones it is given
/// second as left out.
pub(super) fn fit(
    answer: &Answer,
    budget: u64,
    print: impl Fn(&[Step], &[Step]) -> String,
) -> String {
    let steps = steps(answer);
    longest(
        steps.len(),
        budget,
        |n| print(&steps[..n], &[]),
        |n| print(&steps[..n], &steps[n..]),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use super::*;
    use crate::fit::{counted, fits};
    use crate::grok::Request;
    use crate::grok::answer::{Body, ResolvedTarget, SiblingEntry, TestMatch};
    use crate::grok::print::print;
    use crate::scope::Scope;
    use crate::types::{Capped, Skipped, estimate_tokens};
    use tilth_core::program::callees::ResolvedCallee;
    use tilth_core::{
        BloomFilterCache, Caller, CallerMatch, LineRange, OutlineKind, SymbolPath, Walk,
        WalkConfig, find_callers_batch,
    };

    /// `rows`, and `left_out` more the caps left out.
    pub(in crate::grok) fn with_more<T>(
        rows: impl IntoIterator<Item = T>,
        left_out: usize,
    ) -> Capped<T> {
        let rows: Vec<T> = rows.into_iter().collect();
        let found = rows.len() + left_out;
        Capped { rows, found }
    }

    /// The answer for `f`, a function nothing is known of but its lines.
    pub(in crate::grok) fn bare() -> Answer {
        Answer {
            label: SymbolPath {
                owner: None,
                name: "f".into(),
            },
            target: ResolvedTarget {
                name: "f".into(),
                path: PathBuf::from("/r/a.rs"),
                lines: LineRange::new(1, 90).unwrap(),
                kind: OutlineKind::Function,
                signature: None,
                doc: None,
                other_def_count: 0,
                unread_sides: Vec::new(),
            },
            body: Body::slice("", LineRange::one(1), 0),
            callees_internal: Capped::default(),
            callees_external: Capped::default(),
            callees_by_name_only: 0,
            callees_maybe_in: Vec::new(),
            callers: Capped::default(),
            callers_matched_by_name: false,
            siblings: Capped::default(),
            tests: Capped::default(),
            tests_matched_by_name: false,
            calls_elsewhere: 0,
            named_on: 0,
            delegate_body: None,
            skipped: Skipped::default(),
        }
    }

    pub(in crate::grok) fn request(budget: u64) -> Request {
        Request {
            target: "f".into(),
            scope: Scope::Dir(PathBuf::from("/r")),
            fallback: None,
            full: false,
            budget: Some(budget),
        }
    }

    /// The calls of `f` in `caller0`, `caller1` and so on, `count` of them.
    fn calls_of_f(count: usize) -> Vec<CallerMatch> {
        let dir = tempfile::tempdir().unwrap();
        let callers: Vec<String> = (0..count)
            .map(|i| format!("fn caller{i}() {{ f() }}\n"))
            .collect();
        std::fs::write(dir.path().join("callers.rs"), callers.concat()).unwrap();
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let targets = HashSet::from(["f".to_owned()]);
        let bloom = BloomFilterCache::new();
        let found = find_callers_batch(&targets, walk, &bloom, None, |sites| sites).unwrap();
        let sites = found.per_file.into_iter().flatten();
        sites.map(|(_, call)| call).collect()
    }

    /// An answer with every section and note. Each row is named by its place
    /// in the answer, sections change files as they go, and most body lines
    /// are blank, so a step can add less than it takes off the counts. The
    /// caps left out `capped` of each kind.
    pub(in crate::grok) fn answer(capped: usize) -> Answer {
        let file = |i: usize, files: usize| PathBuf::from(format!("/r/{}.rs", i % files));
        let named = |name: String| Caller::Definition(SymbolPath { owner: None, name });
        let line = |i: usize| u32::try_from(i + 1).unwrap();
        let lines = |i: usize| LineRange::one(line(i));
        let body = |held: usize| {
            let lines: Vec<String> = (0..held + capped)
                .map(|i| {
                    if i % 3 == 0 {
                        format!("b{i}")
                    } else {
                        String::new()
                    }
                })
                .chain(["}".to_owned()])
                .collect();
            let whole = LineRange::new(1, 1000).unwrap();
            Body::slice(&lines.join("\n"), whole, held + 1)
        };
        let callee = |i: usize| ResolvedCallee {
            name: format!("callee{i}"),
            file: file(i, 2),
            lines: lines(i),
            signature: None,
            by_name: false,
        };
        let mut answer = bare();
        answer.target.signature = Some("fn f()".into());
        answer.target.doc = Some("Does it.".into());
        answer.target.other_def_count = 2;
        answer.body = body(40);
        answer.delegate_body = Some((callee(0), body(11)));
        answer.callees_internal = with_more((0..4).map(callee), capped);
        answer.callees_external = with_more((4..7).map(|i| format!("callee{i}")), 0);
        answer.callees_maybe_in = vec![PathBuf::from("/r/big.rs")];
        answer.callers = with_more(calls_of_f(12), capped);
        for (i, call) in answer.callers.rows.iter_mut().enumerate() {
            call.path = file(i, 5);
            call.line = line(i);
        }
        answer.callers_matched_by_name = true;
        answer.calls_elsewhere = 7;
        let sibling = |i| SiblingEntry {
            name: format!("sibling{i}"),
            lines: lines(i),
            label: "fn".into(),
        };
        answer.siblings = with_more((0..10).map(sibling), capped);
        let test = |i| TestMatch {
            path: file(i, 1),
            line: line(i),
            name: named(format!("test{i}")),
            calls: 1,
        };
        answer.tests = with_more((0..3).map(test), capped);
        answer.skipped.too_large = vec![PathBuf::from("/r/huge.rs")];
        answer
    }

    /// The section of `step` in `text`: its heading and its lines.
    fn section(text: &str, step: Step) -> (&str, Vec<&str>) {
        let heading = match step {
            Step::BodyLine => "## body",
            Step::DelegateLine => "## delegate body",
            Step::Callee => "## callees",
            Step::Caller => "## callers",
            Step::Sibling => "## siblings",
            Step::Test => "## tests",
        };
        let after = |line: &&str| !line.starts_with(heading);
        let mut lines = text.lines().skip_while(after);
        let heading = lines.next().unwrap();
        let mut lines: Vec<&str> = lines
            .take_while(|line| !line.starts_with("## ") && !line.starts_with("> f"))
            .filter(|line| !line.contains(" left out (budget: "))
            .collect();
        lines.pop_if(|line| line.is_empty());
        (heading, lines)
    }

    /// The first number in `line`.
    fn number(line: &str) -> usize {
        let from = line.find(|c: char| c.is_ascii_digit()).unwrap();
        let digits = line[from..].split(|c: char| !c.is_ascii_digit()).next();
        digits.unwrap().parse().unwrap()
    }

    /// Reads a body section: how many of `body`'s lines print, checked to be
    /// its first two thirds and last third, and how many it says do not.
    fn read_body(lines: &[&str], body: &Body) -> (usize, usize) {
        let gap = lines
            .iter()
            .position(|line| line.starts_with("... truncated: "));
        let more = gap.map_or(0, |gap| number(lines[gap]));
        let (head, tail) = lines.split_at(gap.unwrap_or(lines.len()));
        let tail = &tail[gap.map_or(0, |_| 1)..];
        let shown = head.len() + tail.len();
        if gap.is_some() && shown < body.lines.len() {
            assert_eq!(head.len(), (2 * shown).div_ceil(3), "{lines:?}");
        }
        assert_eq!(head, &body.lines[..head.len()]);
        assert_eq!(tail, &body.lines[body.lines.len() - tail.len()..]);
        (shown, more)
    }

    /// Reads a section of rows: how many print, checked to be the first ones
    /// the answer holds, and how many it says do not.
    fn read_rows(lines: &[&str], step: Step) -> (usize, usize) {
        let more = lines.iter().find(|line| line.starts_with("... and "));
        let (name, _) = step.nouns();
        let of_row = |line: &str| {
            let at = line.find(name)?;
            let digit = line[at + name.len()..].starts_with(|c: char| c.is_ascii_digit());
            digit.then(|| number(&line[at..]))
        };
        let mut rows: Vec<usize> = lines.iter().filter_map(|line| of_row(line)).collect();
        rows.sort_unstable();
        assert_eq!(rows, (0..rows.len()).collect::<Vec<_>>(), "{lines:?}");
        // A file's line is followed by a row of it.
        for pair in lines.windows(2) {
            if pair[0].starts_with("  ") && !pair[0].starts_with("    ") {
                assert!(pair[1].starts_with("    "), "{lines:?}");
            }
        }
        (rows.len(), more.map_or(0, |more| number(more)))
    }

    /// At every budget the answer fits or is its floor, shows the first
    /// steps of each kind and no less than a smaller budget did, and every
    /// count it prints is true of what it shows.
    #[test]
    fn a_cut_answer_is_true_at_every_budget() {
        for capped in [0, 9] {
            let answer = answer(capped);
            let whole = print(&answer, &request(u64::MAX));
            assert!(!whole.contains("(budget: "), "{whole}");
            let mut before = [0; 6];
            for budget in 1..=estimate_tokens(whole.len() as u64) {
                let out = print(&answer, &request(budget));
                let shown = Step::ALL.map(|step| {
                    let (heading, lines) = section(&out, step);
                    let (shown, more) = match step {
                        Step::BodyLine => read_body(&lines, &answer.body),
                        Step::DelegateLine => {
                            read_body(&lines, &answer.delegate_body.as_ref().unwrap().1)
                        }
                        _ => read_rows(&lines, step),
                    };
                    let total = answer.held(step) + capped;
                    assert_eq!(shown + more, total, "{budget}: {step:?} in {out}");
                    if matches!(step, Step::Caller | Step::Test) {
                        let says = if more == 0 {
                            format!("({total})")
                        } else {
                            format!("({shown} of {total})")
                        };
                        assert!(heading.ends_with(&says), "{budget}: {out}");
                    }
                    shown
                });
                assert!(
                    fits(&out, budget) || shown == [0; 6],
                    "{budget}: over it, and not the floor: {out}"
                );
                for (now, before) in shown.iter().zip(before) {
                    assert!(*now >= before, "{budget}: {before} before: {out}");
                }
                let left = |step: Step| answer.held(step) - shown[step as usize];
                let left = counted(Step::ALL.map(|step| (left(step), step.nouns())));
                let last = out.lines().last().unwrap();
                if left.is_empty() {
                    assert_eq!(out, whole, "{budget}");
                } else {
                    let says = format!("... truncated: {left} left out (budget: {budget}).");
                    assert!(last.starts_with(&says), "{budget}: {left}: {out}");
                    let more = "Set full to raise the caps, which left out 9 body lines, ";
                    assert_eq!(last.contains(more), capped > 0, "{budget}: {out}");
                }
                for note in [
                    "> ambiguous",
                    "## doc",
                    "not parsed",
                    "> By name:",
                    "> 7 calls of `f` left out:",
                    "huge.rs",
                ] {
                    assert!(out.contains(note), "{budget}: no {note:?} in {out}");
                }
                before = shown;
            }
            assert_eq!(before, Step::ALL.map(|step| answer.held(step)));
        }
    }

    /// A row of each section, then the bodies, then the other rows in turn.
    #[test]
    fn the_bodies_come_after_one_row_of_each_section() {
        use Step::{BodyLine, Callee, Caller, DelegateLine, Sibling, Test};
        let answer = answer(0);
        let mut runs: Vec<(Step, usize)> = Vec::new();
        for step in steps(&answer) {
            match runs.last_mut() {
                Some((last, n)) if *last == step => *n += 1,
                _ => runs.push((step, 1)),
            }
        }
        let turn = [Caller, Callee, Test, Sibling].map(|step| (step, 1));
        assert_eq!(runs[..4], turn);
        assert_eq!(runs[4..6], [(BodyLine, 41), (DelegateLine, 12)]);
        assert_eq!(runs[6..14], [turn, turn].concat());
        assert_eq!(runs[14..17], [turn[0], turn[1], turn[3]]);
        for step in Step::ALL {
            assert_eq!(count(&steps(&answer), step), answer.held(step), "{step:?}");
        }
    }

    /// A body gets the room of the rows that a reader can do without.
    #[test]
    fn a_body_that_fits_beside_the_floor_prints_whole() {
        let mut answer = bare();
        let lines: Vec<String> = (0..30).map(|i| format!("let v{i} = {i};")).collect();
        answer.body = Body::slice(&lines.join("\n"), LineRange::new(1, 30).unwrap(), 60);
        let sibling = |i| SiblingEntry {
            name: format!("sibling{i}"),
            lines: LineRange::one(1),
            label: "fn sibling(a: usize, b: usize)".into(),
        };
        answer.siblings = with_more((0..30).map(sibling), 0);
        let out = print(&answer, &request(250));
        assert_eq!(
            read_body(&section(&out, Step::BodyLine).1, &answer.body),
            (30, 0)
        );
        let (siblings, more) = read_rows(&section(&out, Step::Sibling).1, Step::Sibling);
        assert!(siblings > 0 && more > 0, "{out}");
    }
}
