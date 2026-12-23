//! Cuts a printed diff to a budget. A diff of any mode is a head and
//! sections; the fit orders everything in them once and keeps the longest
//! prefix of that order that fits, so a larger budget keeps all a smaller
//! one kept. It reads nothing.

use crate::fit::{counted, fits, left_out, prefix};
use crate::format::and_more;

/// What a budget keeps or leaves out. The variants are in the order the fit
/// takes them: every warning, then every commit or file, and so on. A
/// conflict and a changed symbol are named before any line, and what did not
/// change comes last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Item {
    Warning,
    Commit,
    File,
    Conflict,
    Symbol,
    Line,
    Outside,
    Unchanged,
}

impl Item {
    const ALL: [Self; 8] = [
        Self::Warning,
        Self::Commit,
        Self::File,
        Self::Conflict,
        Self::Symbol,
        Self::Line,
        Self::Outside,
        Self::Unchanged,
    ];

    pub(super) fn noun(self) -> (&'static str, &'static str) {
        match self {
            Self::Warning => ("warning", "warnings"),
            Self::Commit => ("commit", "commits"),
            Self::File => ("file", "files"),
            Self::Conflict => ("conflict", "conflicts"),
            Self::Symbol => ("symbol", "symbols"),
            Self::Line => ("line", "lines"),
            Self::Outside => ("line outside symbols", "lines outside symbols"),
            Self::Unchanged => ("unchanged symbol", "unchanged symbols"),
        }
    }
}

/// A printed diff, before a budget cuts it.
pub(super) struct Doc {
    /// Printed under any budget. Ends in a newline, or in none where the
    /// first section follows with no blank line between.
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
    /// What each line of `parts` shows.
    pub holds: Item,
    /// In print order: one, or the two sides of a conflict.
    pub parts: Vec<Part>,
}

/// Lines of a section that are counted together.
pub(super) struct Part {
    /// Printed as is above the lines, whichever of them print; may be empty.
    pub label: &'static str,
    /// Each printed with a newline after it.
    pub lines: Vec<String>,
}

/// One thing the fit takes: `section` with the first `lines` lines of each
/// of its parts, or its heading alone at none. Steps are taken in the order
/// they compare, so the sections take turns, a line each. The sides of a
/// conflict share a step, so neither is shown while the other goes unsaid.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Step {
    item: Item,
    lines: usize,
    section: usize,
}

impl Part {
    /// Lines under no label.
    pub(super) fn plain(lines: Vec<String>) -> Self {
        Self { label: "", lines }
    }

    /// Prints the label, the first `taken` lines and a line that counts the
    /// rest, and returns that count. A rest that takes no more room than the
    /// line that counts it prints in its place, so one more line taken never
    /// prints a shorter part.
    fn print(&self, taken: usize, out: &mut String) -> usize {
        let all = self.lines.len();
        let taken = taken.min(all);
        let indent = if self.label.is_empty() { "  " } else { "    " };
        let count = and_more(all, taken).map(|more| format!("{indent}... {more}\n"));
        let rest: usize = self.lines[taken..].iter().map(|line| line.len() + 1).sum();
        let count = count.filter(|count| rest > count.len());
        let shown = if count.is_some() { taken } else { all };
        out.push_str(self.label);
        for line in &self.lines[..shown] {
            out.push_str(line);
            out.push('\n');
        }
        out.extend(count);
        all - shown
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
        // The step that takes the last of a kind ends its count in the last
        // line, so with that line a longer prefix can print shorter. Without
        // it none does, so the search leaves it out, and the few steps whose
        // room it needs come off the end.
        let most = prefix(steps.len(), |n| fits(&self.print(&steps[..n]).0, budget));
        (1..=most.unwrap_or(0))
            .rev()
            .map(cut)
            .find(|text| fits(text, budget))
            .unwrap_or_else(|| cut(0))
    }

