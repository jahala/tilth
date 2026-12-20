pub mod code;
pub mod fallback;
pub mod markdown;
pub mod structured;
pub mod tabular;
pub mod test_file;

use std::path::Path;

use tilth_core::types::{FileType, Lang};

use code::{Detail, Row};

use crate::budget::largest_fitting;
use crate::format::noun;
use crate::read::ends::{Ends, Shape};

const OUTLINE_CAP: usize = 100; // max outline lines for huge files

fn max_lines(capped: bool) -> usize {
    if capped {
        OUTLINE_CAP
    } else {
        usize::MAX
    }
}

/// Generate a smart view based on file type.
pub fn generate(path: &Path, file_type: FileType, content: &str, capped: bool) -> String {
    let max_lines = max_lines(capped);

    if let FileType::Code(lang) = file_type {
        if let Some(outline) = test_outline(path, lang, content, max_lines) {
            return with_omission_note(outline, max_lines);
        }
    }

    let outline = match View::of(file_type) {
        View::Code(lang) => code::outline(content, lang, max_lines),
        View::Markdown => markdown::outline(content, max_lines),
        View::Structured => structured::outline(path, content, max_lines),
        View::Ends(view) => view.outline_of_text(content),
    };
    with_omission_note(outline, max_lines)
}

/// What [`generate`] makes a file type's outline from: the whole text, or
/// only its first and last lines. The one mapping from file type to view,
/// so a text in memory and a file streamed from disk get the same view.
pub(crate) enum View {
    Code(Lang),
    Markdown,
    Structured,
    Ends(EndsView),
}

impl View {
    pub(crate) fn of(file_type: FileType) -> Self {
        match file_type {
            FileType::Code(lang) => Self::Code(lang),
            FileType::Markdown => Self::Markdown,
            FileType::StructuredData => Self::Structured,
            FileType::Log => Self::Ends(EndsView::Log),
            FileType::Tabular => Self::Ends(EndsView::Tabular),
            FileType::Other => Self::Ends(EndsView::Other),
        }
    }
}

/// A view that shows only a text's first and last lines and its line count,
/// so a file can stream into it without being held in memory.
#[derive(Clone, Copy)]
pub(crate) enum EndsView {
    Log,
    Tabular,
    Other,
}

impl EndsView {
    /// How many lines the view shows from each end.
    pub(crate) fn shape(self) -> Shape {
        match self {
            Self::Log => fallback::LOG,
            Self::Tabular => tabular::TABULAR,
            Self::Other => fallback::OTHER,
        }
    }

    /// What [`generate`] returns for a text whose [`shape`](Self::shape)
    /// ends are `ends`.
    pub(crate) fn generate(self, ends: &Ends<'_>, capped: bool) -> String {
        with_omission_note(self.render(ends), max_lines(capped))
    }

    /// The view of `text`, held in memory, before any omission note.
    fn outline_of_text(self, text: &str) -> String {
        self.render(&Ends::of_text(text, self.shape()))
    }

    fn render(self, ends: &Ends<'_>) -> String {
        match self {
            Self::Log | Self::Other => fallback::excerpt(ends),
            Self::Tabular => tabular::render(ends),
        }
    }
}

/// A test file's outline by its test structure, when it has one.
fn test_outline(path: &Path, lang: Lang, content: &str, max_lines: usize) -> Option<String> {
    tilth_core::types::is_test_file(path)
        .then(|| test_file::outline(content, lang, max_lines))
        .flatten()
}

/// A file's outline, for a read to show.
pub enum Outline<'a> {
    /// A code file outlined by its entries, which show at any [`Detail`].
    Code(code::Entries),
    /// Any other outline, as [`generate`] made it.
    Text(&'a str),
}

impl<'a> Outline<'a> {
    /// The outline of a file whose outline [`generate`] made as `generated`:
    /// its entries when it made it from them.
    pub fn of(
        path: &Path,
        file_type: FileType,
        content: &str,
        capped: bool,
        generated: &'a str,
    ) -> Self {
        let FileType::Code(lang) = file_type else {
            return Self::Text(generated);
        };
        let max_lines = max_lines(capped);
        if test_outline(path, lang, content, max_lines).is_some() {
            return Self::Text(generated);
        }
        code::Entries::parse(content, lang, max_lines).map_or(Self::Text(generated), Self::Code)
    }
}

/// The most an outline may cost, in percent of its file's bytes. A dial: on
/// the fixture repositories, 15 keeps most signatures and every member.
pub(crate) const SHARE_PERCENT: u64 = 15;

