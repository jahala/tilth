use crate::fit::{bytes, fits};
use crate::format::noun;
use crate::types::estimate_tokens;

/// Default cap on every MCP tool response when the call gives no `budget`.
/// The tools ask the host to show longer answers than this whole
/// (`mcp::tools::definitions`), so tilth decides what is left out, and says
/// it. Each tool keeps the longest prefix of its own steps that fits, but
/// `tilth_read` cuts a batch and an outline with `apply`, and `tilth_write`
/// leaves out the echo of what it wrote, never the write or the statement of
/// it. The CLI has the same default, except for a file read and `--map`,
/// which have none.
pub const DEFAULT_BUDGET: u64 = 24_000;

/// `output` whole when it fits `budget`; otherwise its first line, as much
/// of the rest as fits, cut at a section, paragraph or line boundary, and a
/// last line that counts the tokens left out. The result fits whenever the
/// first line and that last line do; when they alone exceed the budget, they
/// are returned with nothing between them. Its last users go with read's
/// rows 4 and 6 in #585, and the map's rebuild.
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
