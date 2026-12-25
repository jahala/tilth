//! The two modes of `tilth_write` that take a file's content: `overwrite`
//! and `append`.
//!
//! `overwrite` is **create-only by default** — an atomic `O_CREAT|O_EXCL`
//! open fails with `ErrorKind::AlreadyExists` if the path already exists
//! (regular file *or* dangling symlink), so there is no TOCTOU window and no
//! silent clobber. Pass `overwrite = true` to replace an existing file. The
//! replacement writes a sibling temp file and renames it over the target, so
//! the original inode is never truncated. Readers see either the whole old
//! file or the whole new one, never a prefix. A file that already holds the
//! content byte for byte is not written at all, so its modification time
//! stands.
//!
//! The rewrite refuses to follow symlinks (live or dangling): on Unix an
//! `O_NOFOLLOW` open probes the target first, so the kernel returns `ELOOP`
//! rather than resolving the link — closing the scope-escape at the syscall
//! layer. `ELOOP` is remapped to `ErrorKind::InvalidInput`. That probe is a
//! separate syscall from the rename, so a symlink swapped into the path
//! afterwards is *replaced* rather than refused; containment still holds
//! because `rename(2)` never follows a symlink at its destination, so the
//! link's target is not written either way.
//!
//! `append` carries the same `O_NOFOLLOW` guard on Unix: appending through a
//! symlink (live or dangling) is refused with `ErrorKind::InvalidInput`, so an
//! in-scope symlink can't be used to append outside the scope. This keeps the
//! two write modes symmetric — neither follows a symlink. Non-Unix falls back
//! to a plain create+append open.
//!
//! Both open [`Place::name`], so a link is refused at the last name alone. The
//! folder before it was resolved when the boundary judged it.

use std::path::Path;
use std::{fs, io};

#[cfg(unix)]
use rustix::{fs::OFlags, io::Errno};
use tilth_core::program::shown;

use super::place::{Place, crossed};
use super::{Asked, Call, Diff, Echo, Lines, Outcome, Said, Size, Tail, WriteError};

/// Overwrite the file at `place`, which the call names `path` and gave as
/// `given`, with `content`.
pub(super) fn overwrite(
    path: &Path,
    given: &str,
    place: &Place,
    content: &str,
    replace: bool,
    call: &Call,
) -> Outcome {
    // Read only for the diff.
    let before = call.diff.then(|| earlier_text(place.name()));
    let done = match write_overwrite(place.name(), content, replace) {
        Ok(done) => done,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Outcome::failed(path, WriteError::Exists(path.to_path_buf()));
        }
        Err(e) => return Outcome::failed(path, WriteError::Io(e)),
    };
    let lines = Lines::numbered(1, content.lines());
    let size = Size {
        bytes: content.len(),
        lines: lines.text.len(),
    };
    let said = match done {
        Overwrite::Created => Said::Created(size),
        Overwrite::Replaced => Said::Replaced(size),
        Overwrite::Unchanged => {
            return Outcome::Unchanged {
                path: place.file().to_path_buf(),
                asked: Asked::Content,
                lines: vec![lines],
                crossed: crossed(given, place.file(), call),
            };
        }
    };
    Outcome::Written {
        path: place.file().to_path_buf(),
        said,
        echo: Echo {
            lines: vec![lines],
            diff: before.map(|before| Diff::Whole {
                before,
                after: Some(content.to_owned()),
            }),
        },
        parse: None,
        blast: None,
        crossed: crossed(given, place.file(), call),
    }
}

/// Append `content` to the file at `place`, named as for [`overwrite`].
pub(super) fn append(
    path: &Path,
    given: &str,
    place: &Place,
    content: &str,
    call: &Call,
) -> Outcome {
    // Read before the append, and the echo is made from it and `content`: a
    // read after it could see another writer's lines too, and number every
    // echoed anchor wrong.
    let before = earlier_text(place.name());
    if let Err(e) = write_append(place.name(), content) {
        return Outcome::failed(path, WriteError::Io(e));
    }
    let (tail, echo) = appended(before, content, call.diff);
    Outcome::Written {
        path: place.file().to_path_buf(),
        said: Said::Appended {
            bytes: content.len(),
            tail,
        },
        echo,
        parse: None,
        blast: None,
        crossed: crossed(given, place.file(), call),
    }
}

