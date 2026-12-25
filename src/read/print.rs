//! Writes a read's answer to its budget. It takes the answer and reads
//! nothing: every file was read once, into the answer, before.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::Path;

use super::fit::{Holds, Lines, Text, argument, rows};
use super::outline;
use super::{
    Batch, Block, Body, FileAnswer, Head, Outlined, Related, Show, Whole, outline_saves_enough,
};
use crate::anchor::anchored;
use crate::fit::{bytes, counted, fair_share, left_out, longest};
use crate::format;
use crate::types::{ViewMode, estimate_tokens};
use tilth_core::program::shown;
use tilth_core::{LineRange, OutlineEntry, Unit};

/// How many of a file's local imports the "Related:" hint names, in
/// import order.
const RELATED_HINT_LIMIT: usize = 8;

/// What a read prints of one file, for any budget to cut.
enum Printed<'a> {
    /// Lines of the file.
    Text(Text<'a>),
    /// Something made from the file, in place of its lines.
    Outline(OutlineView<'a>),
    /// The whole file where it fits, the other view where it does not.
    WholeOr(Text<'a>, Box<Self>),
    /// A directory's entries, a line each, under the header.
    Listing(String, &'a [String]),
    /// What no budget shortens: the line on an empty file, a binary, an error.
    Fixed(String),
}

/// An outline and what it prints under: the header, and any banner.
struct OutlineView<'a> {
    head: String,
    outline: outline::Outline<'a>,
    /// The length of the file.
    bytes: u64,
}

impl OutlineView<'_> {
    fn fit(&self, budget: u64) -> String {
        outline::shown(&self.head, &self.outline, self.bytes, budget)
    }
}

impl Printed<'_> {
    /// What a read with no budget prints.
    fn whole(&self) -> String {
        match self {
            Self::Text(text) | Self::WholeOr(text, _) => text.whole(),
            Self::Outline(outline) => outline.fit(u64::MAX),
            Self::Listing(head, entries) => listing(head, entries, u64::MAX, u64::MAX),
            Self::Fixed(text) => text.clone(),
        }
    }

    /// The bytes of the whole print.
    fn len(&self) -> usize {
        match self {
            Self::Text(text) | Self::WholeOr(text, _) => text.len(),
            _ => self.whole().len(),
        }
    }

    fn fits(&self, budget: u64) -> bool {
        self.len() <= bytes(budget)
    }

    /// Whether a budget cuts it to lines of the file, which it ends with the
    /// call that reads on.
    fn cuts_to_lines(&self) -> bool {
        match self {
            Self::Text(_) => true,
            Self::WholeOr(_, other) => other.cuts_to_lines(),
            Self::Outline(_) | Self::Listing(..) | Self::Fixed(_) => false,
        }
    }

    /// The whole print where it fits `budget`. Otherwise as much of it as
    /// fits, by whole lines or entries, under the header and above a line
    /// that says what is left out, `of` the file it names when lines of that
    /// file stand between the two.
    fn fit(&self, budget: u64, of: &str) -> String {
        match self {
            Self::WholeOr(text, other) if !text.fits(budget) => other.fit(budget, of),
            Self::Text(text) | Self::WholeOr(text, _) => {
                let kept = text.kept(budget);
                text.cut(kept, budget, if kept == 0 { "" } else { of })
            }
            Self::Outline(outline) => outline.fit(budget),
            Self::Listing(head, entries) => listing(head, entries, budget, budget),
            Self::Fixed(text) => text.clone(),
        }
    }

    /// The header and the line that says what is left out, which print under
    /// any budget, and the least budget that holds them, which they name.
    fn floor(&self) -> (String, u64) {
        let mut budget = 0;
        loop {
            let floor = match self {
                Self::Text(text) => text.cut(0, budget, ""),
                Self::Outline(outline) => outline.fit(0),
                Self::WholeOr(_, other) => return other.floor(),
                Self::Listing(head, entries) => listing(head, entries, 0, budget),
                Self::Fixed(text) => text.clone(),
            };
            let needs = estimate_tokens(floor.len() as u64);
            if needs <= budget {
                return (floor, budget);
            }
            budget = needs;
        }
    }
}

