//! The text of a unified diff, read into files, hunks and lines.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::str::Lines;

use tilth_core::program::detection::is_generated_by_name;

#[derive(Debug)]
pub(crate) struct FileDiff {
    pub path: PathBuf,
    /// The old side's path, when the patch names it apart from `path`: a
    /// rename, or a file of a pair outside git.
    pub old_path: Option<PathBuf>,
    pub status: FileStatus,
    pub mode: Option<ModeChange>,
    pub hunks: Vec<Hunk>,
    pub is_generated: bool,
    pub is_binary: bool,
}

impl FileDiff {
    /// The path the old side has the file at, unless it was added.
    pub(super) fn path_before(&self) -> Option<&Path> {
        let path = self.old_path.as_deref().unwrap_or(&self.path);
        (self.status != FileStatus::Added).then_some(path)
    }

    /// The path the new side has the file at, unless it was deleted.
    pub(super) fn path_after(&self) -> Option<&Path> {
        (self.status != FileStatus::Deleted).then_some(&self.path)
    }

    /// Whether a diff reads the file on both sides. A binary or generated one
    /// is summarized by its counts.
    pub(super) const fn is_read(&self) -> bool {
        !(self.is_binary || self.is_generated)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    /// Git does not track the file yet, so a diff shows it as added.
    Untracked,
}

/// A file's mode on both sides, when they differ: `0o100755` runs, and
/// `0o100644` does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModeChange {
    pub old: u32,
    pub new: u32,
}

#[derive(Debug)]
pub(crate) struct Hunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone)]
pub(crate) struct DiffLine {
    pub kind: DiffLineKind,
    /// The line's number in the old file for a removed line, in the new file
    /// otherwise.
    pub line: u32,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffLineKind {
    Context,
    Added,
    Removed,
}

/// A lockfile or other file a tool writes, by its name.
pub(super) fn is_generated(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_generated_by_name)
}

/// Parse a unified diff into a list of `FileDiff`s. A file starts at a
/// `diff --git` line, as git writes it, or, as `diff -u` writes it, at a
/// `--- `/`+++ ` header pair followed by a hunk or at the one line that says
/// two binary files differ.
pub(crate) fn parse_unified_diff(raw: &str) -> Vec<FileDiff> {
    let mut parser = Parser::default();
    let mut lines = raw.lines();
    while let Some(line) = lines.next() {
        parser.read(line, &mut lines);
    }
    parser.end_file();
    parser.files
}

/// A diff read up to some line.
#[derive(Default)]
struct Parser {
    /// The files that have ended.
    files: Vec<FileDiff>,
    file: Option<OpenFile>,
    /// The hunk being read. One that no file header named is read too, so
    /// its lines are not taken for headers, and then dropped.
    hunk: Option<OpenHunk>,
}

impl Parser {
    /// Read `line`, and from `rest` the `+++ ` line of a pair it starts.
    fn read(&mut self, line: &str, rest: &mut Lines) {
        let counted = self.hunk.as_mut().filter(|hunk| hunk.expects_lines());
        if counted.is_some_and(|hunk| hunk.read_counted(line)) {
            return;
        }
        if let Some(names) = line.strip_prefix("diff --git ") {
            self.start_file(Some(OpenFile::from_git_header(names)));
        } else if let Some(src) = line.strip_prefix("--- ") {
            self.read_old_side(src, rest);
        } else if let Some((src, dst)) = binary_names(line) {
            self.read_binary(src, dst);
        } else if let Some(ranges) = line.strip_prefix("@@ ") {
            self.end_hunk();
            self.hunk = OpenHunk::from_header(ranges);
        } else {
            let in_header = self.file.as_mut().is_some_and(|f| f.read_header(line));
            if let Some(hunk) = self.hunk.as_mut().filter(|_| !in_header) {
                hunk.read(line);
            }
        }
    }

    /// Read a `--- src` line: the old side of the file a `diff --git` line
    /// opened, or the start of a file without one, as `diff -u` writes it:
    /// `--- old`, `+++ new`, then a hunk.
    fn read_old_side(&mut self, src: &str, rest: &mut Lines) {
        if !self.ends_git_header() {
            let mut ahead = rest.clone();
            let dst = ahead.next().and_then(|line| line.strip_prefix("+++ "));
            let hunk_follows = ahead.next().is_some_and(|line| line.starts_with("@@ "));
            if let Some(dst) = dst.filter(|_| hunk_follows) {
                rest.next();
                self.start_file(OpenFile::from_plain_header(src, dst));
                return;
            }
        }
        if let Some(file) = &mut self.file {
            file.read_old_side(src);
        }
    }

    /// Whether the line being read names the file that a `diff --git` line
    /// opened. Only the first that could does.
    fn ends_git_header(&mut self) -> bool {
        let file = self.file.as_mut();
        file.is_some_and(|f| std::mem::take(&mut f.awaits_old_side))
    }