/// What an append of `content` to a file that held `before` (`None` for a
/// binary file) wrote. The echo holds the appended lines alone, so a
/// log-shaped file does not balloon the response.
fn appended(before: Option<String>, content: &str, diff: bool) -> (Option<Tail>, Echo) {
    let Some(before) = before else {
        let diff = diff.then_some(Diff::Whole {
            before: None,
            after: None,
        });
        let lines = Vec::new();
        return (None, Echo { lines, diff });
    };
    let after = format!("{before}{content}");
    let total = after.lines().count();
    // On to a last line with no break, the first appended line is that line.
    let open = !before.is_empty() && !before.ends_with('\n');
    let kept = (before.lines().count() - usize::from(open)).min(total);
    let lines = Lines::numbered(kept as u32 + 1, after.lines().skip(kept));
    let tail = Tail {
        lines: lines.text.len(),
        total,
    };
    let diff = diff.then_some(Diff::Whole {
        before: Some(before),
        after: Some(after),
    });
    let lines = vec![lines];
    (Some(tail), Echo { lines, diff })
}

/// The text of the file at `path` before a write, by the one rule of
/// [`tilth_core::program::source::into_text`], for the echo and the diff alone:
/// `None` for a binary file. A file that is absent or cannot be read has
/// no earlier text, so it reads as empty.
fn earlier_text(path: &Path) -> Option<String> {
    tilth_core::program::source::read(path).map_or_else(
        |_| Some(String::new()),
        tilth_core::program::source::into_text,
    )
}

/// What an overwrite did at its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overwrite {
    /// Nothing was at the path; a file holding the content is now.
    Created,
    /// The file held other bytes and was replaced.
    Replaced,
    /// The file already held the content, byte for byte, so nothing was
    /// written and its modification time stands.
    Unchanged,
}

/// Write `content` to `path`, creating parent dirs if absent. Create-only
/// unless `overwrite` is true. See module docs for the symlink guarantees.
fn write_overwrite(path: &Path, content: &str, overwrite: bool) -> std::io::Result<Overwrite> {
    use std::io::Write as _;

    make_parent(path)?;
    match fs::File::create_new(path) {
        Ok(mut f) => f.write_all(content.as_bytes()).map(|()| Overwrite::Created),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && overwrite => {
            rewrite_existing(path, content)
        }
        Err(e) => Err(e),
    }
}

/// Make the folder that holds `path`, with those above it. What is in its
/// way is an error of another kind than `AlreadyExists`, which says that
/// `path` itself is taken.
fn make_parent(path: &Path) -> io::Result<()> {
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(dir).map_err(|e| {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return e;
        }
        let why = format!(
            "cannot make the folder {}: its path holds a file, or a link that leads nowhere",
            shown::path(dir)
        );
        io::Error::new(io::ErrorKind::NotADirectory, why)
    })
}

/// Remap a `O_NOFOLLOW` open's `ELOOP` (the path's final component is a
/// symlink) to a clear `InvalidInput` refusal; pass any other error through.
#[cfg(unix)]
fn refuse_symlink(e: std::io::Error, action: &str) -> std::io::Error {
    if Errno::from_io_error(&e) == Some(Errno::LOOP) {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to {action} through symlink"),
        )
    } else {
        e
    }
}

fn rewrite_existing(path: &Path, content: &str) -> std::io::Result<Overwrite> {
    refuse_symlink_target(path)?;
    if holds(path, content.as_bytes()) {
        return Ok(Overwrite::Unchanged);
    }
    crate::util::atomic_write_bytes(path, content.as_bytes()).map(|()| Overwrite::Replaced)
}

/// Whether the regular file at `path` holds exactly `bytes`. Its length is
/// compared first, so a file of another size is never read.
fn holds(path: &Path, bytes: &[u8]) -> bool {
    let Ok(Some(mut file)) = tilth_core::program::source::OpenFile::open(path) else {
        return false;
    };
    file.len() == bytes.len() as u64 && file.read_all().is_ok_and(|held| held == bytes)
}

