//! The bytes of a file, taken in pieces: how many lines they hold, and whether
//! they are UTF-8.

use std::io::{self, Read};
use std::ops::ControlFlow;

use tilth_core::program::source::{STREAM_CHUNK, read_chunks};

/// Hand `head`, then the bytes `rest` yields, to `each` in order, until the
/// input ends or `each` breaks. This is the one streamed pass of the read
/// paths: `head` is what a caller already holds of the file, and the rest
/// streams through one buffer, so a pass that keeps only what it needs
/// never holds the file in memory. Returns whether the bytes seen were invalid UTF-8.
pub(super) fn stream(
    head: &[u8],
    rest: impl Read,
    mut each: impl FnMut(&[u8]) -> ControlFlow<()>,
) -> io::Result<bool> {
    let mut check = Utf8Check::default();
    let mut feed = |chunk: &[u8]| {
        check.feed(chunk);
        each(chunk)
    };
    if feed(head).is_continue() {
        let mut buf = vec![0u8; STREAM_CHUNK];
        read_chunks(rest, &mut buf, feed)?;
    }
    Ok(check.lossy())
}

/// Lines in `buf`, counted the way `wc -l` does, plus a final line that has
/// no newline. A newline ends a line, so a newline-terminated file has as
/// many lines as newlines. Counting newlines + 1 made every such file one
/// line longer than it is, and let a section past the last line succeed
/// with an empty body.
pub(super) fn count_lines(buf: &[u8]) -> u32 {
    let mut counter = LineCounter::default();
    counter.feed(buf);
    counter.lines()
}

/// [`count_lines`] over input that arrives in pieces: feed it the bytes in
/// order, then ask for [`lines`](Self::lines). One home for the rule, whether
/// the file is in memory or streamed.
#[derive(Default)]
pub(super) struct LineCounter {
    newlines: usize,
    last: Option<u8>,
}

impl LineCounter {
    pub(super) fn feed(&mut self, chunk: &[u8]) {
        self.feed_counted(chunk, memchr::memchr_iter(b'\n', chunk).count());
    }

    /// [`feed`](Self::feed) for a caller that has already counted the
    /// `newlines` in `piece`, so the piece is not scanned again.
    pub(super) fn feed_counted(&mut self, piece: &[u8], newlines: usize) {
        self.newlines += newlines;
        if let Some(&last) = piece.last() {
            self.last = Some(last);
        }
    }

    /// The line breaks fed so far.
    pub(super) fn newlines(&self) -> usize {
        self.newlines
    }

    pub(super) fn lines(&self) -> u32 {
        let unterminated = usize::from(self.last.is_some_and(|b| b != b'\n'));
        u32::try_from(self.newlines + unterminated).unwrap_or(u32::MAX)
    }
}

pub(super) fn invalid_utf8(bytes: &[u8]) -> bool {
    bytes
        .utf8_chunks()
        .next()
        .is_some_and(|part| !part.invalid().is_empty())
}

/// Hash edits require the entire file to be valid, even for a read of one line.
/// Keep only an unfinished character across chunks, never a whole line.
#[derive(Default)]
struct Utf8Check {
    pending: Vec<u8>,
    invalid: bool,
}

impl Utf8Check {
    fn feed(&mut self, mut bytes: &[u8]) {
        if self.invalid {
            return;
        }
        while !self.pending.is_empty() {
            let Some((&next, rest)) = bytes.split_first() else {
                return;
            };
            self.pending.push(next);
            bytes = rest;
            if !invalid_utf8(&self.pending) {
                self.pending.clear();
            } else if self.pending.len() == 4 {
                self.invalid = true;
                return;
            }
        }
        if let Some(part) = bytes.utf8_chunks().next() {
            if part.valid().len() + part.invalid().len() < bytes.len() {
                self.invalid = true;
            } else {
                self.pending.extend_from_slice(part.invalid());
            }
        }
    }

    fn lossy(&self) -> bool {
        self.invalid || !self.pending.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_utf8_across_chunk_boundaries() {
        for (bytes, lossy) in [
            ("aé茶🌱".as_bytes(), false),
            (&b"before\xf0\x9f\x8c"[..], true),
            (&b"a\x80after"[..], true),
            (&b"a\xe9\nafter"[..], true),
        ] {
            for size in 1..=bytes.len() {
                let mut check = Utf8Check::default();
                for chunk in bytes.chunks(size) {
                    check.feed(chunk);
                }
                assert_eq!(check.lossy(), lossy, "{bytes:?}, {size}");
            }
        }
    }
}
