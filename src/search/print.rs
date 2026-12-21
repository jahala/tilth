//! Writes a search answer as text. It takes only the answer: every read
//! happened in `enrich`, so printing touches no file.

use std::fmt::Write;

use grep_regex::RegexMatcher;

use super::answer::{Fence, FenceLine};
use super::window;

/// `fence` as a code block labelled `path:start-end`, each line numbered.
pub(super) fn fence(out: &mut String, fence: &Fence, path: &str, hits: &RegexMatcher) {
    let (start, end) = fence.range;
    let _ = write!(out, "\n```{path}:{start}-{end}");
    for line in &fence.lines {
        let _ = match line {
            FenceLine::Code(n, text) => {
                write!(out, "\n{n:>4} | {}", window::line(text, Some(hits)))
            }
            FenceLine::Gap(skipped) => write!(out, "\n       ... ({skipped} lines omitted)"),
        };
    }
    out.push_str("\n```");
}
