//! Writes a read's answer to its budget. It takes the answer and reads
//! nothing: every file was read once, into the answer, before.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::Path;

use super::fit::{Holds, Lines, Text};
use super::outline;
use super::{
    outline_saves_enough, Batch, Block, Body, FileAnswer, Head, Outlined, Related, Show, View,
    Whole,
};
use crate::format;
use crate::types::{estimate_tokens, ViewMode};
use tilth_core::types::{OutlineEntry, OutlineKind};
use tilth_core::{shown, Unit};

/// How many of a file's local imports the "Related:" hint names, in
/// import order.
const RELATED_HINT_LIMIT: usize = 8;

/// What a view prints, before the final cut of a read.
pub(super) enum Printed<'a> {
    /// Lines of the file, which a budget cuts by the line.
    Text(Text<'a>),
    /// Anything else, which a budget cuts by position.
    Other(String),
}

impl Printed<'_> {
    fn whole(self) -> String {
        match self {
            Self::Text(text) => text.whole(),
            Self::Other(text) => text,
        }
    }
}

/// The text of a read of one file, as `show` asked for it, cut to `budget`,
/// with the hint naming `units` where it asks for one.
pub(super) fn one(answer: &FileAnswer, units: &[Unit], show: &Show, budget: Option<u64>) -> String {
    let hint = match show {
        Show::View { related, .. } => related_hint(units, related),
        Show::Section { .. } | Show::Sections { .. } => String::new(),
    };
    match (view(answer, answer.room), budget) {
        // The hint is the last thing a budget keeps: it prints under a whole
        // text, where it fits.
        (Printed::Text(text), Some(budget))
            if text.len() + hint.len() > crate::fit::bytes(budget) =>
        {
            text.fit(budget)
        }
        // A fitted hint was taken out of the room an outline was answered
        // for, so the final cut never removes the note that says what a fit
        // left out.
        (Printed::Other(text), Some(budget)) => crate::budget::apply(&(text + &hint), budget),
        (printed, _) => printed.whole() + &hint,
    }
}

/// The text of a batch, each file first at its own size. Only when the
/// batch is over the budget do the biggest files shrink, each to a fair
/// share ([`fair_share`]), so small files stay whole.
pub(super) fn batch(answer: &Batch, view: View, budget: Option<u64>) -> String {
    let fit = budget.filter(|_| view.is_fitted());
    let mut results: Vec<String> = answer
        .files
        .iter()
        .map(|file| match file {
            Ok(file) => within(file, fit),
            Err((path, e)) => format!("# {} — error: {}", shown::path(path), e),
        })
        .collect();
    let read = answer.files.len();
    if read < answer.asked {
        results.push(format!(
            "# batch read stopped — deadline exceeded after {read}/{} {}. \
             Reduce batch size or set TILTH_BATCH_TIMEOUT=<seconds>.",
            answer.asked,
            format::noun(answer.asked, "file", "files")
        ));
    }
    if let (Some(budget), Some(_)) = (budget, fit) {
        // Each file's cost in the joined batch, its separator included.
        let sizes: Vec<u64> = results
            .iter()
            .map(|r| estimate_tokens(r.len() as u64 + 2))
            .collect();
        if let Some(share) = fair_share(&sizes, budget) {
            for (i, file) in answer.files.iter().enumerate() {
                if let Ok(file) = file {
                    if sizes[i] > share {
                        // One token of the share is the separator's.
                        results[i] = within(file, Some(share.saturating_sub(1)));
                    }
                }
            }
        }
    }
    let text = results.join("\n\n");
    match budget {
        Some(budget) => crate::budget::apply(&text, budget),
        None => text,
    }
}

/// The most each file of a batch may take so the batch fits in `budget`,
/// when its files' `sizes` add up to more: files under the share keep their
/// size, and what they leave is split evenly between the bigger ones.
/// `None` when the batch fits as it is.
pub(super) fn fair_share(sizes: &[u64], budget: u64) -> Option<u64> {
    if sizes.iter().sum::<u64>() <= budget {
        return None;
    }
    let mut sorted = sizes.to_vec();
    sorted.sort_unstable();
    let mut left = budget;
    for (k, &size) in sorted.iter().enumerate() {
        let share = left / (sorted.len() - k) as u64;
        if size > share {
            return Some(share);
        }
        left -= size;
    }
    None
}

