//! How a search shows a line of a file: whole up to [`LINE_WIDTH`]
//! characters, and a longer line as a window of that width around its first
//! hit, or as its start when it holds none. A minified bundle, generated
//! code or a data file can hold a line of many thousand characters, and a
//! reader pays for every one of them while needing only the text near the
//! match. Every place a search, a caller search or grok prints a file's line
//! goes through [`line`].

use std::fmt;
use std::ops::Range;

use grep_matcher::Matcher;
use grep_regex::RegexMatcher;
use unicode_segmentation::GraphemeCursor;

use crate::format::noun;

/// The longest line a search shows whole, in characters, and the width of
/// the window it shows of a longer one.
pub(crate) const LINE_WIDTH: usize = 400;

/// How a search shows one line of a file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Shown<'a> {
    /// The line, within the width.
    Whole(&'a str),
    /// A window of a longer line.
    Cut(Cut<'a>),
}

/// A window of a line longer than the width.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Cut<'a> {
    line: &'a str,
    /// The bytes of `line` shown, on grapheme boundaries.
    span: Range<usize>,
    /// The line's length in characters.
    chars: usize,
    /// The hits on the line after the one the window shows.
    more_hits: usize,
    /// The file's line goes on past `line`, so both counts are lower bounds.
    goes_on: bool,
}

impl Cut<'_> {
    /// The text the window shows.
    pub(crate) fn text(&self) -> &str {
        &self.line[self.span.clone()]
    }
}

impl Shown<'_> {
    /// The same window, of a line that goes on in the file past the text
    /// shown here when `goes_on`.
    pub(crate) fn of_line_that_goes_on(mut self, goes_on: bool) -> Self {
        if let Self::Cut(cut) = &mut self {
            cut.goes_on = goes_on;
        }
        self
    }
}

/// Show `text`, a line of a file, whose hits are what `hits` matches: the
/// query of a search, the name of a call. A line with no hit to look for,
/// such as a line of a definition's body, passes `None`.
pub(crate) fn line<'a>(text: &'a str, hits: Option<&RegexMatcher>) -> Shown<'a> {
    window(text, hits, LINE_WIDTH)
}

fn window<'a>(line: &'a str, hits: Option<&RegexMatcher>, width: usize) -> Shown<'a> {
    // A character takes at least one byte, so a line this short in bytes is
    // short in characters too, and most lines are decided without a count.
    if line.len() <= width {
        return Shown::Whole(line);
    }
    let chars = line.chars().count();
    if chars <= width {
        return Shown::Whole(line);
    }
    let (first, count) = hits.map_or((None, 0), |hits| find_hits(line, hits));
    let span = first.map_or_else(
        || 0..byte_at(line, width),
        |hit| around(line, hit, chars, width),
    );
    Shown::Cut(Cut {
        line,
        span: floor_grapheme(line, span.start)..ceil_grapheme(line, span.end),
        chars,
        more_hits: count.saturating_sub(1),
        goes_on: false,
    })
}

/// The first hit on `line` and the number of hits, a hit's bounds moved out
/// to the characters it touches.
fn find_hits(line: &str, hits: &RegexMatcher) -> (Option<Range<usize>>, usize) {
    let mut first = None;
    let mut count = 0;
    // The matcher's error type has no values, so the search cannot fail.
    let _ = hits.find_iter(line.as_bytes(), |m| {
        if first.is_none() {
            first = Some(line.floor_char_boundary(m.start())..line.ceil_char_boundary(m.end()));
        }
        count += 1;
        true
    });
    (first, count)
}

/// The bytes of a `width`-character window of `line` (`chars` characters
/// long) that holds `hit`, or the hit's first `width` characters when it is
/// wider. The room left goes half before the hit and half after it, and the
/// half a line's end cannot use goes to the other side.
fn around(line: &str, hit: Range<usize>, chars: usize, width: usize) -> Range<usize> {
    let hit_start = line[..hit.start].chars().count();
    let hit_len = line[hit].chars().count();
    let (start, end) = if hit_len >= width {
        (hit_start, hit_start + width)
    } else {
        let end = (hit_start.saturating_sub((width - hit_len) / 2) + width).min(chars);
        (end - width, end)
    };
    byte_at(line, start)..byte_at(line, end)
}

/// The byte offset of the character at index `index` of `line`, or its
/// length when the line is shorter.
fn byte_at(line: &str, index: usize) -> usize {
    line.char_indices()
        .nth(index)
        .map_or(line.len(), |(at, _)| at)
}

/// The grapheme boundary at or before byte `at`, which is a character
/// boundary. The cursor sees the whole line, so it never asks for more
/// context and its errors cannot occur; `at` stands for one if they did.
fn floor_grapheme(line: &str, at: usize) -> usize {
    let mut cursor = GraphemeCursor::new(at, line.len(), true);
    match cursor.is_boundary(line, 0) {
        Ok(false) => cursor.prev_boundary(line, 0).ok().flatten().unwrap_or(at),
        _ => at,
    }
}

/// The grapheme boundary at or after byte `at`, as [`floor_grapheme`].
fn ceil_grapheme(line: &str, at: usize) -> usize {
    let mut cursor = GraphemeCursor::new(at, line.len(), true);
    match cursor.is_boundary(line, 0) {
        Ok(false) => cursor.next_boundary(line, 0).ok().flatten().unwrap_or(at),
        _ => at,
    }
}

