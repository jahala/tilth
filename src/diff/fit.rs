//! Cuts a printed diff to a budget. A diff of any mode is a head and
//! sections; the fit orders everything in them once and keeps the longest
//! prefix of that order that fits, so a larger budget keeps all a smaller
//! one kept. It reads nothing.

use crate::fit::{counted, fits, left_out, prefix};
use crate::format::and_more;

/// What a budget keeps or leaves out. The variants are in the order the fit
/// takes them: every warning, then every commit or file, and so on.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Item {
    Warning,
    Commit,
    File,
    Symbol,
    Line,
}

impl Item {
    const ALL: [Self; 5] = [
        Self::Warning,
        Self::Commit,
        Self::File,
        Self::Symbol,
        Self::Line,
    ];

    fn noun(self) -> (&'static str, &'static str) {
        match self {
            Self::Warning => ("warning", "warnings"),
            Self::Commit => ("commit", "commits"),
            Self::File => ("file", "files"),
            Self::Symbol => ("symbol", "symbols"),
            Self::Line => ("line", "lines"),
        }
    }
}

/// A printed diff, before a budget cuts it.
pub(super) struct Doc {
    /// Printed under any budget. Ends in a newline when sections follow.
    pub head: String,
    /// In print order.
    pub sections: Vec<Section>,
}

/// A heading and the lines under it.
pub(super) struct Section {
    /// Printed as is, so it carries its own blank line and newline.
    pub heading: String,
    /// The item the heading names. A heading that names none prints with the
    /// section's first line, so such a section has one.
    pub names: Option<Item>,
    /// What each of `lines` shows.
    pub holds: Item,
    /// Each printed with a newline after it.
    pub lines: Vec<String>,
}

/// One thing the fit takes: `section` with its first `lines` lines, or its
/// heading alone at none. Steps are taken in the order they compare, so the
/// sections take turns, a line each.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Step {
    item: Item,
    lines: usize,
    section: usize,
}

impl Section {
    /// How many lines print once the fit took `taken`, and the line that
    /// counts the rest. Lines that take no more room than that count print
    /// in its place, so one more line taken never prints a shorter section.
    fn shown(&self, taken: usize) -> (usize, Option<String>) {
        let all = self.lines.len();
        let count = and_more(all, taken).map(|more| format!("  ... {more}\n"));
        let rest: usize = self.lines[taken..].iter().map(|line| line.len() + 1).sum();
        match count {
            Some(count) if rest > count.len() => (taken, Some(count)),
            _ => (all, None),
        }
    }
}

impl Doc {
    /// The whole diff.
    pub(super) fn whole(&self) -> String {
        self.print(&self.steps()).0
    }

    /// The whole diff when there is no budget or it fits; otherwise the head
    /// and the most steps that fit, and a last line that counts what was
    /// left out and says `how` to get it. The head and that line print
    /// however small the budget.
    pub(super) fn fit(&self, budget: Option<u64>, how: &str) -> String {
        let steps = self.steps();
        let whole = self.print(&steps).0;
        let Some(budget) = budget.filter(|&budget| !fits(&whole, budget)) else {
            return whole;
        };
        let cut = |n: usize| {
            let (mut out, left) = self.print(&steps[..n]);
            if !left.is_empty() {
                out.push('\n');
                out.push_str(&left_out(&left, budget, how));
            }
            out
        };
        cut(prefix(steps.len(), |n| fits(&cut(n), budget)).unwrap_or(0))
    }

    /// Everything the diff holds past its head, in the order the fit takes.
    fn steps(&self) -> Vec<Step> {
        let mut steps = Vec::new();
        for (section, part) in self.sections.iter().enumerate() {
            let step = |item, lines| Step {
                item,
                lines,
                section,
            };
            steps.extend(part.names.map(|item| step(item, 0)));
            steps.extend((1..=part.lines.len()).map(|lines| step(part.holds, lines)));
        }
        steps.sort_unstable();
        steps
    }

