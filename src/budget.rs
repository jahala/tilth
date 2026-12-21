use crate::format::{and_more, noun};
use crate::types::estimate_tokens;

/// Default cap on every MCP tool response when the call gives no `budget`.
/// Sits just under the host's ~25K-token tool-response limit, which cuts or
/// refuses a larger response. `tilth_search` fits its answer to it, and
/// `tilth_read` and `tilth_list` cut with [`apply`];
/// `tilth_diff` and `tilth_grok` fit their [`Sections`]; `tilth_deps`
/// degrades its sections in steps; `tilth_write` leaves out the echo of
/// what it wrote, never the write or the statement of it. On the CLI, a
/// search with no `--budget` is fitted to this cap, once per name of a
/// several-name search; callers and the other commands have no default cap.
pub const DEFAULT_BUDGET: u64 = 24_000;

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

/// The largest `n` in `0..=max` for which `fits(n)` holds, or `None` when
/// `fits(0)` does not. A binary search: the `n` it returns always fits, and
/// it is the largest one when `fits` holds for every `n` below one that does.
pub(crate) fn largest_fitting(max: usize, fits: impl Fn(usize) -> bool) -> Option<usize> {
    if !fits(0) {
        return None;
    }
    let (mut lo, mut hi) = (0, max);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

/// A response as a budget fits it: a head kept whole, then sections, each a
/// heading kept whole and entries a budget takes from the end. An entry is
/// one rendered line (or one multi-line item, such as a signature), shown
/// whole or not at all, so a fitted response never ends inside one.
pub(crate) struct Sections {
    /// The first line or lines, ending in a newline.
    pub head: String,
    pub sections: Vec<Section>,
}

/// One section of [`Sections`].
pub(crate) struct Section {
    /// Rendered as is, so it carries its own blank line and newline.
    pub heading: String,
    /// Each rendered followed by a newline.
    pub entries: Vec<String>,
    /// The indent of the line that counts the entries a budget left out.
    pub indent: &'static str,
}

impl Section {
    pub(crate) fn new(heading: impl Into<String>, indent: &'static str) -> Self {
        Self {
            heading: heading.into(),
            entries: Vec::new(),
            indent,
        }
    }
}

impl Sections {
    /// Every section with every entry.
    pub(crate) fn render(&self) -> String {
        let mut out = self.head.clone();
        for section in &self.sections {
            out.push_str(&section.heading);
            for entry in &section.entries {
                out.push_str(entry);
                out.push('\n');
            }
        }
        out
    }

    /// The whole response when it fits `budget`; otherwise the most entries
    /// that fit, the same number from each section, and when no entry fits,
    /// the most sections. Each section that lost entries says how many, and
    /// the last line says what was left out and `how` to get it.
    pub(crate) fn fit(&self, budget: u64, how: &str) -> String {
        let full = self.render();
        if fits(&full, budget) {
            return full;
        }
        let all = self.sections.len();
        let most = self.sections.iter().map(|s| s.entries.len()).max();
        let per_section = |n| self.cut(n, all, budget, how);
        if let Some(n) = largest_fitting(most.unwrap_or(0), |n| fits(&per_section(n), budget)) {
            return per_section(n);
        }
        let kept = largest_fitting(all, |kept| fits(&self.cut(0, kept, budget, how), budget));
        // Below the size of the head and the note no budget holds; they
        // still go out, so the caller learns what was asked for.
        self.cut(0, kept.unwrap_or(0), budget, how)
    }

    /// The first `kept` sections with at most `per_section` entries each,
    /// and the note that says what that left out.
    fn cut(&self, per_section: usize, kept: usize, budget: u64, how: &str) -> String {
        let mut out = self.head.clone();
        let mut lines_left_out = 0;
        for section in &self.sections[..kept] {
            out.push_str(&section.heading);
            let shown = section.entries.len().min(per_section);
            for entry in &section.entries[..shown] {
                out.push_str(entry);
                out.push('\n');
            }
            if let Some(more) = and_more(section.entries.len(), shown) {
                out.push_str(section.indent);
                out.push_str("... ");
                out.push_str(&more);
                out.push('\n');
                lines_left_out += section.entries.len() - shown;
            }
        }
        let what = counted([
            (lines_left_out, ("line", "lines")),
            (self.sections.len() - kept, ("section", "sections")),
        ]);
        out.push('\n');
        out.push_str(&left_out(&what, budget, how));
        out
    }
}

/// `output` whole when it fits `budget`; otherwise its first line, as much
/// of the rest as fits, cut at a section, paragraph or line boundary, and a
/// last line that counts the tokens left out. The result fits whenever the
/// first line and that last line do; when they alone exceed the budget, they
/// are returned with nothing between them.
pub fn apply(output: &str, budget: u64) -> String {
    if fits(output, budget) {
        return output.to_string();
    }
    let omitted = |kept: usize| {
        let tokens = estimate_tokens((output.len() - kept) as u64);
        format!(
            "\n\n... truncated ({tokens} {} omitted, budget: {budget})",
            noun(tokens, "token", "tokens")
        )
    };

    let head_end = output.find('\n').unwrap_or(0);
    let body = &output[head_end..];
    // The note is longest when the whole body goes, so its length then bounds
    // the note of any cut.
    let room = bytes(budget);
    let max_bytes = room.saturating_sub(head_end + omitted(head_end).len());
    let truncated = &body[..body.floor_char_boundary(max_bytes)];

    // Prefer section boundaries (\n\n##) to avoid cutting mid-match in search
    // results. A cut at 0 would drop the whole body: there the body opens with
    // the head's newline, and for hashlined code that separator is its only
    // `\n\n`.
    let cut_point = truncated
        .rfind("\n\n##")
        .filter(|&p| p > 0)
        .or_else(|| truncated.rfind("\n\n").filter(|&p| p > 0))
        .or_else(|| truncated.rfind('\n').filter(|&p| p > 0))
        .unwrap_or(truncated.len());

    let kept = head_end + cut_point;
    format!("{}{}", &output[..kept], omitted(kept))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn sections(sizes: &[usize]) -> Sections {
        let sections = sizes
            .iter()
            .enumerate()
            .map(|(i, &n)| Section {
                heading: format!("\n## part {i}\n"),
                entries: (0..n).map(|j| format!("entry {j} of part {i}")).collect(),
                indent: "  ",
            })
            .collect();
        Sections {
            head: "# head\n".to_string(),
            sections,
        }
    }

    /// Under a budget every section keeps its heading and the same number
    /// of its first entries; a short section keeps all of its own.
    #[test]
    fn fit_keeps_every_heading_and_an_equal_share_of_entries() {
        let doc = sections(&[400, 3, 400]);
        let out = doc.fit(1000, "how.");
        assert!(fits(&out, 1000), "{out}");
        let shown = |part: usize| {
            out.lines()
                .filter(|l| l.ends_with(&format!(" of part {part}")))
                .count()
        };
        assert_eq!(shown(1), 3, "{out}");
        assert_eq!(shown(0), shown(2), "{out}");
        assert!(shown(0) > 3, "{out}");
        for part in 0..3 {
            assert!(out.contains(&format!("\n## part {part}\n")), "{out}");
        }
        let left = 800 - 2 * shown(0);
        assert!(
            out.ends_with(&format!(
                "... truncated: {left} lines left out (budget: 1000). how."
            )),
            "{out}"
        );
        assert_eq!(doc.fit(1_000_000, "how."), doc.render());
    }

    /// When the headings alone do not fit, the first ones that do are kept.
    #[test]
    fn fit_keeps_the_first_headings_when_not_all_fit() {
        let out = sections(&[1; 400]).fit(300, "how.");
        assert!(fits(&out, 300), "{out}");
        assert!(
            out.contains("\n## part 0\n") && !out.contains("\n## part 399\n"),
            "{out}"
        );
        assert!(
            out.contains(" sections left out (budget: 300). how."),
            "{out}"
        );
    }

    /// Over every `max` up to 24 and every threshold up to one past it, the
    /// answer is the threshold capped at `max`: it fits, and one more fits
    /// only past `max`. When nothing fits there is no answer.
    #[test]
    fn largest_fitting_finds_the_largest_n_that_fits() {
        for max in 0..=24 {
            for threshold in 0..=max + 1 {
                assert_eq!(
                    largest_fitting(max, |n| n <= threshold),
                    Some(threshold.min(max)),
                    "max {max}, threshold {threshold}"
                );
            }
            assert_eq!(largest_fitting(max, |_| false), None, "max {max}");
        }
    }

    /// A response that fits is returned whole. With one entry more, the cut
    /// keeps the most first entries that fit: one more would not.
    #[test]
    fn fit_keeps_the_most_entries_that_fit() {
        let whole = sections(&[40]);
        let budget = estimate_tokens(whole.render().len() as u64);
        assert_eq!(whole.fit(budget, "how."), whole.render());

        let over = sections(&[41]);
        assert!(!fits(&over.render(), budget));
        let out = over.fit(budget, "how.");
        assert!(fits(&out, budget), "{out}");
        let shown: Vec<&str> = out.lines().filter(|l| l.starts_with("entry ")).collect();
        assert_eq!(shown, over.sections[0].entries[..shown.len()], "{out}");
        assert!(
            !fits(&over.cut(shown.len() + 1, 1, budget, "how."), budget),
            "{out}"
        );
    }

    #[test]
    fn apply_roomy_budget_returns_input_unchanged() {
        // 20 chars ≈ 5 tokens; budget of 1000 is way over.
        let input = "# header\nshort body\n";
        assert_eq!(apply(input, 1000), input);
    }

    #[test]
    fn apply_tight_budget_truncates_with_marker() {
        // Build a multi-line body large enough to force truncation.
        let mut input = String::from("# header\n");
        for i in 1..=200 {
            let _ = writeln!(input, "line {i}");
        }
        let out = apply(&input, 80);
        assert!(out.contains("... truncated"), "marker line missing: {out}");
        assert!(out.len() < input.len(), "must shrink: {out}");
    }

    #[test]
    fn apply_emoji_no_newline_does_not_panic() {
        // Single-line UTF-8 with no \n in the truncated region: `max_bytes` may land
        // mid-codepoint, so the fallback must clamp to a char boundary.
        let body: String = "🦀".repeat(500); // 2000 bytes, no newlines
        let input = format!("# header\n{body}");
        // Pick a budget so max_bytes lands somewhere mid-crab.
        let out = apply(&input, 100);
        assert!(out.contains("... truncated"), "expected truncation: {out}");
    }

    #[test]
    fn single_long_line_body_does_not_collapse() {
        // Regression: a body that is one very long line with no interior \n has no
        // `\n\n` to land on, so rfind('\n') finds only the leading separator at
        // offset 0. Without the `filter(|&p| p > 0)` guard on that arm, cut_point
        // becomes 0, clean_body is empty, and the response collapses to
        // `header\n\n... truncated` with zero content.
        let long_line = "x".repeat(10_000);
        let input = format!("# header\n{long_line}");
        let out = apply(&input, 400);
        // The truncation marker must appear (body is 10k+ chars).
        assert!(out.contains("truncated"), "marker line missing: {out:.80?}");
        // The body content must survive — the output must contain some 'x' chars.
        // If cut_point landed at 0, clean_body would be empty and no 'x' survives.
        assert!(
            out.contains('x'),
            "body content collapsed to empty — single-long-line truncation bug: {out:.80?}"
        );
    }

    #[test]
    fn apply_code_format_survives_header_separator() {
        // Code-rendered output has `<n>:<hash>|<content>\n` on every line, so
        // the only `\n\n` in the body is the header/body separator at position
        // 0. Pre-fix, `rfind("\n\n")` returned 0 and `clean_body` was empty —
        // the response was just `<header>\n\n... truncated` regardless of how
        // generous the budget was. Verify the cut now lands deep enough that
        // real content survives.
        let mut input = String::from("# src/foo.rs (200 lines, ~2k tokens) [full]\n\n");
        for i in 1..=200 {
            let _ = writeln!(input, "{i}:abc|let x_{i} = {i};");
        }
        // Tight budget — must truncate, but should leave room for many lines.
        let out = apply(&input, 400);
        assert!(out.contains("... truncated"), "must truncate: {out}");
        assert!(
            out.contains("1:abc|let x_1 ="),
            "first code line must survive truncation: {out}"
        );
        // Cut must land deep into the body (the position-0 `\n\n` is rejected),
        // so several content lines survive — not just the header separator.
        let kept_code_lines = out.lines().filter(|l| l.contains(":abc|let x_")).count();
        assert!(
            kept_code_lines > 5,
            "must keep many content lines, not cut at header separator: {out}"
        );
    }

    /// A search header over a deep scope path, about 120 tokens, then 200
    /// short lines.
    fn long_first_line() -> String {
        let mut input = format!(
            "# Search: \"x\" in /{} — 10 matches\n",
            "a_long_directory_name/".repeat(20)
        );
        for i in 1..=200 {
            let _ = writeln!(input, "line {i}");
        }
        input
    }

    /// What `apply` kept of its input, before the note it adds.
    fn kept(out: &str) -> &str {
        out.split_once("\n\n... truncated (")
            .map_or(out, |(kept, _)| kept)
    }

    #[test]
    fn apply_counts_a_long_first_line_against_the_budget() {
        let input = long_first_line();
        let out = apply(&input, 200);
        assert!(
            fits(&out, 200),
            "{} tokens: {out}",
            estimate_tokens(out.len() as u64)
        );
    }

    /// At every budget the answer is a prefix of the input and fits, unless
    /// it keeps the first line alone: then that line and the note are over.
    #[test]
    fn apply_fits_every_budget_its_first_line_and_note_fit() {
        let emoji = format!("# header\n{}", "🦀".repeat(500));
        for input in [long_first_line(), emoji] {
            let head = &input[..input.find('\n').unwrap()];
            for budget in 0..=600 {
                let out = apply(&input, budget);
                assert!(input.starts_with(kept(&out)), "budget {budget}: {out}");
                assert!(
                    fits(&out, budget) || kept(&out) == head,
                    "budget {budget}: {out}"
                );
            }
        }
    }

    #[test]
    fn apply_below_its_first_line_and_note_returns_them_alone() {
        let input = long_first_line();
        let out = apply(&input, 50);
        assert_eq!(kept(&out), &input[..input.find('\n').unwrap()]);
        assert!(!fits(&out, 50), "{out}");
    }
}
