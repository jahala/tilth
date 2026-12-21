//! How a path is resolved to its canonical form.

use std::io;
use std::path::{Path, PathBuf};

/// `path` made absolute with every symlink resolved, as
/// [`std::fs::canonicalize`] gives it, but on Windows in its plain spelling
/// wherever that names the same file.
///
/// Windows gives a canonical path in the verbatim form `\\?\C:\…`, which
/// git cannot open, and which prints as `//?/C:/…`, a path Windows refuses.
/// Windows passes a verbatim path to the file system as it is, and
/// normalises a plain one first ("Naming Files, Paths, and Namespaces").
/// So `\\?\C:\…` is spelled `C:\…`, and `\\?\UNC\server\share\…` is
/// spelled `\\server\share\…`, when normalising cannot change any name in
/// it. The path stays verbatim when a name:
///
/// - is empty, or ends in `.` or a space, which normalising strips, or
///   resolves (`.` and `..`);
/// - holds a control character or one of `< > : " / | ? *`;
/// - is a reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0`–`COM9`,
///   `LPT0`–`LPT9`, `COM¹`–`COM³`, `LPT¹`–`LPT³`), in any case, alone or
///   before an extension.
///
/// Any other prefix stays too: a device path (`\\?\Volume{…}\`,
/// `\\?\GLOBALROOT\…`, `\\.\…`) has no plain spelling, and a name that is
/// not valid Unicode keeps the whole path as it is. Length is no reason to
/// keep the prefix: a long plain path names the same file, and the standard
/// library opens one past `MAX_PATH` by adding the prefix itself.
///
/// # Errors
///
/// The error of [`std::fs::canonicalize`]: `path` does not exist, or a
/// directory on the way cannot be read.
pub fn path(path: &Path) -> io::Result<PathBuf> {
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the one call to canonicalize"
    )]
    let canonical = std::fs::canonicalize(path)?;
    if cfg!(windows) {
        if let Some(plain) = canonical.to_str().and_then(plain) {
            return Ok(PathBuf::from(plain));
        }
    }
    Ok(canonical)
}

/// The plain spelling of the verbatim Windows path `verbatim`, by the rule
/// of [`path`]; `None` when `verbatim` must stay as it is.
fn plain(verbatim: &str) -> Option<String> {
    let rest = verbatim.strip_prefix(r"\\?\")?;
    let (plain, names) = match rest.strip_prefix(r"UNC\") {
        // A UNC path names a server and a share at least.
        Some(unc) if unc.contains('\\') => (format!(r"\\{unc}"), unc),
        Some(_) => return None,
        None => match rest.as_bytes() {
            [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic() => {
                (rest.to_owned(), &rest[3..])
            }
            _ => return None,
        },
    };
    (names.is_empty() || names.split('\\').all(keeps_its_meaning)).then_some(plain)
}

/// Whether Windows reads the name `name` in a plain path as it is.
fn keeps_its_meaning(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(|c: char| c < ' ' || r#"<>:"/|?*"#.contains(c))
        && !is_device(name)
}

/// Whether `name` is a reserved device name, alone or before an extension.
fn is_device(name: &str) -> bool {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let Some(number) = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
    else {
        return false;
    };
    let mut chars = number.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('0'..='9' | '¹' | '²' | '³'), None)
    )
}

#[cfg(test)]
mod tests {
    use super::{path, plain};

    #[test]
    fn a_temp_folder_resolves_to_a_plain_path() {
        let tmp = tempfile::tempdir().unwrap();
        let resolved = path(tmp.path()).unwrap();
        assert!(resolved.is_absolute(), "{resolved:?}");
        assert!(
            !resolved
                .as_os_str()
                .as_encoded_bytes()
                .starts_with(br"\\?\"),
            "{resolved:?}"
        );
    }

    #[test]
    fn plain_spelling_of_each_windows_path_form() {
        let long = format!(r"\\?\C:\{}\x.rs", "d".repeat(300));
        let rows: &[(&str, Option<&str>)] = &[
            // A verbatim drive path, and a drive's root.
            (r"\\?\C:\Users\a\src", Some(r"C:\Users\a\src")),
            (r"\\?\c:\x", Some(r"c:\x")),
            (r"\\?\C:\", Some(r"C:\")),
            // A verbatim UNC path, and a share's root.
            (r"\\?\UNC\server\share\dir", Some(r"\\server\share\dir")),
            (r"\\?\UNC\server\share", Some(r"\\server\share")),
            // A server with no share is no UNC path.
            (r"\\?\UNC\server", None),
            // Length does not change what a path names.
            (&long, Some(&long[4..])),
            // Device paths have no plain spelling.
            (r"\\?\Volume{b75e2c83-0000-0000-0000-602f00000000}\x", None),
            (r"\\?\GLOBALROOT\Device\HarddiskVolume1\x", None),
            (r"\\.\C:\x", None),
            // Already plain, or not a Windows path.
            (r"C:\x", None),
            (r"\\server\share\x", None),
            ("/tmp/x", None),
            // Normalisation would strip a trailing period or space, or
            // resolve `.` and `..`.
            (r"\\?\C:\dir\name.", None),
            (r"\\?\C:\dir\name ", None),
            (r"\\?\C:\dir\..\x", None),
            (r"\\?\C:\dir\.\x", None),
            (r"\\?\C:\a\\b", None),
            // A reserved device name, alone or before an extension.
            (r"\\?\C:\dir\NUL", None),
            (r"\\?\C:\dir\con.txt", None),
            (r"\\?\C:\dir\Com1", None),
            (r"\\?\C:\dir\LPT¹.log", None),
            (r"\\?\C:\dir\AUX .txt", None),
            (r"\\?\C:\NUL\x", None),
            // Names that only start like one.
            (r"\\?\C:\dir\console.txt", Some(r"C:\dir\console.txt")),
            (r"\\?\C:\dir\COM10", Some(r"C:\dir\COM10")),
            (r"\\?\C:\dir\nul2", Some(r"C:\dir\nul2")),
            // A reserved character or a control character.
            (r"\\?\C:\dir\a?b", None),
            (r"\\?\C:\dir\a:b", None),
            ("\\\\?\\C:\\dir\\a\u{1}b", None),
        ];
        for &(verbatim, want) in rows {
            assert_eq!(plain(verbatim).as_deref(), want, "{verbatim}");
        }
    }
}