    /// The head and what `steps` took, and what that leaves out in words,
    /// empty when nothing.
    fn print(&self, steps: &[Step]) -> (String, String) {
        let mut taken = vec![None; self.sections.len()];
        for step in steps {
            taken[step.section] = Some(step.lines);
        }
        let mut out = self.head.clone();
        let mut left = [0; Item::ALL.len()];
        for (section, taken) in self.sections.iter().zip(taken) {
            let mut printed = 0;
            if let Some(taken) = taken {
                let (lines, count) = section.shown(taken);
                printed = lines;
                out.push_str(&section.heading);
                for line in &section.lines[..lines] {
                    out.push_str(line);
                    out.push('\n');
                }
                out.extend(count);
            } else if let Some(item) = section.names {
                left[item as usize] += 1;
            }
            left[section.holds as usize] += section.lines.len() - printed;
        }
        let left = Item::ALL.map(|item| (left[item as usize], item.noun()));
        (out, counted(left))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(heading: &str, names: Option<Item>, holds: Item, lines: &[&str]) -> Section {
        Section {
            heading: heading.to_string(),
            names,
            holds,
            lines: lines.iter().map(|&line| line.to_string()).collect(),
        }
    }

    /// Of the texts that leave something out, none is shorter than the one a
    /// step before it, though a step may shorten or end a count: the
    /// sections of every mode with the shortest headings and lines it can
    /// print, many of them shorter than "and 1 more". The whole text is
    /// never searched for, since the fit tries it first.
    #[test]
    fn a_longer_prefix_never_prints_shorter() {
        use Item::{Commit, File, Line, Symbol, Warning};
        let (patch, blank) = ("  +   1| }", "  +   1| ");
        let warning = "⚠ blast: `f` signature changed — 0 callers may need updating";
        let warnings = || section("\n", None, Warning, &[warning; 11]);
        let symbol = "  [~]      f                                        L1";
        let overview = [
            section("\n## a (binary)\n", Some(File), Symbol, &[]),
            section("\n## b (11 symbols)\n", Some(File), Symbol, &[symbol; 11]),
            section("\n## c (1 symbol)\n", Some(File), Symbol, &[symbol]),
            warnings(),
            section("\n## [~] b:f — moved (L1-1)\n", None, Line, &[patch, blank]),
            section("\n## [~] b:f — moved (L1-1)\n", None, Line, &[blank; 12]),
        ];
        let named = |lines| section("\n## [ ] f (L1-1)\n", Some(Symbol), Line, lines);
        let file = [
            named(&[]),
            named(&[blank]),
            named(&[patch, blank]),
            named(&[blank; 101]),
            section("\n", None, Line, &[blank; 3]),
            warnings(),
        ];
        let commit = |lines| {
            section(
                "\n## abc1234 — \"\" (0s ago, @)\n",
                Some(Commit),
                File,
                lines,
            )
        };
        let changed = "  a:  [+] f";
        let log = [commit(&[changed; 11]), commit(&[]), commit(&[changed; 2])];
        let function = [section("", None, Line, &[blank; 101])];
        for sections in [
            Vec::from(overview),
            Vec::from(file),
            Vec::from(log),
            Vec::from(function),
        ] {
            let doc = Doc {
                head: "# Diff\n".to_string(),
                sections,
            };
            let steps = doc.steps();
            let mut before = 0;
            for n in 0..=steps.len() {
                let (out, left) = doc.print(&steps[..n]);
                let len = out.len() + left.len();
                assert!(
                    len >= before || left.is_empty(),
                    "{len} bytes at step {n}, {before} before it:\n{out}{left}"
                );
                before = len;
            }
        }
    }

    /// The fit takes one line of each section before a second of any, and
    /// headings that name an item before any line.
    #[test]
    fn sections_take_turns_after_every_heading() {
        let doc = Doc {
            head: String::new(),
            sections: vec![
                section("\n## a\n", Some(Item::File), Item::Symbol, &["a1", "a2"]),
                section("\n## b\n", Some(Item::File), Item::Symbol, &["b1"]),
                section("\n", None, Item::Warning, &["w1", "w2"]),
            ],
        };
        let taken: Vec<(usize, usize)> = doc.steps().iter().map(|s| (s.section, s.lines)).collect();
        assert_eq!(
            taken,
            [(2, 1), (2, 2), (0, 0), (1, 0), (0, 1), (1, 1), (0, 2)]
        );
    }
}