/// The first of `entries` that fit in `room` tokens under `head`, and the
/// count of those `budget` left out.
fn listing(head: &str, entries: &[String], room: u64, budget: u64) -> String {
    rows(head, entries, room, |kept| {
        if kept == entries.len() {
            return String::new();
        }
        let what = counted([(entries.len() - kept, ("item", "items"))]);
        let gap = if kept == 0 { "\n\n" } else { "\n" };
        let how = "Raise budget, or list fewer with a glob.";
        format!("{gap}{}", left_out(&what, budget, how))
    })
}

/// Whether `answer` prints whole in `budget`.
pub(super) fn fits(answer: &FileAnswer, budget: u64) -> bool {
    view(answer).fits(budget)
}

/// Whether what `answer` prints in `budget` leaves room for a hint under it.
/// A cut text takes none: it ends with the call that reads on.
pub(super) fn takes_hint(answer: &FileAnswer, budget: u64) -> bool {
    let view = view(answer);
    let len = if view.cuts_to_lines() {
        view.len()
    } else {
        view.fit(budget, "").len()
    };
    len < bytes(budget)
}

/// The text of a read of one file, as `show` asked for it, cut to `budget`.
/// The hint naming `units` prints last, only where it fits under that.
pub(super) fn one(answer: &FileAnswer, units: &[Unit], show: &Show, budget: Option<u64>) -> String {
    let budget = budget.unwrap_or(u64::MAX);
    let text = view(answer).fit(budget, "");
    let hint = match show {
        Show::View { related, .. } => related_hint(units, related),
        Show::Section { .. } | Show::Sections { .. } => String::new(),
    };
    if text.len() + hint.len() <= bytes(budget) {
        text + &hint
    } else {
        text
    }
}

/// What stands between two files of a batch.
const SEPARATOR: &str = "\n\n";

/// What a batch prints: its files, in the order asked, then the line that
/// says where a deadline stopped it.
struct Batched<'a> {
    files: Vec<(&'a Path, Printed<'a>)>,
    stopped: Option<String>,
}

impl<'a> Batched<'a> {
    fn of(answer: &'a Batch) -> Self {
        let files = answer.files.iter().map(|file| match file {
            Ok(file) => (file.head.path.as_path(), view(file)),
            Err((path, e)) => {
                let line = format!("# {} — error: {e}", shown::path(path));
                (path.as_path(), Printed::Fixed(line))
            }
        });
        let read = answer.files.len();
        let stopped = (read < answer.asked).then(|| {
            format!(
                "# batch read stopped — deadline exceeded after {read}/{} {}. \
                 Reduce batch size or set TILTH_BATCH_TIMEOUT=<seconds>.",
                answer.asked,
                format::noun(answer.asked, "file", "files")
            )
        });
        Self {
            files: files.collect(),
            stopped,
        }
    }

    fn fits(&self, budget: u64) -> bool {
        let files = self.files.iter().map(|(_, file)| file.len());
        let lens = files.chain(self.stopped.iter().map(String::len));
        let len: usize = lens.map(|len| len + SEPARATOR.len()).sum();
        len.saturating_sub(SEPARATOR.len()) <= bytes(budget)
    }

    /// `files` as they print, the line on the deadline, and the line `left`.
    fn joined(&self, files: impl Iterator<Item = String>, left: Option<String>) -> String {
        let lines = self.stopped.clone().into_iter().chain(left);
        files.chain(lines).collect::<Vec<_>>().join(SEPARATOR)
    }
}

/// One file of a batch over its budget, for a share of it to cut.
struct Part<'a> {
    file: &'a Printed<'a>,
    /// ` of <path>`, for the last line of a cut text: the header is far
    /// above it there, and a line of the file can look like one.
    of: String,
    /// The tokens the separator and `of` take of the file's share.
    beside: u64,
    /// The least the file prints.
    floor: String,
    /// The tokens its floor and its whole print take, all included.
    least: u64,
    most: u64,
}