    /// Everything the diff holds past its head, in the order the fit takes.
    fn steps(&self) -> Vec<Step> {
        let mut steps = Vec::new();
        for (at, section) in self.sections.iter().enumerate() {
            let step = |item, lines| Step {
                item,
                lines,
                section: at,
            };
            steps.extend(section.names.map(|item| step(item, 0)));
            let longest = section.parts.iter().map(|part| part.lines.len()).max();
            steps.extend((1..=longest.unwrap_or(0)).map(|lines| step(section.holds, lines)));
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
            let parts = section.parts.iter();
            left[section.holds as usize] += if let Some(taken) = taken {
                out.push_str(&section.heading);
                parts.map(|part| part.print(taken, &mut out)).sum::<usize>()
            } else {
                if let Some(item) = section.names {
                    left[item as usize] += 1;
                }
                parts.map(|part| part.lines.len()).sum()
            };
        }
        let left = Item::ALL.map(|item| (left[item as usize], item.noun()));
        (out, counted(left))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|&line| line.to_string()).collect()
    }

    fn section(heading: &str, names: Option<Item>, holds: Item, lines: &[&str]) -> Section {
        Section {
            heading: heading.to_string(),
            names,
            holds,
            parts: vec![Part::plain(owned(lines))],
        }
    }

    fn unchanged() -> Section {
        let heading = "\n## [ ] f (L1-1, unchanged)\n";
        section(heading, Some(Item::Unchanged), Item::Line, &[])
    }

    /// The sections of every mode with the shortest headings and lines it can
    /// print, many of them shorter than "and 1 more".
    fn shortest() -> [Doc; 5] {
        use Item::{Commit, Conflict, File, Line, Outside, Symbol, Warning};
        let (patch, blank) = ("  +   1| }", "  +   1| ");
        let warning = "⚠ blast: `f` signature changed — 0 callers may need updating";
        let warnings = || section("\n", None, Warning, &[warning; 11]);
        let conflict = |ours, theirs| {
            let side = |label, lines| Part {
                label,
                lines: owned(lines),
            };
            Section {
                heading: "\n## f (L1)\n".to_string(),
                names: Some(Conflict),
                holds: Line,
                parts: vec![side("  OURS:\n", ours), side("  THEIRS:\n", theirs)],
            }
        };
        let conflicts = || {
            [
                conflict(&["    "; 12], &["    }"]),
                conflict(&[], &["    "; 5]),
                conflict(&["    };"; 3], &["    "; 101]),
            ]
        };
        let symbol = "  [~]      f                                        L1";
        let overview = [
            section("\n## a (binary)\n", Some(File), Symbol, &[]),
            section("\n## b (11 symbols)\n", Some(File), Symbol, &[symbol; 11]),
            section("\n## c (1 symbol)\n", Some(File), Symbol, &[symbol]),
            warnings(),
            section("\n## [~] b:f — moved (L1-1)\n", None, Line, &[patch, blank]),
            section("\n## [~] b:f — moved (L1-1)\n", None, Line, &[blank; 12]),
        ];
        let named = |lines| section("\n## [+] f — added (L1-1)\n", Some(Symbol), Line, lines);
        let file = [
            unchanged(),
            named(&[blank]),
            named(&[patch, blank]),
            named(&[blank; 101]),
            unchanged(),
            section("\n## outside symbols\n", None, Outside, &[blank; 3]),
            warnings(),
        ];
        let commit = |lines| {
            let heading = "\n## abc1234 — \"\" (0s ago, @)\n";
            section(heading, Some(Commit), File, lines)
        };
        let changed = "  a:  [+] f";
        let log = [commit(&[changed; 11]), commit(&[]), commit(&[changed; 2])];
        let function = [section("", None, Line, &[blank; 101])];
        [
            overview.into_iter().chain(conflicts()).collect(),
            file.into_iter().chain(conflicts()).collect(),
            Vec::from(log),
            Vec::from(function),
            Vec::from(conflicts()),
        ]
        .map(|sections| Doc {
            head: "# Diff\n".to_string(),
            sections,
        })
    }

    #[test]
    fn a_longer_prefix_never_prints_shorter() {
        for doc in shortest() {
            let steps = doc.steps();
            let texts = (0..=steps.len()).map(|n| doc.print(&steps[..n]).0);
            texts.reduce(|before, text| {
                assert!(text.len() >= before.len(), "{before}\nthen\n{text}");
                text
            });
        }
    }

    /// With the last line a longer prefix can print shorter, as the step that
    /// takes the last of a kind ends its count there. The fit keeps the
    /// longest prefix that fits all the same, wherever its search looks: each
    /// unchanged symbol more moves that.
    #[test]
    fn a_cut_answer_is_the_longest_prefix_that_fits() {
        let mut shrinks = false;
        for mut doc in shortest() {
            for _ in 0..6 {
                let steps = doc.steps();
                let cuts: Vec<(String, String)> = (0..steps.len())
                    .map(|n| doc.print(&steps[..n]))
                    .filter(|(_, left)| !left.is_empty())
                    .collect();
                let len = |(text, left): &(String, String)| text.len() + left.len();
                shrinks |= cuts.windows(2).any(|pair| len(&pair[1]) < len(&pair[0]));
                let whole = doc.whole();
                for budget in (1..).take_while(|&budget| !fits(&whole, budget)) {
                    let note = |left: &str| left_out(left, budget, "How.");
                    let longest = cuts.iter().rev().find(|(text, left)| {
                        text.len() + 1 + note(left).len() <= crate::fit::bytes(budget)
                    });
                    let (text, left) = longest.unwrap_or(&cuts[0]);
                    let want = format!("{text}\n{}", note(left));
                    assert_eq!(doc.fit(Some(budget), "How."), want);
                }
                doc.sections.push(unchanged());
            }
        }
        assert!(shrinks, "the data no longer tests this");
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
