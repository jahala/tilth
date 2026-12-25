//! Files git does not track yet, shown as added by a diff against the
//! working tree.

use std::io;
use std::path::Path;

use rayon::prelude::*;
use tilth_core::program::source;
use tilth_core::program::source::{MAX_FILE_SIZE, OpenFile};

use super::change::FileOverlay;
use super::error::Unread;
use super::overlay::{Unlinked, compute_overlay};
use super::parse::{self, DiffLine, DiffLineKind, FileDiff, FileStatus, Hunk};
use super::sides::Sides;
use crate::git::{Git, GitError};

/// How many untracked files a diff reads and shows. The rest are counted,
/// so a tree nobody ignored cannot flood the answer.
pub(super) const CAP: usize = 100;

/// The untracked files a diff shows, and how many more it left out.
pub(super) struct Untracked {
    pub files: Vec<Unlinked>,
    pub left_out: usize,
}

/// The files in `repo` that git neither tracks nor ignores and that `keep`
/// picks, each as an added file. The first [`CAP`] in git's order are read;
/// the rest are counted.
///
/// `git ls-files --others --exclude-standard` names every such file, also
/// each file inside a new directory, by the ignore rules `git status`
/// applies. The overview counts uncommitted files with
/// `git status --untracked-files=all`, so both count the same files.
pub(super) fn untracked(
    repo: &Path,
    sides: &Sides,
    keep: impl Fn(&Path) -> bool,
) -> Result<Untracked, GitError> {
    let listed = Git::new(repo, "ls-files")
        .args(&["--others", "--exclude-standard", "-z"])
        .run()?;
    let mut paths = listed
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(Path::new)
        .filter(|path| keep(path));
    let read: Vec<&Path> = paths.by_ref().take(CAP).collect();
    let left_out = paths.count();
    let files = read
        .into_par_iter()
        .map(|path| added(path, sides, repo))
        .collect();
    Ok(Untracked { files, left_out })
}

/// What an untracked file holds, read within the size limit.
enum Content {
    Text(String),
    Binary,
    TooLarge,
}

/// The overlay of the untracked file at `path`, whose whole content is
/// added. A binary file is named, and a file over [`MAX_FILE_SIZE`] is named
/// and not read.
fn added(path: &Path, sides: &Sides, repo: &Path) -> Unlinked {
    let mut file_diff = FileDiff {
        path: path.to_path_buf(),
        old_path: None,
        status: FileStatus::Added,
        mode: None,
        hunks: Vec::new(),
        is_generated: parse::is_generated(path),
        is_binary: false,
    };
    match content(&repo.join(path)) {
        Ok(Content::Text(text)) => file_diff.hunks = whole_file_added(&text),
        Ok(Content::Binary) => file_diff.is_binary = true,
        Ok(Content::TooLarge) => {
            return unread(path, Unread::TooLarge).into();
        }
        Err(source) => {
            let why = Unread::Io {
                path: path.to_path_buf(),
                source,
            };
            return unread(path, why).into();
        }
    }
    let mut file = compute_overlay(&file_diff, sides, repo);
    file.overlay.status = FileStatus::Untracked;
    file
}

/// The overlay of an untracked file that was not read, saying `why`.
fn unread(path: &Path, why: Unread) -> FileOverlay {
    FileOverlay {
        path: path.to_path_buf(),
        old_path: None,
        status: FileStatus::Untracked,
        mode: None,
        symbol_changes: Vec::new(),
        other_lines: Vec::new(),
        lines: None,
        conflicts: Vec::new(),
        is_generated: false,
        is_binary: false,
        read_error: Some(why),
    }
}

/// The file at `path`, read only when it is within [`MAX_FILE_SIZE`]. A
/// pipe, socket or device reads as empty text, as everywhere in tilth.
fn content(path: &Path) -> io::Result<Content> {
    let Some(mut file) = OpenFile::open(path)? else {
        return Ok(Content::Text(String::new()));
    };
    if file.len() > MAX_FILE_SIZE {
        return Ok(Content::TooLarge);
    }
    Ok(source::into_text(file.read_all()?).map_or(Content::Binary, Content::Text))
}

/// The one hunk that adds every line of `text`, as git writes it for a new
/// file. An empty file has no hunk.
fn whole_file_added(text: &str) -> Vec<Hunk> {
    let lines: Vec<DiffLine> = text
        .lines()
        .zip(1..)
        .map(|(content, line)| DiffLine {
            kind: DiffLineKind::Added,
            line,
            content: content.to_owned(),
        })
        .collect();
    let Some(new_count) = lines.last().map(|last| last.line) else {
        return Vec::new();
    };
    vec![Hunk {
        old_start: 0,
        old_count: 0,
        new_start: 1,
        new_count,
        lines,
    }]
}
