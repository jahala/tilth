pub mod code;
pub mod data;
pub mod fallback;
pub mod markdown;
pub mod tabular;

use std::path::Path;
use std::sync::Arc;

use tilth_core::{DataFormat, FileType, Lang, LineRange, OutlineKind, Parsed};

use code::Detail;

use crate::fit::fits;
use crate::format::{noun, span, unread_sides_note};
use crate::read::ends::{Ends, Shape};
use crate::read::fit;

const OUTLINE_CAP: usize = 100; // max outline lines for huge files

pub(crate) fn max_lines(capped: bool) -> usize {
    if capped { OUTLINE_CAP } else { usize::MAX }
}

/// The outline of `content`, the file at `path`, by its file type, listing at
/// most `max_lines` entries at full detail. A data file's has a bound of its
/// own (see [`data::Rows::of`]). A code file without a tree, and a data file
/// without entries, show as a file of unknown type does.
pub fn generate(path: &Path, file_type: FileType, content: &str, max_lines: usize) -> String {
    let text = match View::of(path, file_type) {
        View::Code(lang) => match Parsed::new(content.to_owned(), lang) {
            Some(parsed) => {
                let outline = tilth_core::Outline::of(&parsed, path);
                let rows = code::Rows::new(&outline, max_lines).full;
                return rows + &unread_note(&outline);
            }
            None => EndsView::Other.outline_of_text(content),
        },
        View::Markdown => markdown::outline(content, max_lines),
        View::Data(format) => {
            return data::Rows::of(content, format).map_or_else(
                || EndsView::Other.outline_of_text(content),
                |rows| rows.full,
            );
        }
        View::Lines => content
            .lines()
            .take(max_lines)
            .collect::<Vec<_>>()
            .join("\n"),
        View::Ends(view) => view.outline_of_text(content),
    };
    with_omission_note(text, max_lines)
}

/// The quoted line that says which sides of merge conflicts `outline` leaves
/// out although they hold more of what it lists. Empty when there are none.
pub(super) fn unread_note(outline: &tilth_core::Outline) -> String {
    let places = outline
        .unread_sides
        .iter()
        .map(|&side| format!("{} {}", noun(side.count(), "line", "lines"), span(side)));
    unread_sides_note(places, "more entries")
        .map_or_else(String::new, |note| format!("\n\n> {note}"))
}

/// Whether `outline` lists anything of its file but its imports, without
/// which it is no view of the file.
pub(super) fn lists_entries(outline: &tilth_core::Outline) -> bool {
    let mut entries = outline.entries.iter();
    !outline.tests.is_empty() || entries.any(|entry| entry.kind != OutlineKind::Import)
}

/// What [`generate`] makes a file type's outline from: the whole text, or
/// only its first and last lines. The one mapping from file type to view,
/// so a text in memory and a file streamed from disk get the same view.
pub(crate) enum View {
    Code(Lang),
    Markdown,
    Data(DataFormat),
    /// A list of settings, a line each: XML, INI and `.env` files.
    Lines,
    Ends(EndsView),
}

