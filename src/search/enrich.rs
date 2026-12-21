//! Reads what a search's hits show: outlines, bodies, callees, siblings,
//! Markdown sections and the file overview. Every read a search answer
//! needs past `find` happens here; `print` reads nothing.

use std::collections::HashSet;

use tilth_core::types::FileType;

use crate::types::{estimate_tokens, Hit, HitKind};

use super::answer::{Fence, FenceLine};
use super::{strip, truncate};

/// Below this many tokens a file is shown whole when a hit in it expands.
const EXPAND_FULL_FILE_THRESHOLD: u64 = 800;

/// The fence of `hit` in `content`: the whole file when it is small, else
/// the definition's range or ten lines either side of a usage. A definition
/// near the top skips its file's imports. Repeated blank lines collapse to
/// one, and noise (comments, debug lines, the less telling lines of a long
/// definition) is left out, a run of more than three as a gap.
pub(super) fn fence(hit: &Hit, content: &str, file_type: FileType) -> Fence {
    let lines: Vec<&str> = content.lines().collect();
    let (start, end) = shown_range(hit, content, &lines);

    let range = hit.range();
    let mut noise = strip::strip_noise(content, &hit.path, range);
    if let (Some((def_start, def_end)), FileType::Code(_)) = (range, file_type) {
        if let Some(keep) =
            truncate::select_diverse_lines(content, def_start, def_end, boost_query(hit))
        {
            let keep: HashSet<u32> = keep.into_iter().collect();
            noise.extend((def_start..=def_end).filter(|n| !keep.contains(n)));
        }
    }

    let gap = |skipped: u32| (skipped > 3).then_some(FenceLine::Gap(skipped));
    let mut shown = Vec::new();
    let mut skipped = 0;
    let mut prev_blank = false;
    for n in start..=end {
        let Some(&line) = lines.get((n - 1) as usize) else {
            continue;
        };
        let blank = line.trim().is_empty();
        if blank && prev_blank {
            continue;
        }
        prev_blank = blank;
        if noise.contains(&n) {
            skipped += 1;
            continue;
        }
        shown.extend(gap(std::mem::take(&mut skipped)));
        shown.push(FenceLine::Code(n, line.to_owned()));
    }
    shown.extend(gap(skipped));
    Fence {
        range: (start, end),
        lines: shown,
    }
}

/// The lines a fence of `hit` spans, before any is left out.
fn shown_range(hit: &Hit, content: &str, lines: &[&str]) -> (u32, u32) {
    let total = lines.len() as u32;
    let (start, end) = if estimate_tokens(content.len() as u64) < EXPAND_FULL_FILE_THRESHOLD {
        (1, total)
    } else {
        let (s, e) = hit
            .range()
            .unwrap_or_else(|| (hit.line.saturating_sub(10), hit.line.saturating_add(10)));
        (s.max(1), e.min(total))
    };
    if !hit.is_definition() || start > 5 {
        return (start, end);
    }
    let first_code = (start..=end)
        .map_while(|n| lines.get((n - 1) as usize).map(|line| (n, line.trim())))
        .find(|(_, line)| !line.is_empty() && !is_import(line))
        .map(|(n, _)| n);
    match first_code {
        // Skip only when a line past the imports is left to show.
        Some(n) if n > start => (n, end),
        _ => (start, end),
    }
}

/// Whether a trimmed line imports a module, in any language a fence shows.
fn is_import(line: &str) -> bool {
    [
        "use ", "import ", "from ", "#include", "require(", "require ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
        || (line.starts_with("const ") && line.contains("= require("))
}

/// The symbol to feed query-aware truncation when expanding a match's body.
///
/// For an impl the user searched for the trait or interface: its label
/// (`"impl Trait for Type"` / `"Type implements Trait"`) never appears
/// verbatim in the body, so boosting on it would be a no-op.
pub(super) fn boost_query(m: &Hit) -> Option<&str> {
    match &m.kind {
        HitKind::Impl { target, .. } => Some(target),
        _ => m.name(),
    }
}