/// `outline`, of a file of `byte_len` bytes, as a read shows it in `room`
/// tokens. A code outline takes the most [`Detail`] that fits in
/// [`SHARE_PERCENT`] of the file and in `room`; then only `room` cuts, whole
/// entries from the end, or whole lines of any other outline. It closes with
/// what it left out and the call that reads lines.
pub fn shown(outline: &Outline<'_>, byte_len: u64, room: Option<u64>) -> String {
    let fits = |text: &str| room.is_none_or(|room| crate::budget::fits(text, room));
    let entries = match outline {
        Outline::Code(entries) => entries,
        Outline::Text(text) if fits(text) => return (*text).to_string(),
        Outline::Text(text) => {
            let lines: Vec<&str> = text.lines().collect();
            let total = lines.len();
            return fitted(
                total,
                |kept| lines[..kept].join("\n"),
                |kept| closing_line(Detail::Full, (kept, total, "line", "lines"), &[]),
                fits,
            );
        }
    };
    let share = byte_len.saturating_mul(SHARE_PERCENT) / 100;
    let body = |rows: &[Row<'_>], detail| {
        with_omission_note(entries.render(rows, detail), entries.max_lines)
    };
    let closing = |rows: &[Row<'_>], kept, detail| {
        let unit = (kept, rows.len(), "entry", "entries");
        closing_line(detail, unit, &code::examples(rows))
    };
    let detail = Detail::LADDER
        .into_iter()
        .find(|&detail| {
            let rows = entries.rows(detail);
            let body = body(&rows, detail);
            body.len() as u64 <= share && fits(&(body + &closing(&rows, rows.len(), detail)))
        })
        .unwrap_or(Detail::TopNames);
    let rows = entries.rows(detail);
    fitted(
        rows.len(),
        |kept| body(&rows[..kept], detail),
        |kept| closing(&rows, kept, detail),
        fits,
    )
}

/// The first `kept` of `total` items, as `body` renders them, then the
/// `closing` line for them: all of them when that fits, else the most that do.
fn fitted(
    total: usize,
    body: impl Fn(usize) -> String,
    closing: impl Fn(usize) -> String,
    fits: impl Fn(&str) -> bool,
) -> String {
    let shown = |kept| body(kept) + &closing(kept);
    let whole = shown(total);
    if fits(&whole) {
        return whole;
    }
    shown(largest_fitting(total, |kept| fits(&shown(kept))).unwrap_or(0))
}

/// The line that closes an outline shown at `detail` with `kept` of its
/// `total` entries or lines: what it left out, then the call that reads the
/// `examples` ranges among the kept. Empty when it has neither.
fn closing_line(
    detail: Detail,
    (kept, total, one, many): (usize, usize, &str, &str),
    examples: &[(usize, (u32, u32))],
) -> String {
    let mut left_out = match detail {
        Detail::Full => vec![],
        Detail::Signatures => vec!["docs left out".to_string()],
        Detail::Names => vec!["signatures and docs left out".to_string()],
        Detail::TopNames => vec!["members, signatures and docs left out".to_string()],
    };
    if kept < total {
        left_out.push(format!(
            "{kept} of {total} {} shown",
            noun(total, one, many)
        ));
    }
    let mut sentences = Vec::new();
    if !left_out.is_empty() {
        sentences.push(format!("Outline shortened: {}.", left_out.join("; ")));
    }
    let ranges: Vec<String> = examples
        .iter()
        .filter(|&&(row, _)| row < kept)
        .map(|(_, (start, end))| format!("\"{start}-{end}\""))
        .collect();
    match ranges.as_slice() {
        [first, second, ..] => sentences.push(format!(
            "Read lines with section: {first}, or several with sections: [{first}, {second}]."
        )),
        [only] => sentences.push(format!("Read lines with section: {only}.")),
        [] => {}
    }
    if sentences.is_empty() {
        return String::new();
    }
    format!("\n\n> {}", sentences.join(" "))
}

/// Append a note when the outline likely hit `max_lines` and more symbols
/// exist below. Without this note, agents read the outline as exhaustive
/// and miss symbols below the cap.
///
/// Note: `max_lines` is an entry cap inside `format_entries` (one
/// `out.push(...)` per entry, joined with `\n`). For the code-outline path
/// `outline.lines().count() == entry_count` exactly. For other backends
/// (markdown, structured, tabular) the same identity holds because each
/// pushes single-line entries. So the heuristic compares like-for-like.
/// We avoid claiming a specific count in the user-facing message — we
/// only state that more symbols exist, which is the actionable signal.
fn with_omission_note(outline: String, max_lines: usize) -> String {
    if max_lines == usize::MAX {
        return outline;
    }
    if outline.lines().count() < max_lines {
        return outline;
    }
    format!(
        "{outline}\n\n> outline truncated — more symbols exist below the cap. \
         Use section=\"<start>-<end>\" with the line numbers shown in [...] \
         brackets above, or tilth_search \"<name>\" for a specific symbol."
    )
}

