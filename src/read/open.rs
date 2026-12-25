//! What stands at a path: a file with lines to read, or a directory, an empty
//! file or a pipe, which has none.

use std::fs;
use std::path::Path;

use super::answer::{Body, FileAnswer, answered, empty};
use crate::error::{Error, path_error};
use crate::format;
use crate::types::estimate_tokens;
use tilth_core::program::shown;
use tilth_core::program::source::OpenFile;

/// The answer of a directory, an empty file, or a pipe, socket or device,
/// none of which has lines to show; `None` for a file that has.
pub(super) fn without_lines(path: &Path) -> Result<Option<FileAnswer>, Error> {
    let meta = fs::metadata(path).map_err(|e| path_error(path, e))?;
    if meta.is_dir() {
        let entries = list_directory(path)?;
        return Ok(Some(answered(path, 0, 0, Body::Listing(entries))));
    }
    // An empty file prints its header only, before its section or its
    // permissions are looked at. So does a pipe, socket or device, which
    // has no fixed contents.
    if !meta.is_file() || meta.len() == 0 {
        return Ok(Some(empty(path)));
    }
    Ok(None)
}

/// A directory's entries, sorted by name, each as its line shows it.
fn list_directory(path: &Path) -> Result<Vec<String>, Error> {
    let mut entries: Vec<String> = Vec::new();
    let read_dir = fs::read_dir(path).map_err(|e| path_error(path, e))?;

    let mut items: Vec<_> = read_dir.filter_map(std::result::Result::ok).collect();
    items.sort_by_key(std::fs::DirEntry::file_name);

    for entry in &items {
        let ft = entry.file_type().ok();
        let name = entry.file_name();
        let meta = entry.metadata().ok();

        let suffix = match ft {
            Some(t) if t.is_dir() => "/".to_string(),
            Some(t) if t.is_symlink() => " →".to_string(),
            _ => meta.map_or_else(String::new, |m| {
                let tokens = estimate_tokens(m.len());
                format!("  ({tokens} {})", format::noun(tokens, "token", "tokens"))
            }),
        };
        entries.push(format!("  {}{suffix}", shown::path(&name)));
    }
    Ok(entries)
}

/// The file at `path`, for every read of its bytes. `None` for one with none
/// to read: an empty file, or a pipe, socket or device, which has no fixed
/// contents.
pub(super) fn open_file(path: &Path) -> Result<Option<OpenFile>, Error> {
    let file = OpenFile::open(path).map_err(|e| path_error(path, e))?;
    Ok(file.filter(|file| !file.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::View;
    use crate::read::print::empty_view;
    use crate::read::tests::{read_ranges, read_ranges_with_budget, read_section, read_whole};
    use tilth_core::program::cache::OutlineCache;

    /// A pipe, socket or device has no fixed contents. It shows as empty, as
    /// its zero length always made it, and it is never read: a pipe with no
    /// writer used to block the read forever.
    #[cfg(unix)]
    #[test]
    fn a_pipe_or_device_shows_as_empty() {
        use tilth_core::program::test_readers::{make_pipe, unless_blocked_on};
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        make_pipe(&pipe);
        let null = Path::new("/dev/null");

        for path in [pipe.as_path(), null] {
            let reads = unless_blocked_on(&pipe, || {
                let cache = OutlineCache::new();
                [
                    read_whole(path, View::Auto { anchors: false }, None, &cache),
                    read_section(path, "1-2", false, &cache),
                    read_ranges(path, &["1-2", "4-5"], false),
                    read_ranges_with_budget(path, &["1-2", "4-5"], false, 100),
                ]
                .map(Result::unwrap)
            })
            .expect("a read blocked on the pipe");
            for out in reads {
                assert_eq!(out, empty_view(path));
            }
        }
        // The open itself does not block, so nothing can swap a pipe in
        // between a look at the path and the open.
        let opened = unless_blocked_on(&pipe, || open_file(&pipe).unwrap().is_none());
        assert_eq!(opened, Some(true));
    }
}
