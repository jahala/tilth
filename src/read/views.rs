//! The two views that reshape a whole code file: its signatures, and its
//! text without plain comments and debug logs. Each reads the file once
//! into its answer; `print` writes it.

use std::collections::HashSet;
use std::path::Path;

use super::answer::{Body, FileAnswer, Whole, answered};
use super::file::answer_file;
use super::open::open_file;
use super::outline::lists_entries;
use super::stream::invalid_utf8;
use crate::error::{Error, path_error};
use tilth_core::program::cache::OutlineCache;
use tilth_core::program::source::strip_bom;
use tilth_core::{FileType, LineRange, detect_file_type};

/// A code file's text and what it declares, for its signature view; its text
/// alone where that is nothing but imports.
pub(super) fn signature(path: &Path, cache: &OutlineCache) -> Result<FileAnswer, Error> {
    // The path says whether a file is code; its content only settles which
    // language a `.h` is. Any other file gets its default view, streamed.
    let FileType::Code(lang) = detect_file_type(path) else {
        return default_view(path, cache);
    };
    // An empty or a binary file, and a pipe, socket or device, show as a read
    // shows them.
    let Some((text, byte_len, lossy)) = read_text(path)? else {
        return default_view(path, cache);
    };
    let lang = tilth_core::program::lang::refine_lang(lang, path, &text);
    let line_count = u32::try_from(text.lines().count()).unwrap_or(u32::MAX);
    // Parse without the byte-order mark, so a line-1 import is still one,
    // but print the file's own lines: their hash anchors must match what
    // `tilth_write` reads from disk. Removing the mark keeps line numbers.
    let outline = cache.outline(path, strip_bom(&text), lang);
    let body = match outline.filter(|outline| lists_entries(outline)) {
        Some(outline) => Body::Signature { text, outline },
        None => Body::Unoutlined(Whole {
            text,
            anchors: true,
        }),
    };
    Ok(answered(path, byte_len, line_count, body).decoded(lossy))
}

/// A code file's text and the lines its stripped view leaves out; its text
/// alone where that is all of them.
pub(super) fn stripped(path: &Path, cache: &OutlineCache) -> Result<FileAnswer, Error> {
    // Any file that is not code gets its default view, streamed.
    let FileType::Code(lang) = detect_file_type(path) else {
        return default_view(path, cache);
    };
    // An empty or a binary file, and a pipe, socket or device, show as a read
    // shows them.
    let Some((mut text, byte_len, lossy)) = read_text(path)? else {
        return default_view(path, cache);
    };
    // A non-editable view, so it reads like search does: without the mark.
    text.drain(..text.len() - strip_bom(&text).len());
    let total_lines = u32::try_from(text.lines().count()).unwrap_or(u32::MAX);
    let whole = LineRange::one(1).joined(LineRange::one(total_lines));
    let lang = tilth_core::program::lang::refine_lang(lang, path, &text);
    let parsed = cache.parsed(path, &text, lang);
    let skip = parsed.map_or_else(HashSet::new, |parsed| {
        crate::strip::strip_noise(&parsed, path, whole)
    });
    let mut lines = (1..).zip(text.lines());
    let body = if lines.any(|(n, line)| !skip.contains(&n) && !line.trim().is_empty()) {
        Body::Stripped { text, skip }
    } else {
        let anchors = false;
        Body::Unoutlined(Whole { text, anchors })
    };
    Ok(answered(path, byte_len, total_lines, body).decoded(lossy))
}

/// The text of `path` by [`into_text`], its byte length and whether decoding
/// replaced any bytes, for a view that reshapes the whole file. `None` for a
/// file with no text to reshape: an empty or a binary file, or a pipe, socket
/// or device, which [`default_view`] shows. It opens and fails the way
/// [`answer_file`] does.
///
/// [`into_text`]: tilth_core::program::source::into_text
fn read_text(path: &Path) -> Result<Option<(String, u64, bool)>, Error> {
    let Some(mut file) = open_file(path)? else {
        return Ok(None);
    };
    let bytes = file.read_all().map_err(|e| path_error(path, e))?;
    let lossy = invalid_utf8(&bytes);
    Ok(tilth_core::program::source::into_text(bytes).map(|text| (text, file.len(), lossy)))
}