/// The "Related:" hint naming `units`, each as `related` shows it: the
/// first [`RELATED_HINT_LIMIT`], then how many more there are. Empty when
/// there are none.
pub(super) fn related_hint(units: &[Unit], related: &Related) -> String {
    let named = |shown: &dyn Fn(&Unit) -> String| {
        format!(
            "\n\n> Related: {}",
            format::capped_list(units.iter().map(shown), RELATED_HINT_LIMIT)
        )
    };
    match related {
        Related::Off => String::new(),
        _ if units.is_empty() => String::new(),
        Related::Fitted => named(&|unit| format::shown_unit(unit, unit.path())),
        Related::Appended(scope) => named(&|unit| format::rel_unit(unit, scope)),
    }
}

/// The view of one file within `budget`, or within the room it was
/// answered for where that is more: what it holds was chosen for that room,
/// and serves no smaller one.
fn within(answer: &FileAnswer, budget: Option<u64>) -> String {
    view(
        answer,
        budget
            .zip(answer.room)
            .map(|(budget, room)| budget.max(room)),
    )
    .whole()
}

/// The view of one file within `budget`: a file whose whole view does not
/// fit gets its outline, cut to fit.
fn view(answer: &FileAnswer, budget: Option<u64>) -> Printed<'_> {
    let head = &answer.head;
    let path = head.path.as_path();
    let fits = |view: &Text| budget.is_none_or(|budget| view.fits(budget));
    match &answer.body {
        Body::Listing(entries) => Printed::Other(format!(
            "# {} ({} {})\n\n{}",
            shown::path(path),
            entries.len(),
            format::noun(entries.len(), "item", "items"),
            entries.join("\n")
        )),
        Body::Empty => Printed::Other(empty_view(path)),
        Body::Binary { mime } => Printed::Other(format::binary_header(path, head.bytes, mime)),
        Body::Bare(mode) => {
            Printed::Other(format::file_header(path, head.bytes, head.lines, *mode))
        }
        Body::Ranges { blocks, anchors } => Printed::Text(ranges(head, blocks, *anchors)),
        Body::Whole(whole) => Printed::Text(full_view(head, whole)),
        Body::OverCap { cap, outline } => {
            let shown = outline::shown(&outline.view(), head.bytes, None);
            Printed::Other(full_skipped_view(head, *cap, &shown))
        }
        Body::Small { whole, outline } => {
            let view = full_view(head, whole);
            match outline {
                Some(Outlined { outline, mode }) if !fits(&view) => {
                    Printed::Other(outline_view(head, *mode, &outline.view(), budget))
                }
                _ => Printed::Text(view),
            }
        }
        Body::Large {
            outline: Outlined { outline, mode },
            whole,
        } => {
            // OGATE, only when the full view fits the budget, though: cut to
            // fit, it would show the first lines and hide everything after
            // them, where the outline names them all.
            let shown = outline.view();
            let saves = outline_saves_enough(shown.text(), estimate_tokens(head.bytes));
            if let Some(whole) = whole.as_ref().filter(|_| !saves) {
                let view = full_view(head, whole);
                if fits(&view) {
                    return Printed::Text(view);
                }
            }
            Printed::Other(outline_view(head, *mode, &shown, budget))
        }
        Body::Signature { text, outline } => {
            Printed::Text(signature(head, text, outline.as_deref()))
        }
        Body::Stripped { text, skip } => Printed::Text(stripped(head, text, skip)),
    }
}

/// The view of an empty file, and of a pipe, socket or device: the header
/// alone.
pub(super) fn empty_view(path: &Path) -> String {
    format::file_header(path, 0, 0, ViewMode::Empty)
}

/// The file whole, under its header.
pub(super) fn full_view<'a>(head: &Head, whole: &'a Whole) -> Text<'a> {
    let text = if whole.anchors {
        format::hashlines(&whole.text, 1).into()
    } else {
        Cow::Borrowed(whole.text.as_str())
    };
    let header = format::file_header(&head.path, head.bytes, head.lines, ViewMode::Full);
    let numbers = (1..=head.lines).collect();
    Text::of(header, Holds::Line, text, numbers, head.lines)
}

/// `outline`, under a header in `mode`, as [`outline::shown`] shows it
/// within `budget`.
pub(super) fn outline_view(
    head: &Head,
    mode: ViewMode,
    outline: &outline::Outline,
    budget: Option<u64>,
) -> String {
    let header = format::file_header(&head.path, head.bytes, head.lines, mode);
    let room = budget.map(|b| b.saturating_sub(estimate_tokens(header.len() as u64 + 2)));
    format!("{header}\n\n{}", outline::shown(outline, head.bytes, room))
}

