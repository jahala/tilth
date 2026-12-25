//! Anchors: a line of a file by its number and a short hash of its text, as
//! `tilth_read` shows it in edit mode (`42:a3f|let x = 1;`) and `tilth_write`
//! takes it back, to refuse an edit of a line that has changed since.

use std::fmt::{self, Display, Write};

/// A line as the caller of an edit saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    /// Its number, from 1.
    pub line: usize,
    pub hash: LineHash,
}

impl Anchor {
    /// The anchor of the line `text`, number `line`, given without its line
    /// break.
    pub fn of(line: usize, text: &str) -> Self {
        Self {
            line,
            hash: LineHash::of(text),
        }
    }

    /// Reads what `Display` writes, `42:a3f`. `None` for any other text, and
    /// for a line 0, which no file has.
    pub fn parse(sent: &str) -> Option<Self> {
        let (line, hash) = sent.split_once(':')?;
        let line = line.trim().parse().ok().filter(|&line| line > 0)?;
        let hash = u16::from_str_radix(hash.trim(), 16).ok().map(LineHash)?;
        Some(Self { line, hash })
    }
}

impl Display for Anchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.hash)
    }
}

/// The hash of a line's text: 12 bits, written as three hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineHash(u16);

impl LineHash {
    /// FNV-1a over the bytes of `text`, cut to its low 12 bits.
    pub fn of(text: &str) -> Self {
        let mut hash: u32 = 0x811c_9dc5;
        for byte in text.bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        Self((hash & 0xFFF) as u16)
    }
}

impl Display for LineHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:03x}", self.0)
    }
}

/// `lines`, the first of them number `start`, each under its anchor and
/// ended by a line break. They come split, as `str::lines` would drop an
/// empty last one.
pub fn anchored<'a>(lines: impl IntoIterator<Item = &'a str>, start: usize) -> String {
    let mut out = String::new();
    for (line, text) in (start..).zip(lines) {
        let _ = writeln!(out, "{}|{text}", Anchor::of(line, text));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hash is part of what a caller holds between two calls, so its
    /// value never changes.
    #[test]
    fn an_anchor_reads_back_as_it_was_written() {
        for (text, shown) in [("", "7:dc5"), ("a", "7:92c"), ("fn main() {}", "7:f0f")] {
            let anchor = Anchor::of(7, text);
            assert_eq!(anchor.to_string(), shown, "{text:?}");
            assert_eq!(Anchor::parse(shown), Some(anchor), "{text:?}");
        }
    }

    #[test]
    fn a_text_that_is_no_anchor_is_refused() {
        for sent in [
            "", "42", "42:", ":a3f", "0:a3f", "x:a3f", "42:xyz", "-1:a3f",
        ] {
            assert_eq!(Anchor::parse(sent), None, "{sent:?}");
        }
    }

    #[test]
    fn an_empty_last_line_keeps_its_anchor() {
        assert_eq!(anchored(["a", ""], 9), "9:92c|a\n10:dc5|\n");
    }
}