    /// Read the line that the binary files `src` and `dst` differ: it is of
    /// the file a `diff --git` line opened, or the whole of a file without one.
    fn read_binary(&mut self, src: &str, dst: &str) {
        if !self.ends_git_header() {
            self.start_file(OpenFile::from_plain_header(src, dst));
        }
        if let Some(file) = &mut self.file {
            file.diff.is_binary = true;
        }
    }

    fn start_file(&mut self, file: Option<OpenFile>) {
        self.end_file();
        self.file = file;
    }

    fn end_file(&mut self) {
        self.end_hunk();
        self.files.extend(self.file.take().map(|file| file.diff));
    }

    fn end_hunk(&mut self) {
        if let (Some(hunk), Some(file)) = (self.hunk.take(), &mut self.file) {
            file.diff.hunks.push(hunk.hunk);
        }
    }
}

/// A file whose header or hunks are being read.
struct OpenFile {
    diff: FileDiff,
    /// The mode an `old mode` line gave, until `new mode` completes it.
    old_mode: Option<u32>,
    /// A `diff --git` line opened the file, and the `--- ` line, or the line
    /// of a binary file, that names it again has not come yet.
    awaits_old_side: bool,
}

impl OpenFile {
    fn new(path: PathBuf, status: FileStatus, awaits_old_side: bool) -> Self {
        Self {
            diff: FileDiff {
                is_generated: is_generated(&path),
                path,
                old_path: None,
                status,
                mode: None,
                hunks: Vec::new(),
                is_binary: false,
            },
            old_mode: None,
            awaits_old_side,
        }
    }

    /// The file that a `diff --git` line with these `names` opens.
    fn from_git_header(names: &str) -> Self {
        Self::new(git_header_path(names), FileStatus::Modified, true)
    }

    /// The file that a header naming `src` and `dst` opens. `None` when
    /// neither side names one.
    fn from_plain_header(src: &str, dst: &str) -> Option<Self> {
        let (path, status) = plain_header_file(src, dst);
        Some(Self::new(path?, status, false))
    }

    /// Read the `src` of the `--- ` line that a `diff --git` line announced.
    fn read_old_side(&mut self, src: &str) {
        if src == "/dev/null" {
            self.diff.status = FileStatus::Added;
        } else if let Some(old) =
            header_path(src).and_then(|p| p.strip_prefix(b"a/").map(path_from_bytes))
        {
            // The old side's own path. It differs from the new one in a
            // rename, and in a pair of files or directories outside
            // git, where each side's path starts at its own root.
            if self.diff.path != old {
                self.diff.old_path.get_or_insert(old);
            }
        }
    }

    /// Read `line` when it is one of a file's header lines; whether it was.
    fn read_header(&mut self, line: &str) -> bool {
        let diff = &mut self.diff;
        // An empty or a binary file has no `--- ` line, so only these two
        // tell that it is new or gone.
        if line.starts_with("new file mode ") {
            diff.status = FileStatus::Added;
        } else if line.starts_with("deleted file mode ") {
            diff.status = FileStatus::Deleted;
        } else if let Some(old) = line.strip_prefix("old mode ") {
            self.old_mode = file_mode(old);
        } else if let Some(new) = line.strip_prefix("new mode ") {
            let sides = self.old_mode.take().zip(file_mode(new));
            diff.mode = sides.map(|(old, new)| ModeChange { old, new });
        } else if let Some(from) = line.strip_prefix("rename from ") {
            diff.status = FileStatus::Renamed;
            diff.old_path = Some(path_from_bytes(&name(from)));
        } else if let Some(from) = line.strip_prefix("copy from ") {
            diff.status = FileStatus::Copied;
            diff.old_path = Some(path_from_bytes(&name(from)));
        } else if line == "GIT binary patch" {
            // `git diff --binary` writes the file's bytes instead of naming it.
            diff.is_binary = true;
        } else if let Some(dst) = line.strip_prefix("+++ ") {
            // The path itself came with the line that opened the file.
            if dst == "/dev/null" {
                diff.status = FileStatus::Deleted;
            }
        } else {
            return false;
        }
        true
    }
}

/// A hunk whose lines are being read.
struct OpenHunk {
    hunk: Hunk,
    /// The old and the new number of its next line.
    old_line: u32,
    new_line: u32,
    /// Old and new lines its header says are still to come. While any are, a
    /// line is the hunk's even when it looks like a header: a removed `-- x`
    /// (an SQL or Lua comment) reads `--- x`.
    old_left: u32,
    new_left: u32,
}

impl OpenHunk {
    /// The hunk that a line `@@ ` and then `ranges` opens. `None` when its
    /// start lines cannot be read.
    fn from_header(ranges: &str) -> Option<Self> {
        let (old_start, old_count, new_start, new_count) = parse_hunk_header(ranges)?;
        Some(Self {
            hunk: Hunk {
                old_start,
                old_count,
                new_start,
                new_count,
                lines: Vec::new(),
            },
            old_line: old_start,
            new_line: new_start,
            old_left: old_count,
            new_left: new_count,
        })
    }

    fn expects_lines(&self) -> bool {
        self.old_left > 0 || self.new_left > 0
    }

