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
            self.read_sides(src, rest);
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

    /// Read a `--- src` line with the `+++ dst` line after it: the sides of
    /// the file a `diff --git` line opened, or, when a hunk follows, the start
    /// of a file without one, as `diff -u` writes it.
    fn read_sides(&mut self, src: &str, rest: &mut Lines) {
        let mut ahead = rest.clone();
        let Some(dst) = ahead.next().and_then(|line| line.strip_prefix("+++ ")) else {
            return;
        };
        if self.ends_git_header() {
            if let Some(file) = &mut self.file {
                file.read_sides(src, dst);
            }
        } else if ahead.next().is_some_and(|line| line.starts_with("@@ ")) {
            self.start_file(OpenFile::from_plain_header(src, dst));
        }
        rest.next();
    }

    /// Whether the line being read names the file that a `diff --git` line
    /// opened. Only the first that could does.
    fn ends_git_header(&mut self) -> bool {
        let file = self.file.as_mut();
        file.is_some_and(|f| std::mem::take(&mut f.awaits_sides))
    }

    /// Read the line that the binary files `src` and `dst` differ: it is of
    /// the file a `diff --git` line opened, or the whole of a file without one.
    fn read_binary(&mut self, src: &str, dst: &str) {
        if !self.ends_git_header() {
            self.start_file(OpenFile::from_plain_header(src, dst));
        } else if let Some(file) = &mut self.file {
            file.read_sides(src, dst);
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
    /// A `diff --git` line opened the file, and the lines that name its two
    /// sides again, or the one line of a binary file, have not come yet.
    awaits_sides: bool,
}

impl OpenFile {
    fn new(path: PathBuf, status: FileStatus, awaits_sides: bool) -> Self {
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
            awaits_sides,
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

    /// Read the sides `src` and `dst` that a `diff --git` line announced.
    fn read_sides(&mut self, src: &str, dst: &str) {
        let (old, new) = match (header_path(src), header_path(dst)) {
            (Some(old), Some(new)) => (old, new),
            (None, _) => return self.diff.status = FileStatus::Added,
            (_, None) => return self.diff.status = FileStatus::Deleted,
        };
        // The lines of a rename or a copy named both sides without a prefix.
        if matches!(self.diff.status, FileStatus::Renamed | FileStatus::Copied) {
            return;
        }
        // The two sides differ in a pair of files or directories outside
        // git, where each side's path starts at its own root.
        let (old, new) = without_prefixes(&old, &new);
        self.diff.old_path = (old != new).then(|| path_from_bytes(old));
        self.set_path(path_from_bytes(new));
    }

    fn set_path(&mut self, path: PathBuf) {
        self.diff.is_generated = is_generated(&path);
        self.diff.path = path;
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
        } else if let Some(to) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            self.set_path(path_from_bytes(&name(to)));
        } else if line == "GIT binary patch" {
            // `git diff --binary` writes the file's bytes instead of naming it.
            diff.is_binary = true;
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
/// starts, without a prefix. One side alone cannot show that its first folder
/// is a prefix, so there only the common `a/` and `b/` are taken for one.
fn plain_header_file(src: &str, dst: &str) -> (Option<PathBuf>, FileStatus) {
    let (old, new) = (header_path(src), header_path(dst));
    match (old.as_deref(), new.as_deref()) {
        (Some(old), Some(new)) => {
            let (_, path) = without_prefixes(old, new);
            (Some(path_from_bytes(path)), FileStatus::Modified)
        }
        (Some(old), None) => {
            let path = old.strip_prefix(b"a/").unwrap_or(old);
            (Some(path_from_bytes(path)), FileStatus::Deleted)
        }
        (None, new) => {
            let path = new.map(|new| new.strip_prefix(b"b/").unwrap_or(new));
            (path.map(path_from_bytes), FileStatus::Added)
        }
    }
}

/// What git puts before the old and the new path: `a/` and `b/`, or with
/// `diff.mnemonicPrefix` a letter for each thing compared: the (i)ndex, the
/// (w)ork tree, a (c)ommit, an (o)bject, or the first and second file of a
/// pair outside git. `git diff -R` swaps the two, and `diff.noprefix` leaves
/// them out.
const PREFIXES: [(&[u8], &[u8]); 6] = [
    (b"a/", b"b/"),
    (b"i/", b"w/"),
    (b"c/", b"i/"),
    (b"c/", b"w/"),
    (b"o/", b"w/"),
    (b"1/", b"2/"),
];

/// Whether `old` and `new` start with a pair of [`PREFIXES`].
fn carry_prefixes(old: &[u8], new: &[u8]) -> bool {
    let starts = |one, other| old.starts_with(one) && new.starts_with(other);
    PREFIXES
        .iter()
        .any(|&(one, other)| starts(one, other) || starts(other, one))
}

/// The paths of two sides without their prefixes, when both carry one. A
/// folder of the project may be named `a` or `i`: written without prefixes,
/// both sides start with it alike, and it stays.
fn without_prefixes<'a>(old: &'a [u8], new: &'a [u8]) -> (&'a [u8], &'a [u8]) {
    if carry_prefixes(old, new) {
        (&old[2..], &new[2..])
    } else {
        (old, new)
    }
}

/// The new side's path in the rest of a `diff --git <old> <new>` line. When
/// the two names differ in more than their prefixes, the lines after this one
/// name both sides again, but for a file of a pair outside git that is empty
/// or changed its mode alone.
fn git_header_path(rest: &str) -> PathBuf {
    let (old, new) = git_header_names(rest);
    let (_, path) = without_prefixes(&old, &new);
    path_from_bytes(path)
}

/// The two names in the rest of a `diff --git <old> <new>` line. Either may
/// be quoted. A quoted name ends at its closing quote, and a plain one holds
/// no `"`, so a ` "` after a plain old name starts a quoted new one. A space
/// is no reason to quote, so two plain names are split where both halves name
/// one file, else at the last space with a prefix on both sides of it.
fn git_header_names(rest: &str) -> (Cow<'_, [u8]>, Cow<'_, [u8]>) {
    if let Some((old, after)) = unquote(rest) {
        return (
            Cow::Owned(old),
            name(after.strip_prefix(' ').unwrap_or(after)),
        );
    }
    if let Some((old, _)) = rest.split_once(" \"") {
        return (Cow::Borrowed(old.as_bytes()), name(&rest[old.len() + 1..]));
    }
    let mut splits = rest
        .match_indices(' ')
        .map(|(at, _)| (&rest.as_bytes()[..at], &rest.as_bytes()[at + 1..]));
    let one_file = splits.clone().find(|(old, new)| {
        let (old, new) = without_prefixes(old, new);
        old == new
    });
    let (old, new) = one_file
        .or_else(|| splits.rfind(|(old, new)| carry_prefixes(old, new)))
        .unwrap_or((rest.as_bytes(), rest.as_bytes()));
    (Cow::Borrowed(old), Cow::Borrowed(new))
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
mod tests;
