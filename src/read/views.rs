//! The two views that reshape a whole code file: its signatures, and its
//! text without plain comments and debug logs.

use std::fmt::Write as _;
use std::path::Path;

use crate::format::noun;
use crate::types::ViewMode;
use tilth_core::cache::OutlineCache;
use tilth_core::error::TilthError;
use tilth_core::lang::detect_file_type;
use tilth_core::types::{FileType, OutlineEntry, OutlineKind};

pub(super) fn read_signature_file(path: &Path, cache: &OutlineCache) -> Result<String, TilthError> {
    // The path says whether a file is code; its content only settles which
    // language a `.h` is. Any other file gets its default view, streamed.
    let FileType::Code(lang) = detect_file_type(path) else {
        return super::default_view(path, cache);
    };
    // A binary file, and a pipe, socket or device, show as a read shows them.
    let Some((content, byte_len)) = super::read_text(path)? else {
        return super::default_view(path, cache);
    };
    let lang = tilth_core::lang::refine_lang(lang, path, &content);
    let line_count = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);

    // Build the signature header only on the code path — the non-code fallback
    // above returns the normal read and never uses it.
    let header = crate::format::file_header(path, byte_len, line_count, ViewMode::Signature);
    // Parse without the byte-order mark, so a line-1 import is still one,
    // but print the file's own lines: their hash anchors must match what
    // `tilth_write` reads from disk. Removing the mark keeps line numbers.
    let outline = cache.outline(path, tilth_core::source::strip_bom(&content), lang);
    let entries = outline.as_ref().map_or(&[][..], |outline| &outline.entries);
    let lines: Vec<&str> = content.lines().collect();
    let mut body = String::new();
    render_signature_entries(entries, &lines, &mut body);
    if body.is_empty() {
        body = crate::format::hashlines(&content, 1);
    }
    Ok(format!("{header}\n\n{}", body.trim_end()))
}

fn render_signature_entries(entries: &[OutlineEntry], lines: &[&str], out: &mut String) {
    let mut previous_start = None;
    for entry in entries {
        // The specifiers of one export clause are entries on the same line;
        // the line prints once.
        if previous_start == Some(entry.start_line) && entry.kind == OutlineKind::Export {
            continue;
        }
        previous_start = Some(entry.start_line);
        let idx = entry.start_line.saturating_sub(1) as usize;
        if let Some(line) = lines.get(idx) {
            let hash = crate::format::line_hash(line.as_bytes());
            let _ = writeln!(out, "{}:{hash:03x}|{line}", entry.start_line);
        }
        render_signature_entries(&entry.children, lines, out);
    }
}

pub(super) fn read_stripped_file(path: &Path, cache: &OutlineCache) -> Result<String, TilthError> {
    // Any file that is not code gets its default view, streamed.
    if !matches!(detect_file_type(path), FileType::Code(_)) {
        return super::default_view(path, cache);
    }
    // A binary file, and a pipe, socket or device, show as a read shows them.
    let Some((raw, byte_len)) = super::read_text(path)? else {
        return super::default_view(path, cache);
    };
    // A non-editable view, so it reads like search does: without the mark.
    let content = tilth_core::source::strip_bom(&raw);
    let total_lines = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);

    let skip_lines = crate::search::strip::strip_noise(content, path, Some((1, total_lines)));
    let width = total_lines.max(1).to_string().len();
    let mut body = String::with_capacity(content.len());
    let mut kept: u32 = 0;
    for (i, line) in content.lines().enumerate() {
        let line_num = u32::try_from(i + 1).unwrap_or(u32::MAX);
        if skip_lines.contains(&line_num) {
            continue;
        }
        let _ = writeln!(body, "{line_num:>width$}  {line}");
        kept += 1;
    }

    let stripped = total_lines.saturating_sub(kept);
    let header = crate::format::file_header(path, byte_len, total_lines, ViewMode::Stripped);
    let note = format!(
        "// stripped {stripped} of {total_lines} {} (plain comments, debug logs, blank collapse) — non-editable view",
        noun(total_lines, "line", "lines")
    );
    Ok(format!("{header}\n{note}\n\n{}", body.trim_end()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pipe, socket or device shows as empty in the signature and stripped
    /// views too. Both used to open the path with a blocking read, which
    /// hung on a pipe that has no writer.
    #[cfg(unix)]
    #[test]
    fn signature_and_stripped_views_show_a_pipe_as_empty() {
        use tilth_core::test_readers::{make_pipe, unless_blocked_on};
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
                assert_eq!(view, crate::read::empty_view(path));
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
        let default = crate::read::read_file(&log, None, None, &cache, false, None).unwrap();
        assert!(default.contains("[outline]"), "{default}");
        assert_eq!(read_signature_file(&log, &cache).unwrap(), default);
        assert_eq!(read_stripped_file(&log, &cache).unwrap(), default);

        let bad = dir.path().join("bad.log");
        std::fs::write(&bad, b"ok\n\xff\n").unwrap();
        let default = crate::read::read_file(&bad, None, None, &cache, false, None).unwrap();
        assert!(default.ends_with("ok\n\u{fffd}\n"), "{default}");
        assert_eq!(read_signature_file(&bad, &cache).unwrap(), default);
        assert_eq!(read_stripped_file(&bad, &cache).unwrap(), default);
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
        assert!(signature.ends_with("|fn alpha() {}"), "{signature}");
        let stripped = read_stripped_file(&latin1, &cache).unwrap();
        assert!(stripped.ends_with("2  fn alpha() {}"), "{stripped}");

        let binary = dir.path().join("blob.rs");
        std::fs::write(&binary, b"fn alpha() {}\n\0\n").unwrap();
        let default = crate::read::read_file(&binary, None, None, &cache, false, None).unwrap();
        assert!(default.contains("(binary, "), "{default}");
        assert_eq!(read_signature_file(&binary, &cache).unwrap(), default);
        assert_eq!(read_stripped_file(&binary, &cache).unwrap(), default);
    }
}
