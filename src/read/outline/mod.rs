pub mod code;
pub mod fallback;
pub mod markdown;
pub mod structured;
pub mod tabular;
pub mod test_file;

use std::path::Path;

use tilth_core::types::{FileType, Lang};

pub use code::Detail;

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

    // Test files get special treatment regardless of language
    if tilth_core::types::is_test_file(path) {
        if let FileType::Code(lang) = file_type {
            if let Some(outline) = test_file::outline(content, lang, max_lines) {
                return with_omission_note(outline, max_lines);
            }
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

/// The outline of a code file at `detail`. `None` for any other file, and
/// for a test file whose outline is its test structure: each has only the
/// one outline [`generate`] makes.
pub fn at_detail(
    path: &Path,
    file_type: FileType,
    content: &str,
    capped: bool,
    detail: Detail,
) -> Option<String> {
    let FileType::Code(lang) = file_type else {
        return None;
    };
    let max_lines = max_lines(capped);
    if tilth_core::types::is_test_file(path)
        && test_file::outline(content, lang, max_lines).is_some()
    {
        return None;
    }
    let outline = code::outline_with(content, lang, max_lines, detail);
    Some(with_omission_note(outline, max_lines))
}

/// The most an outline may cost, in percent of its file's bytes. At half
/// the file (gin's `context.go`, #516) a reader paid almost as much as for
/// the lines and still lacked them. A dial: over the code files above the
/// outline threshold in four fixture repositories and tilth itself, 15
/// keeps the full outline of half of them and the signatures of most of
/// the rest, and no file's members go.
pub(crate) const SHARE_PERCENT: u64 = 15;

/// The bytes an outline of a file of `byte_len` bytes may cost.
pub(crate) fn share_of(byte_len: u64) -> usize {
    usize::try_from(byte_len * SHARE_PERCENT / 100).unwrap_or(usize::MAX)
}

/// `outline`, a file's outline as [`generate`] makes it, as a read shows
/// it, ending in the line that says what it left out and how to read lines.
///
/// Its detail goes down [`Detail::LADDER`] through `at` (the same outline
/// at a lower detail, `None` for a file that has no other) while it costs
/// more than `share` bytes or `room` tokens. The share never takes the
/// top-level names; only `room`, the caller's budget, cuts whole entries
/// from the end, and the closing line counts them.
pub fn shown(
    outline: &str,
    at: impl Fn(Detail) -> Option<String>,
    share: usize,
    room: Option<u64>,
) -> String {
    let fits_room = |text: &str, detail: Detail| {
        room.is_none_or(|room| {
            let lines: Vec<&str> = text.lines().collect();
            let closing = closing_line(detail, None, &examples(&lines));
            crate::types::estimate_tokens((text.len() + closing.len()) as u64) <= room
        })
    };
    let mut text = outline.to_string();
    let mut detail = Detail::Full;
    for lower in &Detail::LADDER[1..] {
        if text.len() <= share && fits_room(&text, detail) {
            break;
        }
        let Some(lower_text) = at(*lower) else {
            break;
        };
        text = lower_text;
        detail = *lower;
    }
    let lines: Vec<&str> = text.lines().collect();
    let examples = examples(&lines);
    let Some(room) = room.filter(|_| !fits_room(&text, detail)) else {
        return format!("{text}{}", closing_line(detail, None, &examples));
    };

    // Over the budget at the least detail: whole lines go from the end.
    let total_entries = lines.iter().filter(|l| is_entry(l)).count();
    // Bytes and entries of the first k lines, so each cut is measured
    // without joining: the closing line's count changes with the cut.
    let mut bytes = vec![0usize];
    let mut entries = vec![0usize];
    for line in &lines {
        let joined = usize::from(bytes.len() != 1);
        bytes.push(bytes[bytes.len() - 1] + line.len() + joined);
        entries.push(entries[entries.len() - 1] + usize::from(is_entry(line)));
    }
    let closing = |k: usize| {
        let cut = Cut {
            kept_lines: k,
            total_lines: lines.len(),
            kept_entries: entries[k],
            total_entries,
        };
        closing_line(detail, Some(cut), &examples)
    };
    let keep = (0..=lines.len())
        .rev()
        .find(|&k| crate::types::estimate_tokens((bytes[k] + closing(k).len()) as u64) <= room)
        .unwrap_or(0);
    lines[..keep].join("\n") + &closing(keep)
}

/// An outline line that is an entry: it starts with its `[n]` line range.
fn is_entry(line: &str) -> bool {
    line.trim_start().starts_with('[')
}

/// What a budget cut kept of an outline: its first `kept_lines` lines, which
/// hold `kept_entries` of its entries.
#[derive(Clone, Copy)]
struct Cut {
    kept_lines: usize,
    total_lines: usize,
    kept_entries: usize,
    total_entries: usize,
}

/// The ranges the closing line's example calls name: the first two entries
/// of `lines` with no members and more than one line, each with its index
/// in `lines`, as `start-end`. A container's range holds every member's
/// lines, as much as the whole file for a class that spans it.
fn examples(lines: &[&str]) -> Vec<(usize, String)> {
    let ranges: Vec<(usize, (u32, u32))> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| Some((i, line_range(line)?)))
        .collect();
    ranges
        .iter()
        .enumerate()
        .filter(|&(k, &(_, (start, end)))| {
            start < end && ranges.get(k + 1).is_none_or(|&(_, (next, _))| next > end)
        })
        .take(2)
        .map(|(_, &(i, (start, end)))| (i, format!("{start}-{end}")))
        .collect()
}

/// The line that closes an outline shown at `detail`, `cut` or whole: what
/// it left out, then the call that reads the [`examples`] ranges it still
/// shows, in the form `tilth_read` takes. Empty when nothing was left out
/// and there is no range to name.
fn closing_line(detail: Detail, cut: Option<Cut>, examples: &[(usize, String)]) -> String {
    let mut parts: Vec<String> = Vec::new();
    match detail {
        Detail::Full => {}
        Detail::Signatures => parts.push("docs left out".into()),
        Detail::Names => parts.push("signatures and docs left out".into()),
        Detail::TopNames => parts.push("members, signatures and docs left out".into()),
    }
    if let Some(cut) = cut {
        if cut.kept_entries < cut.total_entries {
            let unit = noun(cut.total_entries, "entry", "entries");
            parts.push(format!(
                "{} of {} {unit} shown",
                cut.kept_entries, cut.total_entries
            ));
        } else if cut.kept_lines < cut.total_lines {
            let unit = noun(cut.total_lines, "line", "lines");
            parts.push(format!(
                "{} of {} {unit} shown",
                cut.kept_lines, cut.total_lines
            ));
        }
    }
    let mut sentences = Vec::new();
    if !parts.is_empty() {
        sentences.push(format!("Outline shortened: {}.", parts.join("; ")));
    }
    let shown_lines = cut.map_or(usize::MAX, |cut| cut.kept_lines);
    let examples: Vec<&str> = examples
        .iter()
        .filter(|(line, _)| *line < shown_lines)
        .map(|(_, range)| range.as_str())
        .collect();
    match examples.as_slice() {
        [first, second, ..] => sentences.push(format!(
            "Read lines with section: \"{first}\", or several with sections: [\"{first}\", \"{second}\"]."
        )),
        [only] => sentences.push(format!("Read lines with section: \"{only}\".")),
        [] => {}
    }
    if sentences.is_empty() {
        return String::new();
    }
    format!("\n\n> {}", sentences.join(" "))
}

/// The lines an outline entry names: `[n]` or `[start-end]`. `None` for
/// any other line, and for the open range of an import summary.
fn line_range(line: &str) -> Option<(u32, u32)> {
    let range = line.trim_start().strip_prefix('[')?.split_once(']')?.0;
    let (start, end) = range.split_once('-').unwrap_or((range, range));
    Some((start.parse().ok()?, end.parse().ok()?))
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
    use super::with_omission_note;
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
        let cut = super::shown(&view, |_| None, usize::MAX, Some(200));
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
        let cut = super::shown(&view, |_| None, usize::MAX, Some(120));
        assert!(!cut.contains("shortened: ."), "{cut}");
        assert!(cut.contains("[19] fn f19()"), "{cut}");
        assert!(cut.contains("20 of 21 lines shown"), "{cut}");
    }

    /// The closing call named the first ranges of the outline, so for a
    /// class that spans the file it named the whole file. It names entries
    /// without members.
    #[test]
    fn the_closing_call_names_entries_without_members() {
        let outline = "[1-]   imports: os\n[3-900]      class App\n  [5]          prop title\n  [8-40]       fn __init__\n  [42-60]      fn route\n[902-910]    fn main";
        let shown = super::shown(outline, |_| None, usize::MAX, None);
        assert!(
            shown.ends_with(
                "\n\n> Read lines with section: \"8-40\", or several with sections: [\"8-40\", \"42-60\"]."
            ),
            "{shown}"
        );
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