    /// Read `line`, one the header counted; whether it was the hunk's. When
    /// it was not, the header counted wrong and expects no more.
    fn read_counted(&mut self, line: &str) -> bool {
        if line.is_empty() {
            // A blank context line whose space was stripped.
            self.push(DiffLineKind::Context, "");
            return true;
        }
        let is_own = self.read(line);
        if !is_own {
            self.old_left = 0;
            self.new_left = 0;
        }
        is_own
    }

    /// Read `line` when it is marked as a hunk's; whether it was.
    fn read(&mut self, line: &str) -> bool {
        let kind = match line.as_bytes().first() {
            Some(b'+') => DiffLineKind::Added,
            Some(b'-') => DiffLineKind::Removed,
            Some(b' ') => DiffLineKind::Context,
            // `\ No newline at end of file`.
            Some(b'\\') => return true,
            _ => return false,
        };
        self.push(kind, &line[1..]);
        true
    }

    fn push(&mut self, kind: DiffLineKind, content: &str) {
        let line = if kind == DiffLineKind::Removed {
            self.old_line
        } else {
            self.new_line
        };
        self.hunk.lines.push(DiffLine {
            kind,
            line,
            content: content.to_owned(),
        });
        if kind != DiffLineKind::Added {
            self.old_line += 1;
            self.old_left = self.old_left.saturating_sub(1);
        }
        if kind != DiffLineKind::Removed {
            self.new_line += 1;
            self.new_left = self.new_left.saturating_sub(1);
        }
    }
}

/// The file mode a header line gives, which git writes in octal.
fn file_mode(text: &str) -> Option<u32> {
    u32::from_str_radix(text, 8).ok()
}

/// The two names in a line `Binary files <old> and <new> differ`. The names
/// of one file in two folders hold as many ` and ` as each other, so the
/// middle one stands between them.
fn binary_names(line: &str) -> Option<(&str, &str)> {
    const AND: &str = " and ";
    let names = line
        .strip_prefix("Binary files ")?
        .strip_suffix(" differ")?;
    let mut between = names.match_indices(AND);
    let (at, _) = between.nth(names.matches(AND).count() / 2)?;
    Some((&names[..at], &names[at + AND.len()..]))
}

/// The path and status of a file that a header naming `src` and `dst`
/// starts. When both sides carry the `a/` and `b/` prefixes, they are
/// dropped, as git drops its own.
fn plain_header_file(src: &str, dst: &str) -> (Option<PathBuf>, FileStatus) {
    let (old, new) = (header_path(src), header_path(dst));
    let status = match (&old, &new) {
        (None, _) => FileStatus::Added,
        (_, None) => FileStatus::Deleted,
        _ => FileStatus::Modified,
    };
    let prefixed = old.as_deref().is_none_or(|p| p.starts_with(b"a/"))
        && new.as_deref().is_none_or(|p| p.starts_with(b"b/"));
    let path = new
        .or(old)
        .map(|p| path_from_bytes(if prefixed { &p[2..] } else { &p }));
    (path, status)
}

/// The new side's path in the rest of a `diff --git a/<old> b/<new>` line,
/// without its `b/`. Either name may be quoted. A quoted name ends at its
/// closing quote, and a plain one holds no `"`, so a ` "` after a plain old
/// name starts a quoted new one. Two plain names are split at the last
/// ` b/`: a space is no reason to quote, so a name may hold one, and this
/// line alone cannot tell where such a name ends.
fn git_header_path(rest: &str) -> PathBuf {
    let quoted_new = match unquote(rest) {
        Some((_, after)) => Some(after.strip_prefix(' ').unwrap_or(after)),
        None => rest.find(" \"").map(|at| &rest[at + 1..]),
    };
    if let Some(new) = quoted_new {
        let new = name(new);
        return path_from_bytes(new.strip_prefix(b"b/").unwrap_or(&new));
    }
    let new = rest.rfind(" b/").map_or_else(
        || rest.strip_prefix("a/").unwrap_or(rest),
        |at| &rest[at + 3..],
    );
    path_from_bytes(new.as_bytes())
}

/// The name a `--- ` or `+++ ` header gives: the text before the tab that
/// may start a timestamp, or `None` for `/dev/null`. A quoted name holds
/// no tab, so the tab ends it too.
fn header_path(header: &str) -> Option<Cow<'_, [u8]>> {
    let path = header.split_once('\t').map_or(header, |(p, _)| p);
    (path != "/dev/null").then(|| name(path))
}

/// The bytes of a name a header gives: unquoted when the whole text is one
/// quoted name, else the text as it stands, as git reads it too.
fn name(text: &str) -> Cow<'_, [u8]> {
    match unquote(text) {
        Some((name, "")) => Cow::Owned(name),
        _ => Cow::Borrowed(text.as_bytes()),
    }
}