/// A cut line reads `…` where text is left out, then the line's length:
/// `…xxx needle xxx… [6011 chars, 2 more matches]`. Of a line read only in
/// part it says "at least" before each count.
impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cut = match self {
            Shown::Whole(line) => return f.write_str(line),
            Shown::Cut(cut) => cut,
        };
        if cut.span.start > 0 {
            f.write_str("…")?;
        }
        f.write_str(cut.text())?;
        if cut.span.end < cut.line.len() {
            f.write_str("…")?;
        }
        let at_least = if cut.goes_on { "at least " } else { "" };
        write!(f, " [{at_least}{} chars", cut.chars)?;
        if cut.more_hits > 0 {
            let more = cut.more_hits;
            write!(
                f,
                ", {at_least}{more} more {}",
                noun(more, "match", "matches")
            )?;
        }
        f.write_str("]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn literal(text: &str) -> RegexMatcher {
        RegexMatcher::new(&regex_syntax::escape(text)).unwrap()
    }

    fn cut(shown: Shown<'_>) -> Cut<'_> {
        match shown {
            Shown::Cut(cut) => cut,
            Shown::Whole(line) => panic!("expected a cut, got the whole line {line:?}"),
        }
    }

    #[test]
    fn a_line_within_the_width_is_whole() {
        let hits = literal("needle");
        let at_width = format!("needle {}", "x".repeat(LINE_WIDTH - 7));
        assert_eq!(line(&at_width, Some(&hits)), Shown::Whole(&at_width));
        assert_eq!(line(&at_width, Some(&hits)).to_string(), at_width);
        // Wider in bytes than the width, within it in characters.
        let wide_bytes = "é".repeat(LINE_WIDTH);
        assert_eq!(line(&wide_bytes, None), Shown::Whole(&wide_bytes));
    }

    #[test]
    fn a_hit_in_the_middle_of_a_long_line_is_centred_in_the_window() {
        let x = "x".repeat(3000);
        let text = format!("{x} needle {x}");
        let hits = literal("needle");
        let shown = cut(window(&text, Some(&hits), 100));
        assert_eq!(shown.chars, 6008);
        assert_eq!(shown.more_hits, 0);
        assert_eq!(shown.text().chars().count(), 100);
        assert_eq!(shown.text(), format!("{} needle {}", &x[..46], &x[..46]));
        assert_eq!(
            window(&text, Some(&hits), 100).to_string(),
            format!("…{}… [6008 chars]", shown.text())
        );
    }

    #[test]
    fn the_room_a_line_end_cannot_use_goes_to_the_other_side() {
        let x = "x".repeat(500);
        let hits = literal("needle");
        let early = format!("ab needle {x}");
        assert_eq!(
            cut(window(&early, Some(&hits), 20)).text(),
            "ab needle xxxxxxxxxx"
        );
        assert_eq!(
            window(&early, Some(&hits), 20).to_string(),
            "ab needle xxxxxxxxxx… [510 chars]"
        );
        let late = format!("{x} needle ab");
        assert_eq!(
            cut(window(&late, Some(&hits), 20)).text(),
            "xxxxxxxxxx needle ab"
        );
        assert_eq!(
            window(&late, Some(&hits), 20).to_string(),
            "…xxxxxxxxxx needle ab [510 chars]"
        );
    }

    #[test]
    fn a_line_with_no_hit_shows_its_start() {
        let text = format!("start {}", "x".repeat(500));
        let shown = cut(window(&text, Some(&literal("needle")), 20));
        assert_eq!(shown.text(), "start xxxxxxxxxxxxxx");
        assert_eq!(cut(window(&text, None, 20)), shown);
        assert_eq!(
            window(&text, None, 20).to_string(),
            "start xxxxxxxxxxxxxx… [506 chars]"
        );
    }

    #[test]
    fn the_window_shows_the_first_hit_and_counts_the_others() {
        let x = "x".repeat(300);
        let text = format!("{x}needle{x}needle{x}needle");
        let shown = cut(window(&text, Some(&literal("needle")), 20));
        assert_eq!(shown.text(), "xxxxxxxneedlexxxxxxx");
        assert_eq!(shown.more_hits, 2);
        assert!(
            window(&text, Some(&literal("needle")), 20)
                .to_string()
                .ends_with(" [918 chars, 2 more matches]")
        );
    }

    #[test]
    fn a_hit_wider_than_the_window_shows_its_start() {
        let text = format!("{}{}", "a".repeat(100), "b".repeat(100));
        let hits = RegexMatcher::new("b+").unwrap();
        assert_eq!(cut(window(&text, Some(&hits), 20)).text(), "b".repeat(20));
    }

    #[test]
    fn a_regex_hit_places_the_window() {
        let text = format!("{} fn handle_42() {}", "x".repeat(300), "y".repeat(300));
        let hits = RegexMatcher::new(r"handle_\d+").unwrap();
        assert_eq!(
            cut(window(&text, Some(&hits), 21)).text(),
            "xx fn handle_42() yyy"
        );
    }

    #[test]
    fn a_multibyte_line_is_cut_on_character_boundaries() {
        let text = format!("{}needle{}", "é".repeat(300), "日".repeat(300));
        let shown = cut(window(&text, Some(&literal("needle")), 20));
        assert_eq!(
            shown.text(),
            format!("{}needle{}", "é".repeat(7), "日".repeat(7))
        );
        assert_eq!(shown.chars, 606);
    }

    #[test]
    fn a_cut_never_splits_a_grapheme() {
        // `e` + combining acute accent: two characters, one grapheme.
        let grapheme = "e\u{301}";
        let text = format!("{}needle{}", grapheme.repeat(200), grapheme.repeat(200));
        // 7 characters a side lands inside a grapheme on each edge; the
        // window widens to keep each whole.
        let shown = cut(window(&text, Some(&literal("needle")), 20));
        assert_eq!(
            shown.text(),
            format!("{}needle{}", grapheme.repeat(4), grapheme.repeat(4))
        );
    }
}