/// Refuse when `path`'s final component is a symlink. The open neither
/// truncates nor writes — it exists only to make the kernel resolve
/// `O_NOFOLLOW` for us.
#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: opens to write, never to read"
)]
fn refuse_symlink_target(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .write(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .map_err(|e| refuse_symlink(e, "overwrite"))
        .map(drop)
}

#[cfg(not(unix))]
fn refuse_symlink_target(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Append `content` to `path`, creating the file (and parent dirs) if absent.
/// On Unix the open passes `O_NOFOLLOW`, so appending through a symlink (live
/// or dangling) is refused with `ErrorKind::InvalidInput` — symmetric with the
/// `overwrite` path, so neither mode can write through an in-scope symlink.
fn write_append(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    make_parent(path)?;
    let mut f = open_append(path)?;
    f.write_all(content.as_bytes())
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: opens to write, never to read"
)]
fn open_append(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .map_err(|e| refuse_symlink(e, "append"))
}

#[cfg(not(unix))]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: opens to write, never to read"
)]
fn open_append(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use super::*;

    /// Every line an append wrote is echoed, an empty last one too. On to a
    /// last line with no break, the merged line comes first.
    #[test]
    fn append_echo_shows_an_empty_last_line() {
        for (before, content, first, echoed, total) in [
            ("line1\n", "line2\n\n", 2, ["line2", ""], 3),
            ("a", "b\n\n", 1, ["ab", ""], 2),
        ] {
            let (tail, echo) = appended(Some(before.to_owned()), content, false);
            let tail = tail.unwrap();
            assert_eq!((tail.lines, tail.total), (2, total));
            let [lines] = &echo.lines[..] else {
                panic!("an append echoes one run of lines: {echo:?}");
            };
            assert_eq!(lines.first, first);
            assert_eq!(lines.text, echoed);
        }
    }

    /// The echo of an append is made from the text before it and the content,
    /// never from a read after it. `/dev/null` takes any append and reads
    /// back as nothing, so a second read would leave the echo empty.
    #[cfg(unix)]
    #[test]
    fn an_append_is_echoed_without_a_second_read() {
        let path = Path::new("/dev/null");
        let call = Call {
            boundary: crate::write::place::Boundary::of(Some(path), None),
            callers_in: Ok(path.to_path_buf()),
            server_root: None,
            diff: false,
        };
        let place = call.boundary.admit(path).unwrap();
        let outcome = append(path, "/dev/null", &place, "one\ntwo\n", &call);
        let Outcome::Written { echo, .. } = &outcome else {
            panic!("the append must land: {outcome:?}");
        };
        assert_eq!(echo.lines[0].first, 1);
        assert_eq!(echo.lines[0].text, ["one", "two"]);
    }

    /// `tilth_read` runs while `tilth_write` replaces the same file, back and
    /// forth between two versions. Every read must show one whole version, and
    /// must succeed but on Windows, which may refuse to open a file while it
    /// is replaced. The reader starts only after the writer's first replace and
    /// the writer keeps replacing until the reader is done, so every read
    /// overlaps a writer that is running.
    #[test]
    fn a_read_during_an_overwrite_sees_one_whole_version() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        /// Marks the writer gone when it ends, a panic included, so the
        /// reader never waits on a writer that will not come.
        struct Gone<'a>(&'a AtomicBool);
        impl Drop for Gone<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.rs");
        let first = "fn alpha() {}\n".repeat(200);
        let second = "fn beta() {}\n".repeat(300);
        write_overwrite(&p, &first, false).unwrap();
        let cache = tilth_core::program::cache::OutlineCache::new();
        let replaced = AtomicUsize::new(0);
        let reader_done = AtomicBool::new(false);
        let writer_gone = AtomicBool::new(false);

        std::thread::scope(|s| {
            s.spawn(|| {
                let _gone = Gone(&writer_gone);
                while !reader_done.load(Ordering::SeqCst) {
                    let next = if replaced.load(Ordering::SeqCst).is_multiple_of(2) {
                        &second
                    } else {
                        &first
                    };
                    write_overwrite(&p, next, true).unwrap();
                    replaced.fetch_add(1, Ordering::SeqCst);
                }
            });
            while replaced.load(Ordering::SeqCst) == 0 {
                if writer_gone.load(Ordering::SeqCst) {
                    // The writer ended before its first replace; joining the
                    // scope reports its panic.
                    return;
                }
                std::thread::yield_now();
            }
            let mut shown = 0;
            for _ in 0..200 {
                let read = crate::read::tests::read_whole(
                    &p,
                    crate::read::View::Full {
                        cap: crate::config::Config::default().full_size_cap,
                        anchors: false,
                    },
                    None,
                    &cache,
                );
                let out = match read {
                    Ok(out) => out,
                    Err(_) if cfg!(windows) => continue,
                    Err(e) => {
                        reader_done.store(true, Ordering::SeqCst);
                        panic!("a read during a concurrent overwrite failed: {e}");
                    }
                };
                if !(out.ends_with(first.as_str()) || out.ends_with(second.as_str())) {
                    reader_done.store(true, Ordering::SeqCst);
                    panic!("a read showed neither whole version:\n{out}");
                }
                shown += 1;
            }
            reader_done.store(true, Ordering::SeqCst);
            assert!(shown > 0, "no read succeeded");
        });
    }

    /// A concurrent reader must never observe a half-written file. The
    /// in-place `O_TRUNC` rewrite this replaced exposed a zero-length window
    /// on every overwrite.
    /// Windows may refuse the reader the file while it is replaced, which
    /// shows it nothing.
    /// Setup writes go through the atomic primitive so any partial read the
    /// assertion catches can only come from `write_overwrite` itself.
    #[test]
    fn overwrite_is_never_observable_as_partial() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("racy.txt");
        let before: String = "old\n".repeat(40_000);
        let after: String = "new!\n".repeat(40_000);
        std::fs::write(&p, &before).unwrap();

        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..200 {
                    write_overwrite(&p, &after, true).unwrap();
                    crate::util::atomic_write_bytes(&p, before.as_bytes()).unwrap();
                }
                stop.store(true, Ordering::Relaxed);
            });
            while !stop.load(Ordering::Relaxed) {
                let seen = match std::fs::read_to_string(&p) {
                    Ok(seen) => seen,
                    Err(_) if cfg!(windows) => continue,
                    Err(e) => panic!("the file is always there: {e}"),
                };
                assert!(
                    seen == before || seen == after,
                    "reader observed a partially written file ({} bytes)",
                    seen.len()
                );
            }
        });
    }

    #[test]
    fn write_overwrite_creates_new_file_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("new/nested/file.txt");
        write_overwrite(&p, "hello\n", false).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "hello\n");
    }

    #[test]
    fn write_overwrite_empty_content_touches() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("touch.txt");
        write_overwrite(&p, "", false).unwrap();
        assert!(p.exists());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "");
    }

    #[test]
    fn write_overwrite_create_only_fails_on_existing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("exists.txt");
        std::fs::write(&p, "original").unwrap();
        let err = write_overwrite(&p, "new", false).expect_err("expected AlreadyExists");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "original",
            "create-only must not clobber"
        );
    }

    #[test]
    fn write_overwrite_with_overwrite_flag_clobbers() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("exists.txt");
        std::fs::write(&p, "original").unwrap();
        write_overwrite(&p, "replaced", true).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "replaced");
    }

    /// Each overwrite says what it did: a new path is created, other bytes
    /// are replaced, and the same bytes leave the file as it was.
    #[test]
    fn write_overwrite_says_what_it_did() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.txt");
        assert_eq!(
            write_overwrite(&p, "one\n", true).unwrap(),
            Overwrite::Created
        );
        assert_eq!(
            write_overwrite(&p, "two\n", true).unwrap(),
            Overwrite::Replaced
        );
        assert_eq!(
            write_overwrite(&p, "two\n", true).unwrap(),
            Overwrite::Unchanged
        );
        assert_eq!(
            write_overwrite(&p, "two", true).unwrap(),
            Overwrite::Replaced
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "two");
    }

    #[cfg(unix)]
    #[test]
    fn write_overwrite_create_only_refuses_dangling_symlink() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link.txt");
        symlink(dir.path().join("missing-target"), &link).unwrap();
        let err = write_overwrite(&link, "x", false).expect_err("dangling symlink → AlreadyExists");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    }

    #[cfg(unix)]
    #[test]
    fn write_overwrite_with_overwrite_flag_refuses_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        // Dangling symlink: fs::write would create the target.
        let dangling = dir.path().join("dangling.txt");
        symlink(dir.path().join("missing-target"), &dangling).unwrap();
        let err = write_overwrite(&dangling, "x", true)
            .expect_err("overwrite=true through dangling symlink must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        // Live symlink: fs::write would clobber the target through the link.
        let target = dir.path().join("real.txt");
        std::fs::write(&target, "real").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&target, &link).unwrap();
        let err = write_overwrite(&link, "x", true)
            .expect_err("overwrite=true through live symlink must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "real",
            "symlink target must be untouched"
        );
    }

    #[test]
    fn write_append_creates_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("log/app.log");
        write_append(&p, "line1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "line1\n");
    }

    #[test]
    fn write_append_extends_existing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app.log");
        std::fs::write(&p, "line1\n").unwrap();
        write_append(&p, "line2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "line1\nline2\n");
    }

    #[cfg(unix)]
    #[test]
    fn write_append_refuses_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        // Dangling symlink: a plain create+append would create the target.
        let dangling = dir.path().join("dangling.log");
        symlink(dir.path().join("missing-target"), &dangling).unwrap();
        let err =
            write_append(&dangling, "x\n").expect_err("append through dangling symlink must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        // Live symlink: a plain create+append would write the target through the link.
        let target = dir.path().join("real.log");
        std::fs::write(&target, "real\n").unwrap();
        let link = dir.path().join("link.log");
        symlink(&target, &link).unwrap();
        let err = write_append(&link, "x\n").expect_err("append through live symlink must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "real\n",
            "symlink target must be untouched"
        );
    }
}