/// The default view of `path`, for the signature and stripped views of a
/// file they do not reshape: one that is not code, or has no text.
fn default_view(path: &Path, cache: &OutlineCache) -> Result<FileAnswer, Error> {
    answer_file(path, None, false, cache)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::View;
    use crate::read::tests::read_whole;

    /// A view as a read with no budget prints it.
    fn read_signature_file(path: &Path, cache: &OutlineCache) -> Result<String, Error> {
        read_whole(path, View::Signature, None, cache)
    }

    fn read_stripped_file(path: &Path, cache: &OutlineCache) -> Result<String, Error> {
        read_whole(path, View::Stripped, None, cache)
    }

    /// A pipe, socket or device shows as empty in the signature and stripped
    /// views too, and neither waits for a pipe's writer.
    #[cfg(unix)]
    #[test]
    fn signature_and_stripped_views_show_a_pipe_as_empty() {
        use tilth_core::program::test_readers::{make_pipe, unless_blocked_on};
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe.rs");
        make_pipe(&pipe);
        let null = std::path::Path::new("/dev/null");
        for path in [pipe.as_path(), null] {
            let views = unless_blocked_on(&pipe, || {
                let cache = OutlineCache::new();
                [
                    read_signature_file(path, &cache),
                    read_stripped_file(path, &cache),
                ]
                .map(Result::unwrap)
            })
            .expect("a view blocked on the pipe");
            for view in views {
                assert_eq!(view, super::super::print::empty_view(path));
            }
        }
    }

    /// A file that is not code gets its default view in the signature and
    /// stripped views, one that is not UTF-8 included.
    #[test]
    fn signature_and_stripped_views_of_a_non_code_file() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("app.log");
        let mut text = String::new();
        for i in 0..2_000 {
            writeln!(text, "2026-11-11T12:00:00 line {i}").unwrap();
        }
        std::fs::write(&log, &text).unwrap();
        let cache = OutlineCache::new();
        let default = read_whole(&log, View::Auto { anchors: false }, None, &cache).unwrap();
        assert!(default.contains("[outline]"), "{default}");
        assert_eq!(read_signature_file(&log, &cache).unwrap(), default);
        assert_eq!(read_stripped_file(&log, &cache).unwrap(), default);

        let bad = dir.path().join("bad.log");
        std::fs::write(&bad, b"ok\n\xff\n").unwrap();
        let default = read_whole(&bad, View::Auto { anchors: false }, None, &cache).unwrap();
        assert!(default.ends_with("ok\n\u{fffd}\n"), "{default}");
        assert_eq!(read_signature_file(&bad, &cache).unwrap(), default);
        assert_eq!(read_stripped_file(&bad, &cache).unwrap(), default);
    }

    /// An empty file shows as empty in the signature and stripped views, and
    /// one the stripped view would leave nothing of shows its text.
    #[test]
    fn signature_and_stripped_views_of_a_file_with_nothing_to_show() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("till.rs");
        let cache = OutlineCache::new();
        std::fs::write(&path, "").unwrap();
        let empty = super::super::print::empty_view(&path);
        assert_eq!(read_signature_file(&path, &cache).unwrap(), empty);
        assert_eq!(read_stripped_file(&path, &cache).unwrap(), empty);

        std::fs::write(&path, "// open\n\n// shut\n").unwrap();
        let stripped = read_stripped_file(&path, &cache).unwrap();
        assert!(stripped.contains("[full]\n\n// open"), "{stripped}");
    }

    /// The signature and stripped views read a code file that is not UTF-8
    /// from its lossy text, as search and the default read do, and show a
    /// binary one as the default read does.
    #[test]
    fn signature_and_stripped_views_of_a_code_file_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        let latin1 = dir.path().join("latin1.rs");
        std::fs::write(&latin1, b"// caf\xe9\nfn alpha() {}\n").unwrap();
        let signature = read_signature_file(&latin1, &cache).unwrap();
        assert!(signature.ends_with("2  fn alpha() {}"), "{signature}");
        let stripped = read_stripped_file(&latin1, &cache).unwrap();
        assert!(stripped.ends_with("2  fn alpha() {}"), "{stripped}");

        let binary = dir.path().join("blob.rs");
        std::fs::write(&binary, b"fn alpha() {}\n\0\n").unwrap();
        let default = read_whole(&binary, View::Auto { anchors: false }, None, &cache).unwrap();
        assert!(default.contains("(binary, "), "{default}");
        assert_eq!(read_signature_file(&binary, &cache).unwrap(), default);
        assert_eq!(read_stripped_file(&binary, &cache).unwrap(), default);
    }
}