impl<'a> Part<'a> {
    fn of(path: &Path, file: &'a Printed<'a>) -> Self {
        let of = if file.cuts_to_lines() {
            format!(" of {}", shown::path(path))
        } else {
            String::new()
        };
        let beside = estimate_tokens((SEPARATOR.len() + of.len()) as u64);
        let most = estimate_tokens((file.len() + SEPARATOR.len()) as u64);
        let (mut floor, budget) = file.floor();
        let mut least = budget + beside;
        if most <= least {
            (floor, least) = (file.whole(), most);
        }
        Self {
            file,
            of,
            beside,
            floor,
            least,
            most,
        }
    }

    /// The file within `share`, or within the least it takes: what a read of
    /// it alone shows in the budget that leaves it.
    fn within(&self, share: u64) -> String {
        if share.max(self.least) >= self.most {
            self.file.whole()
        } else {
            let budget = share.max(self.least) - self.beside;
            self.file.fit(budget, &self.of)
        }
    }
}

/// Whether the batch prints whole in `budget`.
pub(super) fn batch_fits(answer: &Batch, budget: u64) -> bool {
    Batched::of(answer).fits(budget)
}

/// The text of a batch. When it is over `budget`, the biggest files shrink,
/// each to a fair share ([`fair_share`]), so small files stay whole. When not
/// even every file's floor fits, the last files are left out, and the last
/// line names them; the first file stays, so reading on ends.
pub(super) fn batch(answer: &Batch, budget: Option<u64>) -> String {
    let batch = Batched::of(answer);
    let files = batch.files.iter();
    let Some(budget) = budget.filter(|&budget| !batch.fits(budget)) else {
        return batch.joined(files.map(|(_, file)| file.whole()), None);
    };
    let parts: Vec<Part> = files.map(|(path, file)| Part::of(path, file)).collect();
    let stopped = batch.stopped.iter().map(|line| {
        let tokens = estimate_tokens((line.len() + SEPARATOR.len()) as u64);
        (tokens, tokens)
    });
    let costs = parts.iter().map(|part| (part.least, part.most));
    let costs: Vec<(u64, u64)> = costs.chain(stopped).collect();
    if let Some(share) = fair_share(&costs, budget) {
        return batch.joined(parts.iter().map(|part| part.within(share)), None);
    }
    let floors = |kept: usize| parts.iter().take(kept).map(|part| part.floor.clone());
    let left = |kept: usize| {
        let paths = batch.files.iter().skip(kept).map(|(path, _)| path);
        let paths: Vec<String> = paths.map(|p| shown::path(p).to_string()).collect();
        let what = counted([(paths.len(), ("file", "files"))]);
        let how = format!("Read on with {}.", argument("path", "paths", &paths));
        (!paths.is_empty()).then(|| left_out(&what, budget, &how))
    };
    longest(
        parts.len().saturating_sub(1),
        budget,
        |more| batch.joined(floors(1 + more), None),
        |more| batch.joined(floors(1 + more), left(1 + more)),
    )
}

/// The "Related:" hint naming `units`, each as `related` shows it: the
/// first [`RELATED_HINT_LIMIT`], then how many more there are. Empty when
/// there are none.
fn related_hint(units: &[Unit], related: &Related) -> String {
    let named = |shown: &dyn Fn(&Unit) -> String| {
        format!(
            "\n\n> Related: {}",
            format::capped_list(units.iter().map(shown), RELATED_HINT_LIMIT)
        )
    };
    match related {
        Related::Off => String::new(),
        _ if units.is_empty() => String::new(),
        Related::AsRead => named(&|unit| format::shown_unit(unit, unit.path())),
        Related::RelativeTo(scope) => named(&|unit| format::rel_unit(unit, scope)),
    }
}

