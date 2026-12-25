#![no_main]
//! Fuzz the hash-anchored edit engine (`tilth_write` hash mode) through a
//! file it writes. For an edit of any lines of any text:
//!
//! - every line the edit does not replace keeps its bytes, ending included;
//! - the file begins with a byte-order mark after the edit when it had one
//!   before or its new first line, as the content or the file gives it,
//!   begins with one; and never when the edit leaves it empty, as deleting
//!   every line of a file with no final break does (see #538);
//! - the edit followed by its inverse, the replaced lines put back in place
//!   of the new ones, restores the file's bytes, and keeps a mark the edit
//!   brought in, as a hash edit never takes a mark out. That holds where the
//!   old lines can be sent back as content: the edit put at least one line in,
//!   every line break in the file is the same and one is left for the old
//!   lines to take (a file left one line with no break takes `\n`), no line
//!   ends in a lone `\r`, which a break after it would turn into `\r\n`,
//!   and the edit does not end a file with no final break in an empty line,
//!   which such a file cannot hold.

use std::fs;
use std::path::PathBuf;

use libfuzzer_sys::fuzz_target;
use tilth::__fuzz::edit_lines;

const BOM: char = '\u{feff}';

fuzz_target!(|input: (String, u16, u16, String)| {
    let (text, start, len, content) = input;
    let lines: Vec<(&str, &str)> = text.split_inclusive('\n').map(split).collect();
    let total = lines.len();
    if total == 0 {
        return;
    }
    let start = 1 + usize::from(start) % total;
    let end = start + usize::from(len) % (total - start + 1);
    let added = content.lines().count();
    let open_end = end == total && !text.ends_with('\n');

    let mut breaks = lines
        .iter()
        .map(|&(_, end)| end)
        .filter(|end| !end.is_empty());
    let one_break = breaks
        .next()
        .is_none_or(|first| breaks.all(|end| end == first));
    let ends_in_cr = |line: &str| line.ends_with('\r');
    let invertible = added > 0
        && one_break
        && !(start == 1 && added == 1 && open_end)
        && !lines.iter().any(|&(text, _)| ends_in_cr(text))
        && !content.lines().any(ends_in_cr)
        && !(open_end && content.lines().last() == Some(""));
    let undo = invertible.then(|| {
        lines[start - 1..end]
            .iter()
            .map(|&(text, _)| format!("{text}\n"))
            .collect::<String>()
    });

    let (edited, restored) = run(&text, start, end, &content, undo.as_deref())
        .unwrap_or_else(|e| panic!("lines {start}-{end} of {text:?} with {content:?}: {e}"));

    let whole = |lines: &[(&str, &str)]| -> String {
        lines.iter().flat_map(|&(text, end)| [text, end]).collect()
    };
    let mut before = whole(&lines[..start - 1]);
    let after = whole(&lines[end..]);
    // Deleting the last lines of a file with no final break leaves the line
    // above them last, and so without its break.
    if added == 0 && open_end {
        let text_len = split(&before).0.len();
        before.truncate(text_len);
    }
    assert!(
        edited
            .strip_prefix(&before)
            .is_some_and(|rest| rest.ends_with(&after)),
        "lines {start}-{end} of {text:?} with {content:?} touched another line: {edited:?}"
    );
    let marked = |text: &str| text.starts_with(BOM);
    // A first line the edit does not replace holds the file's own mark.
    let new_first = if start == 1 {
        content
            .lines()
            .next()
            .or(lines.get(end).map(|&(text, _)| text))
    } else {
        None
    };
    let emptied = start == 1 && end == total && added == 0 && open_end;
    assert_eq!(
        marked(&edited),
        !emptied && (marked(&text) || new_first.is_some_and(marked)),
        "lines {start}-{end} of {text:?} with {content:?} gave {edited:?}"
    );
    if let Some(restored) = restored {
        let mut expected = text.clone();
        if marked(&edited) && !marked(&text) {
            expected.insert(0, BOM);
        }
        assert_eq!(
            restored, expected,
            "lines {start}-{end} with {content:?}, then undone, from {edited:?}"
        );
    }
});

/// A line as the engine splits it: its text, and the break that ends it.
fn split(line: &str) -> (&str, &str) {
    let text = line
        .strip_suffix('\n')
        .map_or(line, |body| body.strip_suffix('\r').unwrap_or(body));
    line.split_at(text.len())
}

/// The file's text after the edit, and after the edit and then `undo` put
/// in place of the lines the edit put in.
fn run(
    text: &str,
    start: usize,
    end: usize,
    content: &str,
    undo: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let scratch = Scratch::new().map_err(|e| e.to_string())?;
    let path = scratch.0.join("f.txt");
    fs::write(&path, text).map_err(|e| e.to_string())?;
    edit_lines(&path, text, start as u32, end as u32, content)?;
    let edited = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let Some(undo) = undo else {
        return Ok((edited, None));
    };
    let last = start + content.lines().count() - 1;
    edit_lines(&path, &edited, start as u32, last as u32, undo)?;
    let restored = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    Ok((edited, Some(restored)))
}

/// This process's directory for the file of one input, removed with it.
/// One path per process: the engine keeps a write guard per path it has
/// edited for the life of the process.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("tilth-fuzz-edit-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
