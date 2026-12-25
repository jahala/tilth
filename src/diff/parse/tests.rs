//! The forms of a diff's text, and the files, hunks and lines read from them.

use super::*;
use crate::git::tests::{git, repo};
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

/// The paths, status and number of hunks of each file in `raw`.
fn files_of(raw: &str) -> Vec<(String, Option<String>, FileStatus, usize)> {
    parse_unified_diff(raw)
        .iter()
        .map(|d| {
            let old = d.old_path.as_deref().map(bytes);
            (bytes(&d.path), old, d.status, d.hunks.len())
        })
        .collect()
}

/// A patch is written under its author's settings, and `diff.noprefix` and
/// `diff.mnemonicPrefix` change what stands before each path. Each file keeps
/// its own path all the same, one in a folder named as a prefix too.
#[test]
fn a_patch_names_the_same_files_whatever_prefixes_git_wrote() {
    let dir = repo();
    let p = dir.path();
    let write = |name: &str, text: &[u8]| std::fs::write(p.join(name), text).unwrap();
    let long: Vec<String> = (0..30).map(|n| format!("line {n}\n")).collect();
    let long = long.concat();
    for folder in ["a", "b/c", "i"] {
        std::fs::create_dir_all(p.join(folder)).unwrap();
    }
    write("a/changed.rs", b"fn a() {}\n");
    write("b/c/a b.rs", b"fn a() {}\n");
    write("b/gone.rs", b"fn a() {}\n");
    write("i/caf\u{e9}.rs", b"fn a() {}\n");
    write("i/logo.png", b"\0one");
    write("i/moved.rs", long.as_bytes());
    write("run.sh", b"true\n");
    git(p, &["add", "a", "b", "i", "run.sh"]);
    git(p, &["commit", "-qm", "files"]);
    write("a/changed.rs", b"fn b() {}\n");
    write("b/c/a b.rs", b"fn b() {}\n");
    write("i/caf\u{e9}.rs", b"fn b() {}\n");
    write("i/logo.png", b"\0two");
    write("b/new.rs", b"fn b() {}\n");
    write("b/none.rs", b"");
    git(p, &["rm", "-q", "b/gone.rs"]);
    git(p, &["mv", "i/moved.rs", "a/moved.rs"]);
    write("a/moved.rs", long.replace("line 5\n", "").as_bytes());
    git(p, &["add", "a", "b", "i"]);
    git(p, &["update-index", "--chmod=+x", "run.sh"]);

    let file = |path: &str, status, hunks| (escaped(path.as_bytes()), None, status, hunks);
    let forwards = [
        file("a/changed.rs", FileStatus::Modified, 1),
        (
            "a/moved.rs".to_owned(),
            Some("i/moved.rs".to_owned()),
            FileStatus::Renamed,
            1,
        ),
        file("b/c/a b.rs", FileStatus::Modified, 1),
        file("b/gone.rs", FileStatus::Deleted, 1),
        file("b/new.rs", FileStatus::Added, 1),
        file("b/none.rs", FileStatus::Added, 0),
        file("i/caf\u{e9}.rs", FileStatus::Modified, 1),
        file("i/logo.png", FileStatus::Modified, 0),
        file("run.sh", FileStatus::Modified, 0),
    ];
    let mut backwards = forwards.clone();
    backwards[1].0 = "i/moved.rs".to_owned();
    backwards[1].1 = Some("a/moved.rs".to_owned());
    backwards[3].2 = FileStatus::Added;
    backwards[4].2 = FileStatus::Deleted;
    backwards[5].2 = FileStatus::Deleted;
    backwards.sort_by(|(one, ..), (other, ..)| one.cmp(other));
    for setting in [
        "core.pager=cat",
        "diff.noprefix=true",
        "diff.mnemonicPrefix=true",
    ] {
        let diff = ["-c", setting, "diff", "--cached", "-M"];
        assert_eq!(files_of(&git(p, &diff)), forwards, "{setting}");
        let mut reversed = files_of(&git(p, &[&diff[..], &["-R"]].concat()));
        reversed.sort_by(|(one, ..), (other, ..)| one.cmp(other));
        assert_eq!(reversed, backwards, "{setting} reversed");
    }
}

/// The two files of a pair outside git differ in more than their prefix, so
/// each side's own line names it.
#[test]
fn a_file_pair_names_both_files_whatever_prefixes_git_wrote() {
    let header = "diff --git";
    let hunk = "@@ -1 +1 @@\n-fn a() {}\n+fn b() {}\n";
    for (old, new) in [("a/", "b/"), ("b/", "a/"), ("1/", "2/"), ("", "")] {
        let (old, new) = (format!("{old}q/x y.rs"), format!("{new}r/x y.rs"));
        for named in [
            format!("--- {old}\t\n+++ {new}\t\n{hunk}"),
            format!("Binary files {old} and {new} differ\n"),
        ] {
            let raw = format!("{header} {old} {new}\nindex 111..222 100644\n{named}");
            let files = files_of(&raw);
            assert_eq!(files.len(), 1, "{raw}");
            let (path, old_path, ..) = &files[0];
            assert_eq!(
                (path.as_str(), old_path.as_deref()),
                ("r/x y.rs", Some("q/x y.rs")),
                "{raw}"
            );
        }
    }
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