impl View {
    pub(crate) fn of(path: &Path, file_type: FileType) -> Self {
        match file_type {
            FileType::Code(lang) => Self::Code(lang),
            FileType::Markdown => Self::Markdown,
            FileType::StructuredData => DataFormat::of(path).map_or(Self::Lines, Self::Data),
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

/// A file's outline as a read holds it, to show at any budget.
pub enum FileOutline {
    /// What a code file declares, shown as rows, at most `max_lines` of them.
    Code {
        outline: Arc<tilth_core::Outline>,
        max_lines: usize,
    },
    /// What a data file holds, shown as rows.
    Data(data::Rows),
    /// Any other outline, shared with the cache where it came from there.
    Text(Arc<str>),
}

impl FileOutline {
    /// The outline of `text`, the file at `path`: a code file's from `code`,
    /// what it declares, and any other's as `written`, each of at most
    /// `max_lines` entries, or a data file's rows. `None` where it would show
    /// nothing of the file: a code file without a tree or with imports alone,
    /// and any other whose outline is empty.
    pub(crate) fn of(
        path: &Path,
        file_type: FileType,
        text: &str,
        max_lines: usize,
        code: Option<Arc<tilth_core::Outline>>,
        written: impl FnOnce() -> Arc<str>,
    ) -> Option<Self> {
        if let FileType::Code(_) = file_type {
            let outline = code.filter(|outline| lists_entries(outline))?;
            return Some(Self::Code { outline, max_lines });
        }
        if let View::Data(format) = View::of(path, file_type) {
            return data::Rows::of(text, format).map(Self::Data);
        }
        let text = written();
        (!text.trim().is_empty()).then_some(Self::Text(text))
    }

    /// The first and last lines of `content`, for a file that must show as
    /// an outline and has none.
    pub(crate) fn ends_of(content: &str) -> Self {
        Self::Text(EndsView::Other.outline_of_text(content).into())
    }

    /// See [`unread_note`].
    pub(super) fn unread_note(&self) -> String {
        match self {
            Self::Code { outline, .. } => unread_note(outline),
            Self::Data(rows) => rows.unread_note(),
            Self::Text(_) => String::new(),
        }
    }

    /// The outline as [`shown`] takes it.
    pub fn view(&self) -> Outline<'_> {
        match self {
            Self::Code { outline, max_lines } => {
                Outline::Code(code::Rows::new(outline, *max_lines))
            }
            Self::Data(rows) => Outline::Data(rows),
            Self::Text(text) => Outline::Text(text),
        }
    }
}

/// A file's outline, for a read to show.
pub enum Outline<'a> {
    /// A code file's rows, which show at any [`Detail`].
    Code(code::Rows<'a>),
    /// A data file's rows, which show from the top down.
    Data(&'a data::Rows),
    /// Any other outline.
    Text(&'a str),
}

impl Outline<'_> {
    /// The outline at full detail.
    pub fn text(&self) -> &str {
        match self {
            Self::Code(rows) => &rows.full,
            Self::Data(rows) => &rows.full,
            Self::Text(text) => text,
        }
    }
}

/// The most an outline may cost, in percent of its file's bytes. A dial: on
/// the fixture repositories, 15 keeps most signatures and every name.
const SHARE_PERCENT: u64 = 15;

/// `outline`, of a file of `byte_len` bytes, under `head`, as a read shows
/// it in `budget` tokens. A code outline keeps the most [`Detail`] that fits
/// in [`SHARE_PERCENT`] of the file and in `budget`, down to names, which
/// `budget` cuts by whole entries from the end. A data outline keeps as many
/// rows as fit both, from the top level down. Any other outline is cut by
/// whole lines. A closing line says what was left out and how to read lines;
/// it and `head` print under any budget.
pub fn shown(head: &str, outline: &Outline, byte_len: u64, budget: u64) -> String {
    let rows = match outline {
        Outline::Code(rows) => rows,
        Outline::Data(rows) => return rows.shown(head, budget),
        Outline::Text(text) => {
            let whole = format!("{head}\n\n{text}");
            if fits(&whole, budget) {
                return whole;
            }
            let lines: Vec<&str> = text.lines().collect();
            let total = lines.len();
            let unit = noun(total, "line", "lines");
            return fit::rows(head, &lines, budget, |kept| {
                closing_line(&[format!("{kept} of {total} {unit} shown")], &[])
            });
        }
    };
    let total = rows.list.len();
    let closing = |detail, kept| {
        let mut left_out = match detail {
            Detail::Full => vec![],
            Detail::Signatures => vec!["docs left out".to_string()],
            Detail::Names => vec!["signatures and docs left out".to_string()],
        };
        let unit = noun(total, "entry", "entries");
        let of = if rows.capped { "the first " } else { "" };
        if kept < total {
            left_out.push(format!("{kept} of {of}{total} {unit} shown"));
        } else if rows.capped {
            left_out.push(format!("{of}{total} {unit} shown"));
        }
        // A cut outline names one range: a second would cost it an entry.
        let ranges: Vec<LineRange> = rows
            .examples
            .iter()
            .filter(|&&(row, _)| row < kept)
            .take(if kept < total { 1 } else { 2 })
            .map(|&(_, range)| range)
            .collect();
        closing_line(&left_out, &ranges)
    };
    let share = byte_len.saturating_mul(SHARE_PERCENT) / 100;
    let whole = |detail, body: &str| {
        let view = format!("{head}\n\n{body}{}", closing(detail, total));
        (body.len() as u64 <= share && fits(&view, budget)).then_some(view)
    };
    if let Some(view) = whole(Detail::Full, &rows.full)
        .or_else(|| whole(Detail::Signatures, &rows.render(Detail::Signatures)))
    {
        return view;
    }
    let names: Vec<String> = rows.lines(Detail::Names).collect();
    // Suites and cases have no signature or doc to leave out.
    let detail = if names.join("\n") == rows.full {
        Detail::Full
    } else {
        Detail::Names
    };
    fit::rows(head, &names, budget, |kept| closing(detail, kept))
}

/// The line that closes an outline: what it `left_out`, then how to read
/// lines, naming `ranges`. Empty when both are empty.
fn closing_line(left_out: &[String], ranges: &[LineRange]) -> String {
    let read = match ranges {
        [] if left_out.is_empty() => return String::new(),
        [] => "Read lines with section, or search a name.".to_string(),
        [one] => format!("Read lines with section: \"{}\".", span(*one)),
        [one, next, ..] => format!(
            "Read lines with section: \"{0}\", or several with sections: [\"{0}\", \"{1}\"].",
            span(*one),
            span(*next)
        ),
    };
    if left_out.is_empty() {
        return format!("\n\n> {read}");
    }
    format!("\n\n> Outline shortened: {}. {read}", left_out.join("; "))
}

/// `outline` with a note when it reached `max_lines`, so that it likely
/// left entries out. Every outline this is for shows one entry a line, so
/// its line count is its entry count; a code outline says it in its
/// closing line instead.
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
    use super::{Outline, code, shown, with_omission_note};
    use std::fmt::Write as _;
    use std::path::Path;
    use tilth_core::{Lang, LineRange};

    /// What `src`, the text of a file named `name`, declares.
    fn declared(name: &str, src: &str, lang: Lang) -> tilth_core::Outline {
        let parsed = tilth_core::Parsed::new(src.to_owned(), lang).unwrap();
        tilth_core::Outline::of(&parsed, Path::new(name))
    }

    /// A head-and-tail view, a log or a key list has no `[n]` entries, so
    /// the closing line said what was left out with nothing after it. It
    /// counts lines for such a view.
    #[test]
    fn a_cut_view_without_entries_counts_its_lines() {
        let view = (0..400).fold(String::new(), |mut s, i| {
            let _ = writeln!(s, "log line {i} with some text in it");
            s
        });
        let cut = shown("# app.log", &Outline::Text(&view), 0, 200);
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
    fn a_cut_that_keeps_every_entry_counts_the_lines_it_cut() {
        let mut view = (0..20).fold(String::new(), |mut s, i| {
            let _ = writeln!(s, "[{i}] fn f{i}()");
            s
        });
        view.push_str(&"> a closing note that is not an entry. ".repeat(20));
        let cut = shown("# a.rs", &Outline::Text(&view), 0, 120);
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
        let declared = declared("app.py", src, Lang::Python);
        let rows = code::Rows::new(&declared, usize::MAX);
        let ranges = rows.examples.iter().map(|&(_, range)| Some(range));
        let expected = [LineRange::new(4, 5), LineRange::new(7, 8)];
        assert_eq!(Vec::from_iter(ranges), expected);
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

    /// A Rust file of `n` one-line functions.
    fn functions(n: usize) -> String {
        (0..n).fold(String::new(), |mut s, i| {
            let _ = writeln!(s, "pub fn func_{i}() {{}}");
            s
        })
    }

    /// An outline is capped when its rows stop at the cap with entries left
    /// over, and only then.
    #[test]
    fn an_outline_is_capped_only_when_entries_are_left_over() {
        let capped =
            |n| code::Rows::new(&declared("lib.rs", &functions(n), Lang::Rust), 100).capped;
        assert!(capped(150));
        assert!(!capped(100));
        assert!(!capped(5));
    }

    /// A capped code outline says so in its one closing line.
    #[test]
    fn a_capped_code_outline_says_so_in_its_closing_line() {
        let src = functions(150);
        let outline = super::FileOutline::Code {
            outline: std::sync::Arc::new(declared("fake.rs", &src, Lang::Rust)),
            max_lines: super::OUTLINE_CAP,
        };
        let view = shown("# fake.rs", &outline.view(), src.len() as u64, u64::MAX);
        let closing: Vec<&str> = view.lines().filter(|line| line.starts_with('>')).collect();
        assert_eq!(
            closing,
            [
                "> Outline shortened: signatures and docs left out; the first 100 entries shown. \
              Read lines with section, or search a name."
            ],
            "{view}"
        );
    }
}