/// The view of one file.
fn view(answer: &FileAnswer) -> Printed<'_> {
    let head = &answer.head;
    let path = head.path.as_path();
    match &answer.body {
        Body::Listing(entries) => {
            let items = format::noun(entries.len(), "item", "items");
            let head = format!("# {} ({} {items})", shown::path(path), entries.len());
            Printed::Listing(head, entries)
        }
        Body::Empty => Printed::Fixed(empty_view(path)),
        Body::Binary { mime } => Printed::Fixed(format::binary_header(path, head.bytes, mime)),
        Body::Bare(mode) => Printed::Fixed(head.header(*mode)),
        Body::Ranges { blocks, anchors } => {
            Printed::Text(ranges(head, blocks, *anchors && !head.lossy))
        }
        Body::Whole(whole) => Printed::Text(full_view(head, whole)),
        Body::OverCap { cap, outline } => Printed::Outline(OutlineView {
            head: full_skipped_head(head, *cap) + &outline.unread_note(),
            outline: outline.view(),
            bytes: head.bytes,
        }),
        Body::Small {
            whole,
            outline: Some(outline),
        } => whole_or_outline(head, whole, outline_view(head, outline)),
        Body::Small {
            whole,
            outline: None,
        }
        | Body::Unoutlined(whole) => whole_or_start(head, whole),
        Body::Large { outline, whole } => {
            let outline = outline_view(head, outline);
            // An outline that saves too little gives way to the full view, but
            // only where that fits the budget: cut to fit, it would show the
            // first lines and hide everything after them, where the outline
            // names them all.
            let saves = outline_saves_enough(outline.outline.text(), estimate_tokens(head.bytes));
            match whole {
                Some(whole) if !saves => whole_or_outline(head, whole, outline),
                _ => Printed::Outline(outline),
            }
        }
        Body::Signature { text, outline } => Printed::Text(signature(head, text, outline)),
        Body::Stripped { text, skip } => Printed::Text(stripped(head, text, skip)),
    }
}

/// The view of an empty file, and of a pipe, socket or device: the header
/// alone.
pub(super) fn empty_view(path: &Path) -> String {
    format::file_header(path, 0, 0, ViewMode::Empty)
}

pub(super) const LOSSY: &str = " (not valid UTF-8; invalid bytes replaced, hash edits refused)";

impl Head {
    fn warning(&self) -> &'static str {
        if self.lossy { LOSSY } else { "" }
    }

    fn header(&self, mode: ViewMode) -> String {
        format::file_header(&self.path, self.bytes, self.lines, mode) + self.warning()
    }
}

/// The file whole, under its header.
fn full_view<'a>(head: &Head, whole: &'a Whole) -> Text<'a> {
    let text = if whole.anchors && !head.lossy {
        anchored(whole.text.lines(), 1).into()
    } else {
        Cow::Borrowed(whole.text.as_str())
    };
    let header = head.header(ViewMode::Full);
    let numbers = (1..=head.lines).collect();
    Text::of(header, Holds::Line, text, numbers, head.lines)
}

fn whole_or_outline<'a>(head: &Head, whole: &'a Whole, outline: OutlineView<'a>) -> Printed<'a> {
    Printed::WholeOr(full_view(head, whole), Box::new(Printed::Outline(outline)))
}

/// The file whole where it fits, else the start of it under a header that
/// says so.
fn whole_or_start<'a>(head: &Head, whole: &'a Whole) -> Printed<'a> {
    let start = Text {
        head: head.header(ViewMode::Start),
        ..full_view(head, whole)
    };
    Printed::WholeOr(full_view(head, whole), Box::new(Printed::Text(start)))
}

/// `outlined` under the file's header and the note on what it leaves out.
fn outline_view<'a>(head: &Head, outlined: &'a Outlined) -> OutlineView<'a> {
    let header = head.header(outlined.mode);
    OutlineView {
        head: header + &outlined.outline.unread_note(),
        outline: outlined.outline.view(),
        bytes: head.bytes,
    }
}