/// The quoted name `text` starts with, and the text after its closing
/// quote. Git quotes a name that holds a control character, a `"` or a `\`,
/// and, unless `core.quotePath` is false, a byte above 0x7f. Inside the
/// quotes it escapes as C does: `\a \b \t \n \v \f \r \" \\`, and three octal
/// digits for any other byte. `None` when `text` does not start with a
/// well-formed quoted name.
fn unquote(text: &str) -> Option<(Vec<u8>, &str)> {
    let body = text.strip_prefix('"')?;
    let mut bytes = body.bytes();
    let mut unquoted = Vec::new();
    loop {
        match bytes.next()? {
            b'"' => return Some((unquoted, &body[body.len() - bytes.len()..])),
            b'\\' => unquoted.push(unescape(&mut bytes)?),
            byte => unquoted.push(byte),
        }
    }
}

/// The byte the escape after a `\` stands for, or `None` for an escape git
/// never writes.
fn unescape(bytes: &mut std::str::Bytes<'_>) -> Option<u8> {
    let byte = match bytes.next()? {
        b'a' => 0x07,
        b'b' => 0x08,
        b't' => b'\t',
        b'n' => b'\n',
        b'v' => 0x0b,
        b'f' => 0x0c,
        b'r' => b'\r',
        escaped @ (b'"' | b'\\') => escaped,
        lead @ b'0'..=b'3' => {
            let mut digit = || {
                bytes
                    .next()
                    .filter(|d| (b'0'..=b'7').contains(d))
                    .map(|d| d - b'0')
            };
            ((lead - b'0') << 6) | (digit()? << 3) | digit()?
        }
        _ => return None,
    };
    Some(byte)
}

/// The path a name's bytes spell. A Unix path is bytes, so a name that is
/// not UTF-8 keeps them.
#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// The path a name's bytes spell. Git on Windows names files in UTF-8, so
/// a name that is not UTF-8 names no file there.
#[cfg(not(unix))]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: git on Windows names files in UTF-8"
)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// Parse `@@ -old_start[,old_count] +new_start[,new_count] @@ ...` and return
/// `(old_start, old_count, new_start, new_count)`, or `None` when either
/// start line fails to parse (malformed hunk — skip it instead of defaulting to 0).
fn parse_hunk_header(rest: &str) -> Option<(u32, u32, u32, u32)> {
    // `rest` is everything after the opening `@@ `, e.g.:
    //   `-3,7 +3,8 @@ fn foo()`
    // Find the closing `@@` to isolate the range part.
    let range_part = rest
        .find(" @@")
        .map_or_else(|| rest.trim_end_matches('@').trim(), |pos| &rest[..pos]);

    let mut parts = range_part.split_whitespace();
    let old_spec = parts.next()?;
    let new_spec = parts.next()?;

    let (old_start, old_count) = parse_range_spec(old_spec.trim_start_matches('-'))?;
    let (new_start, new_count) = parse_range_spec(new_spec.trim_start_matches('+'))?;

    Some((old_start, old_count, new_start, new_count))
}