/// The view of a file read in full, by `full` or a piped CLI read, that is
/// over `cap`: its outline, under a banner that says how to lift the cap.
/// The banner names no parameter, since a piped read passes none.
pub(super) fn full_skipped_view(head: &Head, cap: u64, outline: &str) -> String {
    #[expect(
        clippy::cast_precision_loss,
        reason = "by design: display only; file sizes fit the f64 mantissa"
    )]
    let cap_mb = cap as f64 / 1_000_000.0;
    #[expect(
        clippy::cast_precision_loss,
        reason = "by design: display only; file sizes fit the f64 mantissa"
    )]
    let file_mb = head.bytes as f64 / 1_000_000.0;
    let header = format::file_header(&head.path, head.bytes, head.lines, ViewMode::Outline);
    let bytes = head.bytes;
    format!(
        "{header}\n\n> **full read skipped**: file is {file_mb:.1}MB (cap: {cap_mb:.1}MB). \
         Use `section` to read specific ranges, or set TILTH_FULL_SIZE_CAP={bytes} to override.\n\n{outline}"
    )
}

/// The header of a section read of `blocks`, sized by the lines they hold.
fn section_header(head: &Head, blocks: &[Block]) -> String {
    let ranges: Vec<(usize, usize)> = blocks.iter().map(|b| (b.start, b.end)).collect();
    let bytes = blocks.iter().map(|b| b.text.len() as u64).sum();
    format::section_header(&head.path, bytes, &ranges, head.lines as usize)
}

/// The lines of `block`, each under its number, or its hash anchor where
/// `anchors` is set.
fn lines(block: &Block, anchors: bool) -> String {
    let start = block.start as u32;
    if anchors {
        format::hashlines(&block.text, start)
    } else {
        format::number_lines(&block.text, start)
    }
}

/// Line ranges under one `[section]` header; when there is more than one,
/// each block is preceded by a `─── lines X-Y ───` delimiter.
fn ranges(head: &Head, blocks: &[Block], anchors: bool) -> Text<'static> {
    let header = section_header(head, blocks);
    let numbers = |block: &Block| (block.start as u32..=block.end as u32).collect();
    if let [block] = blocks {
        let text = lines(block, anchors).into();
        let end = block.end as u32;
        return Text::of(header, Holds::Line, text, numbers(block), end);
    }
    let blocks = blocks.iter().map(|block| Lines {
        heading: format!("\n\n─── lines {}-{} ───\n", block.start, block.end),
        text: lines(block, anchors).into(),
        numbers: numbers(block),
        end: block.end as u32,
    });
    Text {
        head: header,
        blocks: blocks.collect(),
        holds: Holds::Line,
    }
}

/// A code file's declaration lines, each with its hash anchor; the whole
/// file, anchored, when it declares nothing.
fn signature(head: &Head, text: &str, outline: Option<&tilth_core::Outline>) -> Text<'static> {
    let mut numbers = Vec::new();
    let mut body = String::new();
    if let Some(outline) = outline {
        let lines: Vec<&str> = text.lines().collect();
        declared(&outline.entries, &mut numbers);
        numbers.retain(|&number| (1..=head.lines).contains(&number));
        for &number in &numbers {
            let line = lines[number as usize - 1];
            body.push_str(&format::hashlines_of([line], number));
        }
    }
    let mut holds = Holds::Declaration;
    if numbers.is_empty() {
        holds = Holds::Line;
        numbers.extend(1..=head.lines);
        body = format::hashlines(text, 1);
    }
    body.truncate(body.trim_end().len());
    let header = format::file_header(&head.path, head.bytes, head.lines, ViewMode::Signature);
    Text::of(header, holds, body.into(), numbers, head.lines)
}

/// The first line of each of `entries` and of their members.
fn declared(entries: &[OutlineEntry], out: &mut Vec<u32>) {
    let mut previous_start = None;
    for entry in entries {
        // The specifiers of one export clause are entries on the same line;
        // the line prints once.
        if previous_start == Some(entry.start_line) && entry.kind == OutlineKind::Export {
            continue;
        }
        previous_start = Some(entry.start_line);
        out.push(entry.start_line);
        declared(&entry.children, out);
    }
}