#[cfg(test)]
mod tests {
    use super::{code, shown, with_omission_note, Detail, Outline};
    use std::fmt::Write as _;

    /// A head-and-tail view, a log or a key list has no `[n]` entries, so
    /// the closing line said what was left out with nothing after it. It
    /// counts lines for such a view.
    #[test]
    fn fit_note_counts_lines_when_the_view_has_no_entries() {
        let view = (0..400).fold(String::new(), |mut s, i| {
            let _ = writeln!(s, "log line {i} with some text in it");
            s
        });
        let cut = shown(&Outline::Text(&view), 0, Some(200));
        assert!(!cut.contains("shortened: ."), "{cut}");
        let shown = cut.lines().filter(|l| l.starts_with("log line")).count();
        assert!(
            cut.contains(&format!("{shown} of 400 lines shown")),
            "{}",
            &cut[cut.len().saturating_sub(200)..]
        );
    }

    /// When the cut dropped only lines that are not entries, such as the
    /// closing "outline truncated" note of a capped outline, every entry
    /// stayed and the closing line said what was left out with nothing
    /// after it.
    #[test]
    fn fit_note_names_cut_lines_when_every_entry_stays() {
        let mut view = (0..20).fold(String::new(), |mut s, i| {
            let _ = writeln!(s, "[{i}] fn f{i}()");
            s
        });
        view.push_str(&"> a closing note that is not an entry. ".repeat(20));
        let cut = shown(&Outline::Text(&view), 0, Some(120));
        assert!(!cut.contains("shortened: ."), "{cut}");
        assert!(cut.contains("[19] fn f19()"), "{cut}");
        assert!(cut.contains("20 of 21 lines shown"), "{cut}");
    }

    /// The closing call named the first ranges of the outline, so for a
    /// class that spans the file it named the whole file. It names entries
    /// without members.
    #[test]
    fn the_closing_call_names_entries_without_members() {
        let src = "import os\n\nclass App:\n    def __init__(self):\n        pass\n\n    def route(self):\n        pass\n\n\ndef main():\n    pass\n";
        let entries =
            code::Entries::parse(src, tilth_core::types::Lang::Python, usize::MAX).unwrap();
        let examples = code::examples(&entries.rows(Detail::Full));
        let ranges: Vec<(u32, u32)> = examples.into_iter().map(|(_, range)| range).collect();
        assert_eq!(ranges, [(4, 5), (7, 8)]);
    }

    #[test]
    fn note_appended_when_at_cap() {
        let outline = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = with_omission_note(outline, 100);
        assert!(result.contains("outline truncated"));
    }

    #[test]
    fn no_note_when_under_cap() {
        let outline = (0..50)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = with_omission_note(outline.clone(), 100);
        assert_eq!(result, outline);
    }

    #[test]
    fn no_note_when_uncapped() {
        let outline = (0..200)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = with_omission_note(outline.clone(), usize::MAX);
        assert_eq!(result, outline);
    }

    /// Integration test: drive the full `generate()` pipeline with a
    /// real Rust source containing more than `OUTLINE_CAP` top-level
    /// functions. Verifies the cap actually fires and that
    /// `with_omission_note` is wired into the pipeline correctly —
    /// not just exercised in isolation.
    #[test]
    fn integration_note_on_capped_code_file() {
        let src = (0..150).fold(String::new(), |mut s, i| {
            let _ = writeln!(s, "pub fn func_{i}() {{}}");
            s
        });
        let path = std::path::Path::new("fake.rs");
        let file_type = tilth_core::types::FileType::Code(tilth_core::types::Lang::Rust);
        let result = super::generate(path, file_type, &src, true);
        assert!(
            result.contains("outline truncated"),
            "expected truncation note for 150 funcs over OUTLINE_CAP=100, got:\n{result}"
        );
    }

    /// Integration test: a small file (5 functions) must NOT produce
    /// the truncation note even when `capped=true` is passed, because
    /// the actual entry count is well below the cap.
    #[test]
    fn integration_no_note_on_small_code_file() {
        let src = (0..5).fold(String::new(), |mut s, i| {
            let _ = writeln!(s, "pub fn func_{i}() {{}}");
            s
        });
        let path = std::path::Path::new("fake.rs");
        let file_type = tilth_core::types::FileType::Code(tilth_core::types::Lang::Rust);
        let result = super::generate(path, file_type, &src, true);
        assert!(
            !result.contains("outline truncated"),
            "spurious truncation note for 5 funcs (under OUTLINE_CAP=100):\n{result}"
        );
    }
}