/// Parse `start` or `start,count`.
///
/// Returns `None` when the start cannot be parsed (malformed spec — the
/// caller skips the hunk rather than mis-bucketing lines at line 0).
/// Count defaults to 1 when omitted or unparseable.
fn parse_range_spec(spec: &str) -> Option<(u32, u32)> {
    if let Some((s, c)) = spec.split_once(',') {
        let start = s.parse().ok()?;
        let count = c.parse().unwrap_or(1);
        Some((start, count))
    } else {
        let start = spec.parse().ok()?;
        Some((start, 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_basic_modified_file() {
        let raw = "\
diff --git a/src/main.rs b/src/main.rs
index abc..def 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,4 @@
 fn main() {
-    println!(\"hello\");
+    println!(\"world\");
+    println!(\"extra\");
 }
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let f = &diffs[0];
        assert_eq!(f.path, PathBuf::from("src/main.rs"));
        assert_eq!(f.status, FileStatus::Modified);
        assert_eq!(f.hunks.len(), 1);
        let h = &f.hunks[0];
        assert_eq!(h.old_start, 1);
        assert_eq!(h.old_count, 3);
        assert_eq!(h.new_start, 1);
        assert_eq!(h.new_count, 4);
        assert_eq!(h.lines[0].kind, DiffLineKind::Context);
        assert_eq!(h.lines[1].kind, DiffLineKind::Removed);
        assert_eq!(h.lines[2].kind, DiffLineKind::Added);
        assert_eq!(h.lines[3].kind, DiffLineKind::Added);
        assert_eq!(h.lines[4].kind, DiffLineKind::Context);
    }

    #[test]
    fn test_added_file() {
        let raw = "\
diff --git a/new.rs b/new.rs
new file mode 100644
--- /dev/null
+++ b/new.rs
@@ -0,0 +1,2 @@
+fn new() {}
+fn other() {}
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let f = &diffs[0];
        assert_eq!(f.status, FileStatus::Added);
        assert!(
            f.hunks[0]
                .lines
                .iter()
                .all(|l| l.kind == DiffLineKind::Added)
        );
    }

    #[test]
    fn test_deleted_file() {
        let raw = "\
diff --git a/old.rs b/old.rs
deleted file mode 100644
--- a/old.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-fn gone() {}
-fn also_gone() {}
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let f = &diffs[0];
        assert_eq!(f.status, FileStatus::Deleted);
        assert!(
            f.hunks[0]
                .lines
                .iter()
                .all(|l| l.kind == DiffLineKind::Removed)
        );
    }

    #[test]
    fn test_renamed_file() {
        let raw = "\
diff --git a/old_name.rs b/new_name.rs
similarity index 95%
rename from old_name.rs
rename to new_name.rs
--- a/old_name.rs
+++ b/new_name.rs
@@ -1 +1 @@
-fn old() {}
+fn new() {}
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let f = &diffs[0];
        assert_eq!(f.status, FileStatus::Renamed);
        assert_eq!(f.old_path, Some(PathBuf::from("old_name.rs")));
        assert_eq!(f.path, PathBuf::from("new_name.rs"));
    }

    /// A file whose patch holds no line still says what happened to it: a
    /// new or deleted file that is empty or binary, a rename, a copy, a
    /// change of mode, and a binary file whose bytes the patch holds.
    #[test]
    fn a_file_without_hunks_keeps_what_happened_to_it() {
        use FileStatus::{Added, Copied, Deleted, Modified, Renamed};
        let runs = ModeChange {
            old: 0o100_644,
            new: 0o100_755,
        };
        for (headers, status, mode, is_binary) in [
            (
                "new file mode 100644\nindex 0000000..e69de29\n",
                Added,
                None,
                false,
            ),
            (
                "deleted file mode 100644\nindex e69de29..0000000\n",
                Deleted,
                None,
                false,
            ),
            (
                "new file mode 100644\nindex 0000000..1b\nBinary files /dev/null and b/f differ\n",
                Added,
                None,
                true,
            ),
            (
                "old mode 100644\nnew mode 100755\n",
                Modified,
                Some(runs),
                false,
            ),
            (
                "old mode 100644\nnew mode 100755\nsimilarity index 100%\nrename from e\nrename to f\n",
                Renamed,
                Some(runs),
                false,
            ),
            (
                "similarity index 100%\ncopy from e\ncopy to f\n",
                Copied,
                None,
                false,
            ),
            (
                "index 1b..2c 100644\nGIT binary patch\nliteral 4\nLcmZQzWMT#Y01f~L\n\nliteral 0\nHcmV?d00001\n\n",
                Modified,
                None,
                true,
            ),
        ] {
            let raw = format!("diff --git a/f b/f\n{headers}diff --git a/g b/g\n");
            let files = parse_unified_diff(&raw);
            let read: Vec<_> = files
                .iter()
                .map(|f| (f.status, f.mode, f.is_binary))
                .collect();
            let plain = (Modified, None, false);
            assert_eq!(read, [(status, mode, is_binary), plain], "{raw}");
            let from = matches!(status, Renamed | Copied).then(|| PathBuf::from("e"));
            assert_eq!(files[0].old_path, from, "{raw}");
        }
    }

    /// A pair of directories outside git names each side's file from its
    /// own root, so the old side keeps its own path (#364).
    #[test]
    fn a_file_pair_keeps_the_old_side_s_path() {
        let raw = "\
diff --git a/d1/x.rs b/d2/x.rs
index 1b39008..846ab66 100644
--- a/d1/x.rs
+++ b/d2/x.rs
@@ -1 +1 @@
-fn a() { 1 }
+fn a() { 2 }
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].status, FileStatus::Modified);
        assert_eq!(diffs[0].old_path, Some(PathBuf::from("d1/x.rs")));
        assert_eq!(diffs[0].path, PathBuf::from("d2/x.rs"));
    }

    #[test]
    fn test_binary_file() {
        let raw = "\
diff --git a/image.png b/image.png
index abc..def 100644
Binary files a/image.png and b/image.png differ
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let f = &diffs[0];
        assert!(f.is_binary);
        assert!(f.hunks.is_empty());
    }

    #[test]
    fn test_multi_file_diff() {
        let raw = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1 +1 @@
-old a
+new a
diff --git a/b.rs b/b.rs
--- a/b.rs
+++ b/b.rs
@@ -1 +1 @@
-old b
+new b
diff --git a/c.rs b/c.rs
--- a/c.rs
+++ b/c.rs
@@ -1 +1 @@
-old c
+new c
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 3);
        let paths: Vec<_> = diffs.iter().map(|d| d.path.to_str().unwrap()).collect();
        assert!(paths.contains(&"a.rs"));
        assert!(paths.contains(&"b.rs"));
        assert!(paths.contains(&"c.rs"));
    }

    #[test]
    fn test_multiple_hunks() {
        let raw = "\
diff --git a/foo.rs b/foo.rs
--- a/foo.rs
+++ b/foo.rs
@@ -1,3 +1,3 @@
 ctx
-old1
+new1
 ctx
@@ -10,3 +10,3 @@
 ctx
-old2
+new2
 ctx
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let f = &diffs[0];
        assert_eq!(f.hunks.len(), 2);
        assert_eq!(f.hunks[0].old_start, 1);
        assert_eq!(f.hunks[0].old_count, 3);
        assert_eq!(f.hunks[1].old_start, 10);
        assert_eq!(f.hunks[1].old_count, 3);
    }

    #[test]
    fn lines_carry_their_file_line_numbers() {
        use DiffLineKind::{Added, Context, Removed};
        let raw = "\
diff --git a/foo.rs b/foo.rs
--- a/foo.rs
+++ b/foo.rs
@@ -10,4 +20,4 @@
 ctx
-old1
-old2
+new1
+new2
 ctx
";
        let diffs = parse_unified_diff(raw);
        let numbered: Vec<(DiffLineKind, u32)> = diffs[0].hunks[0]
            .lines
            .iter()
            .map(|l| (l.kind, l.line))
            .collect();
        assert_eq!(
            numbered,
            vec![
                (Context, 20),
                (Removed, 11),
                (Removed, 12),
                (Added, 21),
                (Added, 22),
                (Context, 23),
            ]
        );
    }

    #[test]
    fn test_empty_input() {
        let diffs = parse_unified_diff("");
        assert!(diffs.is_empty());
    }

    #[test]
    fn test_hunk_omitted_count() {
        // `@@ -5 +5 @@` — no comma → count defaults to 1
        let raw = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -5 +5 @@
-removed
+added
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let h = &diffs[0].hunks[0];
        assert_eq!(h.old_start, 5);
        assert_eq!(h.old_count, 1);
        assert_eq!(h.new_start, 5);
        assert_eq!(h.new_count, 1);
    }

    #[test]
    fn test_no_newline_marker_skipped() {
        let raw = "\
diff --git a/y.rs b/y.rs
--- a/y.rs
+++ b/y.rs
@@ -1,2 +1,2 @@
-old
\\ No newline at end of file
+new
\\ No newline at end of file
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let lines = &diffs[0].hunks[0].lines;
        // Only the actual diff lines, no backslash marker.
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].kind, DiffLineKind::Removed);
        assert_eq!(lines[1].kind, DiffLineKind::Added);
        assert!(lines.iter().all(|l| !l.content.starts_with('\\')));
    }

    #[test]
    fn test_generated_file() {
        let raw = "\
diff --git a/package-lock.json b/package-lock.json
--- a/package-lock.json
+++ b/package-lock.json
@@ -1 +1 @@
-{}
+{ \"version\": 2 }
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        assert!(diffs[0].is_generated);
    }

    #[test]
    fn test_context_lines() {
        let raw = "\
diff --git a/ctx.rs b/ctx.rs
--- a/ctx.rs
+++ b/ctx.rs
@@ -1,3 +1,3 @@
 before
-old
+new
 after
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let lines = &diffs[0].hunks[0].lines;
        assert_eq!(lines[0].kind, DiffLineKind::Context);
        assert_eq!(lines[0].content, "before");
        assert_eq!(lines[3].kind, DiffLineKind::Context);
        assert_eq!(lines[3].content, "after");
    }

    #[test]
    fn test_hunk_trailing_context() {
        let raw = "\
diff --git a/lib.rs b/lib.rs
--- a/lib.rs
+++ b/lib.rs
@@ -10,3 +10,3 @@ fn my_function() {
 ctx
-old
+new
 ctx
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let h = &diffs[0].hunks[0];
        // Ranges parsed correctly regardless of trailing `fn my_function() {`
        assert_eq!(h.old_start, 10);
        assert_eq!(h.old_count, 3);
        assert_eq!(h.new_start, 10);
        assert_eq!(h.new_count, 3);
        assert_eq!(h.lines.len(), 4);
    }

    #[test]
    fn test_malformed_hunk_skipped() {
        // A hunk header with a non-numeric start must be skipped entirely
        // rather than defaulting to line 0, which would mis-bucket diff lines.
        let raw = "\
diff --git a/z.rs b/z.rs
--- a/z.rs
+++ b/z.rs
@@ -abc,3 +def,3 @@
-old
+new
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        // Malformed hunk must be dropped rather than producing a hunk at line 0.
        assert!(
            diffs[0].hunks.is_empty(),
            "malformed hunk header must be skipped, got {:?}",
            diffs[0].hunks
        );
    }

    #[test]
    fn hunk_lines_that_look_like_file_headers_are_content() {
        // A removed SQL or Lua comment `-- x` reads `--- x` in the patch, and
        // an added `++ x` reads `+++ x`. Inside a hunk they are lines, so the
        // hunk keeps them and the old line numbers after them stay right.
        let raw = "\
diff --git a/q.sql b/q.sql
--- a/q.sql
+++ b/q.sql
@@ -1,4 +1,4 @@
 SELECT 1;
--- old comment
+++ new counter
 SELECT 2;
-SELECT 3;
+SELECT 4;
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].status, FileStatus::Modified);
        let lines: Vec<(DiffLineKind, u32, &str)> = diffs[0].hunks[0]
            .lines
            .iter()
            .map(|l| (l.kind, l.line, l.content.as_str()))
            .collect();
        assert_eq!(
            lines,
            [
                (DiffLineKind::Context, 1, "SELECT 1;"),
                (DiffLineKind::Removed, 2, "-- old comment"),
                (DiffLineKind::Added, 2, "++ new counter"),
                (DiffLineKind::Context, 3, "SELECT 2;"),
                (DiffLineKind::Removed, 4, "SELECT 3;"),
                (DiffLineKind::Added, 4, "SELECT 4;"),
            ]
        );
    }

    #[test]
    fn a_plain_unified_diff_is_read() {
        // `diff -u o.rs n.rs` writes no `diff --git` line, and a tab and a
        // timestamp follow each path.
        let raw = "\
--- o.rs\t2026-11-11 21:48:12
+++ n.rs\t2026-11-11 21:48:12
@@ -1,3 +1,3 @@
 fn a() {
-    1;
+    2;
 }
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].path, PathBuf::from("n.rs"));
        assert_eq!(diffs[0].old_path, None);
        assert_eq!(diffs[0].status, FileStatus::Modified);
        let lines: Vec<(DiffLineKind, u32, &str)> = diffs[0].hunks[0]
            .lines
            .iter()
            .map(|l| (l.kind, l.line, l.content.as_str()))
            .collect();
        assert_eq!(
            lines,
            [
                (DiffLineKind::Context, 1, "fn a() {"),
                (DiffLineKind::Removed, 2, "    1;"),
                (DiffLineKind::Added, 2, "    2;"),
                (DiffLineKind::Context, 3, "}"),
            ]
        );
    }

    /// `diff -ru` gives a binary file one line and no header.
    #[test]
    fn a_binary_file_of_a_plain_diff_is_a_file_of_its_own() {
        let raw = "\
diff -ru old/a.rs new/a.rs
--- old/a.rs\t2026-11-11 21:48:12
+++ new/a.rs\t2026-11-11 21:48:13
@@ -1 +1 @@
-fn one() {}
+fn uno() {}
Binary files old/logo.png and new/logo.png differ
Binary files old/salt and pepper.png and new/salt and pepper.png differ
diff --git a/icon.png b/icon.png
index 111..222 100644
Binary files a/icon.png and b/icon.png differ
Binary files a/last.png and b/last.png differ
";
        let files = parse_unified_diff(raw);
        let read: Vec<_> = files
            .iter()
            .map(|f| (f.path.to_str().unwrap(), f.is_binary, f.hunks.len()))
            .collect();
        assert_eq!(
            read,
            [
                ("new/a.rs", false, 1),
                ("new/logo.png", true, 0),
                ("new/salt and pepper.png", true, 0),
                ("icon.png", true, 0),
                ("last.png", true, 0),
            ]
        );
    }

    #[test]
    fn each_plain_header_pair_starts_a_file() {
        // `diff -ruN a b` names both trees, so the paths lose `a/` and `b/`
        // as git's do; `/dev/null` marks an added or a deleted file.
        let raw = "\
diff -ruN a/one.rs b/one.rs
--- a/one.rs\t2026-11-11 21:48:12
+++ b/one.rs\t2026-11-11 21:48:13
@@ -1 +1 @@
-fn one() {}
+fn uno() {}
--- /dev/null
+++ b/two.rs
@@ -0,0 +1 @@
+fn two() {}
--- a/three.rs
+++ /dev/null
@@ -1 +0,0 @@
-fn three() {}
";
        let diffs = parse_unified_diff(raw);
        let files: Vec<(&Path, FileStatus, usize)> = diffs
            .iter()
            .map(|d| (d.path.as_path(), d.status, d.hunks[0].lines.len()))
            .collect();
        assert_eq!(
            files,
            [
                (Path::new("one.rs"), FileStatus::Modified, 2),
                (Path::new("two.rs"), FileStatus::Added, 1),
                (Path::new("three.rs"), FileStatus::Deleted, 1),
            ]
        );
    }

    #[test]
    fn a_plain_header_keeps_paths_that_do_not_pair_as_a_and_b() {
        // Only the `a/` `b/` pair is a prefix; a real `b/` directory stays.
        let raw = "\
--- b/x.rs.orig
+++ b/x.rs
@@ -1 +1 @@
-fn x() {}
+fn y() {}
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].path, PathBuf::from("b/x.rs"));
    }

    #[test]
    fn a_hunk_no_header_names_is_not_given_to_the_next_file() {
        let raw = "\
@@ -1 +1 @@
-stray
+hunk
diff --git a/k.rs b/k.rs
--- a/k.rs
+++ b/k.rs
@@ -1 +1 @@
-fn k() {}
+fn q() {}
";
        let diffs = parse_unified_diff(raw);
        assert_eq!(diffs.len(), 1);
        let contents: Vec<&str> = diffs[0]
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .map(|l| l.content.as_str())
            .collect();
        assert_eq!(contents, ["fn k() {}", "fn q() {}"]);
    }

    /// A path's bytes, with every byte outside printable ASCII escaped, so
    /// a failed comparison shows the name.
    fn bytes(path: &Path) -> String {
        escaped(path.as_os_str().as_encoded_bytes())
    }

    fn escaped(bytes: &[u8]) -> String {
        bytes.escape_ascii().to_string()
    }

    /// Git quotes a name that holds a control character, a `"` or a `\`, and
    /// escapes it as C does (#414). Each header form reads the name itself.
    #[test]
    fn every_header_reads_a_quoted_name_as_the_name_it_quotes() {
        let mut names: Vec<(&str, &[u8])> = vec![
            (r"evil\nname.rs", b"evil\nname.rs"),
            (r"tab\there.rs", b"tab\there.rs"),
            (r#"q\"x.rs"#, b"q\"x.rs"),
            (r"C:\\Temp\\a.rs", br"C:\Temp\a.rs"),
            (r"caf\303\251.rs", "café.rs".as_bytes()),
            (
                r#"all\a\b\t\n\v\f\r\"\\\001\177.rs"#,
                b"all\x07\x08\t\n\x0b\x0c\r\"\\\x01\x7f.rs",
            ),
        ];
        // A name that is not UTF-8 keeps its bytes where a path is bytes.
        // Git on Windows names files in UTF-8, so it never writes one there.
        if cfg!(unix) {
            names.push((r"\377.rs", b"\xff.rs"));
        }
        let hunk = "@@ -1 +1 @@\n-fn a() {}\n+fn b() {}\n";
        for (quoted, name) in names {
            let in_dir = |dir: &str| [dir.as_bytes(), name].concat();
            let forms = [
                (
                    format!(
                        "diff --git \"a/{quoted}\" \"b/{quoted}\"\n--- \"a/{quoted}\"\n+++ \"b/{quoted}\"\n{hunk}"
                    ),
                    name.to_vec(),
                    None,
                    FileStatus::Modified,
                ),
                (
                    format!(
                        "diff --git \"a/{quoted}\" \"b/{quoted}\"\nnew file mode 100644\n--- /dev/null\n+++ \"b/{quoted}\"\n@@ -0,0 +1 @@\n+fn b() {{}}\n"
                    ),
                    name.to_vec(),
                    None,
                    FileStatus::Added,
                ),
                (
                    format!(
                        "diff --git a/old.rs \"b/{quoted}\"\nsimilarity index 100%\nrename from old.rs\nrename to \"{quoted}\"\n"
                    ),
                    name.to_vec(),
                    Some(b"old.rs".to_vec()),
                    FileStatus::Renamed,
                ),
                (
                    format!(
                        "diff --git \"a/{quoted}\" b/new.rs\nsimilarity index 100%\nrename from \"{quoted}\"\nrename to new.rs\n"
                    ),
                    b"new.rs".to_vec(),
                    Some(name.to_vec()),
                    FileStatus::Renamed,
                ),
                (
                    format!(
                        "diff --git \"a/d1/{quoted}\" \"b/d2/{quoted}\"\n--- \"a/d1/{quoted}\"\n+++ \"b/d2/{quoted}\"\n{hunk}"
                    ),
                    in_dir("d2/"),
                    Some(in_dir("d1/")),
                    FileStatus::Modified,
                ),
                (
                    format!(
                        "diff --git \"a/{quoted}\" \"b/{quoted}\"\nindex abc..def 100644\nBinary files \"a/{quoted}\" and \"b/{quoted}\" differ\n"
                    ),
                    name.to_vec(),
                    None,
                    FileStatus::Modified,
                ),
                (
                    format!(
                        "--- \"o/{quoted}\"\t2026-11-11 21:48:12\n+++ \"n/{quoted}\"\t2026-11-11 21:48:12\n{hunk}"
                    ),
                    in_dir("n/"),
                    None,
                    FileStatus::Modified,
                ),
                (
                    format!("--- \"a/{quoted}\"\n+++ \"b/{quoted}\"\n{hunk}"),
                    name.to_vec(),
                    None,
                    FileStatus::Modified,
                ),
            ];
            for (raw, path, old_path, status) in forms {
                let diffs = parse_unified_diff(&raw);
                let read: Vec<(String, Option<String>, FileStatus)> = diffs
                    .iter()
                    .map(|d| (bytes(&d.path), d.old_path.as_deref().map(bytes), d.status))
                    .collect();
                assert_eq!(
                    read,
                    [(escaped(&path), old_path.as_deref().map(escaped), status)],
                    "{raw}"
                );
            }
        }
    }

    /// Text that only starts like a quoted name is a plain name, as git
    /// reads it: an escape git never writes, or no closing quote.
    #[test]
    fn a_name_that_is_not_well_quoted_is_read_as_it_stands() {
        for name in [r#""bad\qescape.rs""#, r#""open.rs"#, r#""\4xx.rs""#] {
            let raw = format!("--- {name}\n+++ {name}\n@@ -1 +1 @@\n-a\n+b\n");
            let diffs = parse_unified_diff(&raw);
            assert_eq!(diffs.len(), 1, "{raw}");
            assert_eq!(bytes(&diffs[0].path), escaped(name.as_bytes()), "{raw}");
        }
    }
}
