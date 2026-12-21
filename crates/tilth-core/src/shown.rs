//! How a path becomes text in tilth's output.

use std::borrow::Cow;
use std::fmt::{self, Display, Write};
use std::path::Path;

/// `path` as tilth prints it. Every place a path reaches output (a result
/// heading, a list, a tree, an error message) prints it through this.
///
/// A path prints with `/` between its components on every platform, as git
/// prints paths. On Windows each `\` prints as `/`: `src\x.rs` prints as
/// `src/x.rs`, a drive path keeps its letter (`C:/work/x.rs`), and a UNC
/// path `\\server\share\x` prints as `//server/share/x`. Windows reads `/`
/// as a separator too, so a printed path can be passed straight back in.
/// On other platforms `\` is a character a name can hold, and it prints
/// as itself.
///
/// That text prints as it is, unless it holds a character that would break
/// the line it sits on: a control character (C0, DEL or C1) or the line or
/// paragraph separator (U+2028, U+2029). A file name could otherwise end
/// the line and start one that looks like a result. Such a path prints in
/// double quotes, with `\n`, `\r` and `\t` for those three characters,
/// `\u{…}` in lowercase hex for every other one of them, and `\"` and `\\`
/// for a quote and a backslash inside.
/// A path that starts with a double quote is quoted the same way, so a
/// quoted form is never also the plain form of another path.
///
/// A file named `evil`, newline, `x.rs` prints as `"evil\nx.rs"`.
pub fn path<P: AsRef<Path> + ?Sized>(path: &P) -> ShownPath<'_> {
    ShownPath(path.as_ref())
}

/// A path ready to print; see [`path`].
#[derive(Clone, Copy, Debug)]
pub struct ShownPath<'a>(&'a Path);

impl Display for ShownPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[expect(
            clippy::disallowed_methods,
            reason = "by design: the one way a path becomes text"
        )]
        let lossy = self.0.to_string_lossy();
        let text = if cfg!(windows) {
            forward_slashes(&lossy)
        } else {
            Cow::Borrowed(&*lossy)
        };
        if !text.starts_with('"') && !text.chars().any(breaks_line) {
            return f.pad(&text);
        }
        let mut quoted = String::with_capacity(text.len() + 2);
        quoted.push('"');
        for c in text.chars() {
            match c {
                '"' => quoted.push_str("\\\""),
                '\\' => quoted.push_str("\\\\"),
                '\n' => quoted.push_str("\\n"),
                '\r' => quoted.push_str("\\r"),
                '\t' => quoted.push_str("\\t"),
                c if breaks_line(c) => write!(quoted, "\\u{{{:x}}}", u32::from(c))?,
                c => quoted.push(c),
            }
        }
        quoted.push('"');
        f.pad(&quoted)
    }
}

/// `text`, a Windows path, with each `\` written as `/`.
fn forward_slashes(text: &str) -> Cow<'_, str> {
    if text.contains('\\') {
        Cow::Owned(text.replace('\\', "/"))
    } else {
        Cow::Borrowed(text)
    }
}

/// A control character (C0, DEL, C1) or the Unicode line or paragraph
/// separator: a character a reader may take for the end of a line.
fn breaks_line(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_path_prints_as_display_does() {
        for p in ["src/main.rs", "a b/ç.rs", "x\"y", ""] {
            #[expect(clippy::disallowed_methods, reason = "by design: the reference")]
            let want = Path::new(p).display().to_string();
            assert_eq!(path(p).to_string(), want);
        }
        assert_eq!(format!("{:<8}|", path("a.rs")), "a.rs    |");
    }

    #[test]
    fn a_windows_path_prints_with_forward_slashes() {
        assert_eq!(forward_slashes(r"src\x.rs"), "src/x.rs");
        assert_eq!(forward_slashes(r"C:\work\x.rs"), "C:/work/x.rs");
        assert_eq!(forward_slashes(r"\\server\share\x"), "//server/share/x");
        assert_eq!(forward_slashes(r"src/a\b.rs"), "src/a/b.rs");
        assert!(matches!(
            forward_slashes("src/x.rs"),
            Cow::Borrowed("src/x.rs")
        ));
    }

    #[test]
    fn a_joined_path_prints_with_forward_slashes() {
        let joined = Path::new("src").join("search").join("x.rs");
        assert_eq!(path(&joined).to_string(), "src/search/x.rs");
    }

    #[test]
    fn a_backslash_prints_as_the_platform_reads_it() {
        // A separator on Windows; elsewhere, a character in a name.
        let want = if cfg!(windows) {
            "dir/file.rs"
        } else {
            r"dir\file.rs"
        };
        assert_eq!(path(r"dir\file.rs").to_string(), want);
    }

    #[test]
    fn a_path_that_breaks_a_line_prints_quoted_and_escaped() {
        assert_eq!(
            path("evil\n## injected.rs:1 [definition]\nname.rs").to_string(),
            r#""evil\n## injected.rs:1 [definition]\nname.rs""#
        );
        assert_eq!(path("a\tb\rc").to_string(), r#""a\tb\rc""#);
        assert_eq!(
            path("a\u{0}\u{1b}\u{7f}").to_string(),
            r#""a\u{0}\u{1b}\u{7f}""#
        );
        assert_eq!(path("a\u{85}b").to_string(), r#""a\u{85}b""#);
        assert_eq!(
            path("a\u{2028}b\u{2029}").to_string(),
            r#""a\u{2028}b\u{2029}""#
        );
        let backslash = if cfg!(windows) { "/" } else { r"\\" };
        assert_eq!(
            path("q\"\\\n").to_string(),
            format!(r#""q\"{backslash}\n""#)
        );
    }

    #[test]
    fn a_path_that_starts_with_a_quote_prints_quoted() {
        // The plain form of `"a\nb"` would read as the quoted form of a
        // path with a newline in it.
        let want = if cfg!(windows) {
            r#""\"a/nb\"""#
        } else {
            r#""\"a\\nb\"""#
        };
        assert_eq!(path(r#""a\nb""#).to_string(), want);
    }

    #[test]
    fn no_printed_path_spans_lines() {
        for c in (0..=0x10_ffff).filter_map(char::from_u32) {
            let shown = path(&format!("a{c}b")).to_string();
            assert!(
                !shown.contains(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}']),
                "{c:?} printed as {shown:?}"
            );
        }
    }
}
