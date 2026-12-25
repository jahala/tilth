//! How a path is resolved: to its canonical form on disk, and by its text
//! alone.

use std::io;
use std::path::{Component, Path, PathBuf};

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
/// The standard library opens the file and asks Windows for its name. A file
/// that is replaced between the two is a deleted one by then, and Windows
/// names the place it keeps those in. The path is then resolved again, to
/// the file that is there now.
///
/// # Errors
///
/// The error of [`std::fs::canonicalize`]: `path` does not exist, or a
/// directory on the way cannot be read.
pub fn path(path: &Path) -> io::Result<PathBuf> {
    loop {
        #[expect(
            clippy::disallowed_methods,
            reason = "by design: the one call to canonicalize"
        )]
        let canonical = std::fs::canonicalize(path)?;
        if !cfg!(windows) {
            return Ok(canonical);
        }
        match canonical.to_str() {
            Some(verbatim) if is_deleted(verbatim) => {}
            Some(verbatim) => return Ok(plain(verbatim).map_or(canonical, PathBuf::from)),
            None => return Ok(canonical),
        }
    }
}

/// Whether the verbatim Windows path `verbatim` is in the folder at the top
/// of a volume that holds its deleted files until the last program that has
/// one open closes it.
fn is_deleted(verbatim: &str) -> bool {
    verbatim
        .strip_prefix(r"\\?\")
        .and_then(|rest| rest.split_once('\\'))
        .is_some_and(|(_volume, inside)| inside.starts_with(r"$Extend\$Deleted\"))
}

/// `path` by its names alone, with nothing read from disk: `.` is dropped,
/// and `..` takes back the name before it. At a root there is none to take
/// back, so `..` is dropped there; at the start of a relative path it stays,
/// as `../foo.rs` is not `foo.rs`.
///
/// A link on the way is not followed, so where `..` comes after one, this is
/// not where the system goes but on Windows.
#[must_use]
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match (part, out.components().next_back()) {
            (Component::CurDir, _) | (Component::ParentDir, Some(Component::RootDir)) => {}
            (Component::ParentDir, Some(Component::Normal(_))) => {
                out.pop();
            }
            _ => out.push(part),
        }
    }
    out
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
    use super::{is_deleted, normalize_path, path, plain};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn normalize_path_collapses_what_its_names_decide() {
        for (path, want) in [
            ("./foo.rs", "foo.rs"),
            ("a/./b/./c.rs", "a/b/c.rs"),
            ("app/db/./db.ts", "app/db/db.ts"),
            ("a/../b.rs", "b.rs"),
            ("a/b/../../c.rs", "c.rs"),
            ("a/workflows/../utils/b.ts", "a/utils/b.ts"),
            ("/abs/./foo.rs", "/abs/foo.rs"),
            ("/foo/../bar.rs", "/bar.rs"),
            // Above a root is the root itself.
            ("/..", "/"),
            ("/../../foo.rs", "/foo.rs"),
            // Above the start of a relative path is another folder.
            ("../foo.rs", "../foo.rs"),
            ("../../foo.rs", "../../foo.rs"),
            ("foo/bar/../../../baz.rs", "../baz.rs"),
        ] {
            assert_eq!(normalize_path(Path::new(path)), Path::new(want), "{path}");
        }
    }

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

    /// A file that is replaced while its path is resolved resolves to its
    /// path, or not at all, and never to another place.
    #[test]
    fn a_file_replaced_meanwhile_resolves_to_its_own_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "0").unwrap();
        let own = path(&file).unwrap();

        let writer_done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let next = dir.path().join("next.txt");
                for _ in 0..1_000 {
                    // Windows refuses some of these while the file is open
                    // elsewhere; the ones it takes are the test.
                    let _ = std::fs::write(&next, "1").and_then(|()| std::fs::rename(&next, &file));
                }
                writer_done.store(true, Ordering::SeqCst);
            });
            while !writer_done.load(Ordering::SeqCst) {
                if let Ok(seen) = path(&file) {
                    assert_eq!(seen, own);
                }
            }
        });
    }

    #[test]
    fn only_the_folder_at_the_top_of_a_volume_holds_its_deleted_files() {
        let deleted = r"$Extend\$Deleted\06B700000015781E45E66ADA";
        for (verbatim, want) in [
            (format!(r"\\?\C:\{deleted}"), true),
            (format!(r"\\?\Volume{{b75e2c83}}\{deleted}"), true),
            (format!(r"\\?\C:\work\{deleted}"), false),
            (r"\\?\C:\work\f.txt".to_owned(), false),
        ] {
            assert_eq!(is_deleted(&verbatim), want, "{verbatim}");
        }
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