/// What stands over the outline of a file read in full, by `full` or a piped
/// CLI read, that is over `cap`: the header and a banner that says how to lift
/// the cap. The banner names no parameter, since a piped read passes none.
pub(super) fn full_skipped_head(head: &Head, cap: u64) -> String {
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
    let header = head.header(ViewMode::Outline);
    let bytes = head.bytes;
    format!(
        "{header}\n\n> **full read skipped**: file is {file_mb:.1}MB (cap: {cap_mb:.1}MB). \
         Use `section` to read specific ranges, or set TILTH_FULL_SIZE_CAP={bytes} to override."
    )
}

/// The header of a section read of `blocks`, sized by the lines they hold.
fn section_header(head: &Head, blocks: &[Block]) -> String {
    let ranges: Vec<LineRange> = blocks.iter().map(|b| b.lines).collect();
    let bytes = blocks.iter().map(|b| b.text.len() as u64).sum();
    format::section_header(&head.path, bytes, &ranges, head.lines as usize) + head.warning()
}

/// The lines of `block`, each under its number, or its hash anchor where
/// `anchors` is set.
fn lines(block: &Block, anchors: bool) -> String {
    let start = block.lines.first();
    if anchors {
        anchored(block.text.lines(), start as usize)
    } else {
        format::number_lines(&block.text, start)
    }
}

/// Line ranges under one `[section]` header; when there is more than one,
/// each block is preceded by a `─── lines X-Y ───` delimiter.
fn ranges(head: &Head, blocks: &[Block], anchors: bool) -> Text<'static> {
    let header = section_header(head, blocks);
    let numbers = |block: &Block| block.lines.numbers().collect();
    if let [block] = blocks {
        let text = lines(block, anchors).into();
        return Text::of(
            header,
            Holds::Line,
            text,
            numbers(block),
            block.lines.last(),
        );
    }
    let blocks = blocks.iter().map(|block| Lines {
        heading: format!(
            "\n\n─── lines {}-{} ───\n",
            block.lines.first(),
            block.lines.last()
        ),
        text: lines(block, anchors).into(),
        numbers: numbers(block),
        end: block.lines.last(),
    });
    Text {
        head: header,
        blocks: blocks.collect(),
        holds: Holds::Line,
    }
}

/// The lines that declare something in a code file, or name a suite or a
/// test of a test file, each once and with its hash anchor.
fn signature(head: &Head, text: &str, outline: &tilth_core::Outline) -> Text<'static> {
    let mut numbers: Vec<u32> = outline.tests.iter().map(|test| test.start_line).collect();
    declared(&outline.entries, &mut numbers);
    numbers.retain(|&number| (1..=head.lines).contains(&number));
    numbers.sort_unstable();
    numbers.dedup();
    let lines: Vec<&str> = text.lines().collect();
    let mut body = String::new();
    for &number in &numbers {
        let line = lines[number as usize - 1];
        if head.lossy {
            let _ = writeln!(body, "{number}  {line}");
        } else {
            body.push_str(&anchored([line], number as usize));
        }
    }
    body.truncate(body.trim_end().len());
    let header = head.header(ViewMode::Signature);
    let header = header + &outline::unread_note(outline);
    Text::of(header, Holds::Declaration, body.into(), numbers, head.lines)
}

/// The first line of each of `entries` and of their members.
fn declared(entries: &[OutlineEntry], out: &mut Vec<u32>) {
    for entry in entries {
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
    let header = head.header(ViewMode::Stripped);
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

    use tilth_core::Lang;
    use tilth_core::program::lang::outline_language;

    /// What the printer may take from the read module: the answer's types,
    /// the fit and outline modules, and the pure rule of when an outline saves
    /// enough, which the answer asks too. Anything else of `super` may read.
    const FROM_READ: [&str; 12] = [
        "Batch",
        "Block",
        "Body",
        "FileAnswer",
        "Head",
        "Outlined",
        "Related",
        "Show",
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
        let tree = tilth_core::program::parser::tree(&rust, code).unwrap();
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
        use crate::search::print::tests::{READS, identifiers};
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