/// A code file's numbered lines but those in `skip`, under a note that
/// counts them.
fn stripped(head: &Head, text: &str, skip: &std::collections::HashSet<u32>) -> Text<'static> {
    let total_lines = head.lines;
    let width = total_lines.max(1).to_string().len();
    let mut body = String::with_capacity(text.len());
    let mut numbers = Vec::new();
    for (number, line) in (1..).zip(text.lines()) {
        if !skip.contains(&number) {
            let _ = writeln!(body, "{number:>width$}  {line}");
            numbers.push(number);
        }
    }
    body.truncate(body.trim_end().len());
    let stripped = total_lines as usize - numbers.len();
    let header = format::file_header(&head.path, head.bytes, total_lines, ViewMode::Stripped);
    let note = format!(
        "// stripped {stripped} of {total_lines} {} (plain comments, debug logs, blank collapse) — non-editable view",
        format::noun(total_lines, "line", "lines")
    );
    let end = numbers.last().copied().unwrap_or(0);
    let head = format!("{header}\n{note}");
    Text::of(head, Holds::Line, body.into(), numbers, end)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tilth_core::lang::outline::outline_language;
    use tilth_core::types::Lang;

    /// What the printer may take from the read module: the answer's types,
    /// the fit and outline modules, and the pure rule OGATE shares with the
    /// answer. Anything else of `super` may read.
    const FROM_READ: [&str; 13] = [
        "Batch",
        "Block",
        "Body",
        "FileAnswer",
        "Head",
        "Outlined",
        "Related",
        "Show",
        "View",
        "Whole",
        "fit",
        "outline",
        "outline_saves_enough",
    ];

    /// The code of print.rs and fit.rs before their tests.
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the source it checks"
    )]
    fn printer_code() -> String {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/read");
        ["print.rs", "fit.rs"]
            .map(|file| {
                let mut source = std::fs::read_to_string(dir.join(file)).unwrap();
                source.truncate(source.find("#[cfg(test)]").unwrap());
                source
            })
            .concat()
    }

    /// The first segment of the path `node` names.
    fn leftmost(mut node: tree_sitter::Node<'_>) -> tree_sitter::Node<'_> {
        while let Some(path) = node.child_by_field_name("path") {
            node = path;
        }
        node
    }

    /// The names `code` takes from the read module: each `super::name` and
    /// `crate::read::name`, and the first name of each item of a `use` list
    /// under them. A glob import shows as `*`.
    fn names_from_read(code: &str) -> Vec<&str> {
        let rust = outline_language(Lang::Rust).unwrap();
        let tree = tilth_core::parsed::tree(&rust, code).unwrap();
        let text = |node: tree_sitter::Node| &code[node.byte_range()];
        let mut names = Vec::new();
        let mut nodes = vec![tree.root_node()];
        while let Some(node) = nodes.pop() {
            nodes.extend(node.children(&mut node.walk()));
            if node.kind() == "use_wildcard" {
                if ["super::", "crate::read::"]
                    .iter()
                    .any(|p| text(node).starts_with(p))
                {
                    names.push("*");
                }
                continue;
            }
            let Some(path) = node.child_by_field_name("path") else {
                continue;
            };
            if !matches!(text(path), "super" | "crate::read") {
                continue;
            }
            if let Some(name) = node.child_by_field_name("name") {
                names.push(text(name));
            } else if let Some(list) = node.child_by_field_name("list") {
                names.extend(
                    list.named_children(&mut list.walk())
                        .map(|item| text(leftmost(item))),
                );
            }
        }
        names
    }

    /// The printer takes only the answer: its code names no read, nor the
    /// resolution of a path or the clock.
    #[test]
    fn the_printer_reads_nothing() {
        use crate::search::print::tests::{identifiers, READS};
        let code = printer_code();
        let names = identifiers(&code);
        let reads: Vec<&str> = READS
            .into_iter()
            .chain(["canonical", "Instant", "SystemTime"])
            .filter(|r| names.contains(r))
            .collect();
        assert!(reads.is_empty(), "the printer names {reads:?}");
    }

    /// The printer takes from the read module only the answer's types and
    /// pure rules, so it cannot read through one of the module's helpers.
    #[test]
    fn the_printer_takes_no_read_from_its_module() {
        let code = printer_code();
        let taken: Vec<&str> = names_from_read(&code)
            .into_iter()
            .filter(|name| !FROM_READ.contains(name))
            .collect();
        assert!(
            taken.is_empty(),
            "the printer takes {taken:?} from the read module"
        );
    }

    /// The guard sees every way to take a name from the read module.
    #[test]
    fn names_from_read_sees_paths_lists_and_globs() {
        let code = "use super::{Body, outline::{self, shown}, read_text as rt};\n\
                    use crate::read::open_file;\n\
                    use super::*;\n\
                    fn f() { super::list_directory(p); crate::read::views::signature(p); }";
        let mut names = names_from_read(code);
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "*",
                "Body",
                "list_directory",
                "open_file",
                "outline",
                "read_text",
                "views"
            ]
        );
    }
}
