//! What hash edits write, which anchors they refuse, and the changes they
//! show.

use super::*;
use crate::write::Report;
use crate::write::place::Boundary;
use crate::write::print::print;
use tilth_core::program::canonical;

/// [`apply_edits`] to the file at `path`, bounded by its folder.
fn edit_file(path: &Path, edits: &[Edit]) -> Result<Edited, WriteError> {
    let boundary = Boundary::of(path.parent(), None);
    apply_edits(path, &boundary.admit(path).unwrap(), edits)
}

/// The anchor of line `line` of `text`, as a read of it shows.
fn anchor_at(text: &str, line: u32) -> Anchor {
    Anchor::of(line, text.lines().nth(line as usize - 1).unwrap())
}

/// The edit that puts `content` in place of lines `start` to `end` of
/// `text`.
fn edit_lines(text: &str, start: u32, end: u32, content: &str) -> Edit {
    Edit {
        start: anchor_at(text, start),
        end: anchor_at(text, end),
        content: content.to_owned(),
    }
}

/// The edit that puts `content` in place of line `line` of `text`.
fn edit_line(text: &str, line: u32, content: &str) -> Edit {
    edit_lines(text, line, line, content)
}

/// The number of the first line of `lines`, and their text.
fn numbers(lines: &Lines) -> (u32, Vec<&str>) {
    (lines.first, lines.text.iter().map(String::as_str).collect())
}

/// What each edit removed and added, in line order.
fn hunks(edited: &Edited) -> Vec<[(u32, Vec<&str>); 2]> {
    edited
        .hunks
        .iter()
        .map(|hunk| [numbers(&hunk.old), numbers(&hunk.new)])
        .collect()
}

#[test]
fn single_line_replacement() {
    let content = "aaa\nbbb\nccc\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, content).unwrap();

    let edits = vec![edit_line(content, 2, "BBB")];

    let edited = edit_file(&path, &edits).unwrap();
    assert_eq!(hunks(&edited), [[(2, vec!["bbb"]), (2, vec!["BBB"])]]);
    let [context] = &edited.context[..] else {
        panic!("one edit has one context: {edited:?}");
    };
    assert_eq!(numbers(context), (1, vec!["aaa", "BBB", "ccc"]));
}

#[test]
fn multi_line_replacement_fewer_lines() {
    let content = "aaa\nbbb\nccc\nddd\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, content).unwrap();

    let edits = vec![edit_lines(content, 2, 3, "XYZ")];

    let edited = edit_file(&path, &edits).unwrap();
    assert_eq!(
        hunks(&edited),
        [[(2, vec!["bbb", "ccc"]), (2, vec!["XYZ"])]]
    );
}

#[test]
fn multi_line_replacement_more_lines() {
    let content = "aaa\nbbb\nccc\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, content).unwrap();

    let edits = vec![edit_line(content, 2, "X1\nX2\nX3")];

    let edited = edit_file(&path, &edits).unwrap();
    assert_eq!(
        hunks(&edited),
        [[(2, vec!["bbb"]), (2, vec!["X1", "X2", "X3"])]]
    );
}

#[test]
fn line_deletion() {
    let content = "aaa\nbbb\nccc\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, content).unwrap();

    let edits = vec![edit_line(content, 2, "")];

    let edited = edit_file(&path, &edits).unwrap();
    assert_eq!(hunks(&edited), [[(2, vec!["bbb"]), (2, vec![])]]);

    // Verify file content
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(after, "aaa\nccc\n");
}

#[test]
fn multiple_edits_batch() {
    let content = "aaa\nbbb\nccc\nddd\neee\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, content).unwrap();

    let edits = vec![edit_line(content, 1, "AAA"), edit_line(content, 4, "DDD")];

    let edited = edit_file(&path, &edits).unwrap();
    assert_eq!(
        hunks(&edited),
        [
            [(1, vec!["aaa"]), (1, vec!["AAA"])],
            [(4, vec!["ddd"]), (4, vec!["DDD"])],
        ]
    );

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(after, "AAA\nbbb\nccc\nDDD\neee\n");
}

#[test]
fn empty_edits_no_diff() {
    let content = "aaa\nbbb\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, content).unwrap();

    let edited = edit_file(&path, &[]).unwrap();
    assert!(edited.hunks.is_empty(), "{edited:?}");
    assert!(edited.context.is_empty(), "{edited:?}");
    assert!(edited.change.is_none(), "{edited:?}");
}

#[test]
fn unicode_content_in_diff() {
    let content = "hello\n日本語テスト\nworld\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, content).unwrap();

    let edits = vec![edit_line(content, 2, "中文测试")];

    let edited = edit_file(&path, &edits).unwrap();
    assert_eq!(
        hunks(&edited),
        [[(2, vec!["日本語テスト"]), (2, vec!["中文测试"])]]
    );
}

#[test]
fn batch_edit_offset_line_numbers() {
    // Edit 1 deletes line 2 (shifts subsequent lines up by 1).
    // Edit 2 replaces line 5. In the new file, original line 5 is at line 4.
    // The diff `+` lines for edit 2 should show line 4, not line 5.
    let content = "aaa\nbbb\nccc\nddd\neee\nfff\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, content).unwrap();

    let edits = vec![edit_line(content, 2, ""), edit_line(content, 5, "EEE")];

    let edited = edit_file(&path, &edits).unwrap();
    // The second edit's line is removed as line 5 and added as line 4.
    assert_eq!(
        hunks(&edited),
        [
            [(2, vec!["bbb"]), (2, vec![])],
            [(5, vec!["eee"]), (4, vec!["EEE"])],
        ]
    );

    // Verify final file
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(after, "aaa\nccc\nddd\nEEE\nfff\n");
}

#[test]
fn batch_edit_insertion_shifts_lines() {
    // Edit 1 expands line 1 to 3 lines (+2 offset).
    // Edit 2 replaces line 3. In the new file, original line 3 is at line 5.
    let content = "aaa\nbbb\nccc\nddd\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, content).unwrap();

    let edits = vec![
        edit_line(content, 1, "A1\nA2\nA3"),
        edit_line(content, 3, "CCC"),
    ];

    let edited = edit_file(&path, &edits).unwrap();
    assert_eq!(
        hunks(&edited)[1],
        [(3, vec!["ccc"]), (5, vec!["CCC"])],
        "original line 3 is line 5 after two lines are added above it"
    );

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(after, "A1\nA2\nA3\nbbb\nCCC\nddd\n");
}

/// A time limit no blast walk in these tests comes near.
fn no_limit() -> TimeLimit {
    TimeLimit::starting_now(
        Arc::new(crate::timeout::ThreadTracker::new()),
        std::time::Duration::from_secs(3600),
    )
}

/// Apply each file's edits in one call bounded by `scope`.
fn batch(files: Vec<(&PathBuf, Vec<Edit>)>, scope: &Path) -> Vec<Outcome> {
    let files = files
        .into_iter()
        .map(|(path, edits)| (path.clone(), String::new(), Ok(edits)))
        .collect();
    apply(files, scope)
}

/// Apply the edits of files, each a path, its name as given and what
/// was read of its edits, in one call bounded by `scope`.
fn apply(files: Vec<(PathBuf, String, Result<Vec<Edit>, String>)>, scope: &Path) -> Vec<Outcome> {
    let call = Call {
        boundary: Boundary::of(Some(scope), None),
        callers_in: Ok(scope.to_path_buf()),
        server_root: None,
        diff: false,
    };
    let files: Vec<FileEdits> = files
        .into_iter()
        .map(|(path, given, edits)| FileEdits {
            place: call.boundary.admit(&path).unwrap(),
            path,
            given,
            edits,
        })
        .collect();
    let bloom = Arc::new(BloomFilterCache::new());
    apply_batch(&files, &call, &bloom, WalkConfig::default(), &no_limit())
}

/// What a call of these hash edits alone answers, whole.
fn answer(outcomes: Vec<Outcome>) -> String {
    let report = Report {
        edits: outcomes,
        direct: Vec::new(),
    };
    print(&report, u64::MAX)
}

#[test]
fn batch_two_files_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "aaa\nbbb\n").unwrap();
    std::fs::write(&b, "ccc\nddd\n").unwrap();

    let tasks = vec![
        (&a, vec![edit_line("aaa\nbbb\n", 1, "AAA")]),
        (&b, vec![edit_line("ccc\nddd\n", 2, "DDD")]),
    ];

    let out = answer(batch(tasks, dir.path()));
    // The success header echoes the resolved absolute (canonicalized) path.
    let a_abs = canonical::path(&a).unwrap();
    let b_abs = canonical::path(&b).unwrap();
    assert!(out.contains(&format!("## {}", shown::path(&a_abs))));
    assert!(out.contains(&format!("## {}", shown::path(&b_abs))));
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "AAA\nbbb\n");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "ccc\nDDD\n");
}

#[test]
fn batch_partial_failure_does_not_block_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.txt");
    let bad = dir.path().join("bad.txt");
    std::fs::write(&good, "x\n").unwrap();
    std::fs::write(&bad, "y\n").unwrap();

    let tasks = vec![
        (&good, vec![edit_line("x\n", 1, "X")]),
        (&bad, vec![edit_line("was\n", 1, "Y")]),
    ];

    let outcomes = batch(tasks, dir.path());
    assert!(
        matches!(
            outcomes[..],
            [Outcome::Written { .. }, Outcome::Failed { .. }]
        ),
        "only the good file applied: {outcomes:?}"
    );
    let out = answer(outcomes);
    assert!(out.contains("hash mismatch"), "bad file reports mismatch");
    assert!(out.contains(&format!("## {}", shown::path(&bad))));
    // good file actually got written
    assert_eq!(std::fs::read_to_string(&good).unwrap(), "X\n");
    // bad file unchanged
    assert_eq!(std::fs::read_to_string(&bad).unwrap(), "y\n");
}

#[test]
fn a_report_in_which_every_file_failed_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    std::fs::write(&a, "z\n").unwrap();

    let tasks = vec![(&a, vec![edit_line("was\n", 1, "Z")])];

    let report = Report {
        edits: batch(tasks, dir.path()),
        direct: Vec::new(),
    };
    assert!(report.is_error());
    assert!(print(&report, u64::MAX).contains("hash mismatch"));
}

/// Edits that cannot be read fail their own file alone, in its place,
/// under the path as it was given.
#[test]
fn unreadable_edits_fail_their_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("g.txt");
    std::fs::write(&good, "k\n").unwrap();
    let unread = Err("missing 'edits' array".to_owned());
    let files = vec![
        (dir.path().join("b.txt"), "b.txt".to_owned(), unread),
        (
            good.clone(),
            "g.txt".to_owned(),
            Ok(vec![edit_line("k\n", 1, "K")]),
        ),
    ];
    let out = answer(apply(files, dir.path()));
    assert!(
        out.starts_with("## b.txt\nerror: missing 'edits' array\n\n---\n\n## "),
        "{out}"
    );
    assert_eq!(std::fs::read_to_string(&good).unwrap(), "K\n");
}

/// Two `apply_batch` calls targeting the SAME file from different threads,
/// released together by a barrier, editing non-overlapping lines.
///
/// A call names a file once, but it cannot see a second call. Without per-file serialization both calls verify against
/// the same pre-edit snapshot, both splice their own copy of the whole
/// file, and the second rename silently drops the first's edit — while
/// both callers were told "Applied".
///
/// The invariant is "no silent loss": a caller told Applied must find its
/// edit on disk. A staleness refusal is the other acceptable outcome — the
/// one thing that must never happen is a success report for a vanished edit.
#[test]
fn concurrent_batches_on_one_file_never_lose_an_edit() {
    const ITERATIONS: usize = 40;
    let applied = |outcomes: &Vec<Outcome>| matches!(outcomes[..], [Outcome::Written { .. }]);

    for i in 0..ITERATIONS {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.txt");
        let content = "aaa\nbbb\nccc\nddd\neee\n";
        std::fs::write(&path, content).unwrap();

        let barrier = std::sync::Barrier::new(2);

        let (res_a, res_b) = std::thread::scope(|s| {
            let a = s.spawn(|| {
                let task = (&path, vec![edit_line(content, 1, "AAA")]);
                barrier.wait();
                batch(vec![task], dir.path())
            });
            let b = s.spawn(|| {
                let task = (&path, vec![edit_line(content, 5, "EEE")]);
                barrier.wait();
                batch(vec![task], dir.path())
            });
            (a.join().unwrap(), b.join().unwrap())
        });

        let after = std::fs::read_to_string(&path).unwrap();
        if applied(&res_a) {
            assert!(
                after.contains("AAA"),
                "iteration {i}: writer A was told Applied but its edit vanished:\n{after}"
            );
        }
        if applied(&res_b) {
            assert!(
                after.contains("EEE"),
                "iteration {i}: writer B was told Applied but its edit vanished:\n{after}"
            );
        }
        // Serialized rather than merely refused: the second call reads the
        // first's output, so non-overlapping edits both land and neither
        // caller has to retry.
        assert!(
            applied(&res_a) && applied(&res_b),
            "iteration {i}: both non-overlapping edits should apply — a={res_a:?} b={res_b:?}"
        );
        assert_eq!(after, "AAA\nbbb\nccc\nddd\nEEE\n", "iteration {i}");
        let boundary = Boundary::of(Some(dir.path()), None);
        let file = boundary.admit(&path).unwrap().key();
        assert!(
            !IN_FLIGHT.lock().unwrap().contains(&file),
            "iteration {i}: the file stays claimed after both edits ended"
        );
    }
}

/// Another process that writes the file after its anchors were checked
/// keeps its write: the edit is refused. The other writer waits for the
/// edit's temporary file, which exists only after that check. It can
/// still come too late, so the edit is tried until it came in time; the
/// long line is there to make that the first try.
#[test]
fn a_file_changed_after_its_anchors_were_checked_is_not_overwritten() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    let text = format!("old\n{}\n", "x".repeat(4 << 20));
    let writing = || {
        let mut entries = std::fs::read_dir(dir.path()).unwrap().flatten();
        entries.any(|e| e.file_name().as_encoded_bytes().starts_with(b".tilth-tmp."))
    };
    let refused = (0..200).any(|_| {
        std::fs::write(&path, &text).unwrap();
        let done = AtomicBool::new(false);
        let result = std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    if writing() {
                        std::fs::write(&path, "theirs\n").unwrap();
                        break;
                    }
                }
            });
            let result = edit_file(&path, &[edit_line("old\n", 1, "new")]);
            done.store(true, Ordering::Release);
            result
        });
        match result {
            Err(WriteError::Changed(_)) => {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
                true
            }
            Ok(_) => false,
            Err(e) => panic!("{e:?}"),
        }
    });
    assert!(refused, "no edit was refused");
}

#[test]
fn apply_batch_surfaces_parse_block_on_introduced_error() {
    // Edit drops the closing brace on a Rust line → new ERROR node →
    // the rendered batch output must carry the `── parse ──` block.
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("m.rs");
    let content = "fn a() { 1 }\nfn b() { 2 }\n";
    std::fs::write(&f, content).unwrap();

    let tasks = vec![(&f, vec![edit_line(content, 1, "fn a() { 1")])];

    let out = answer(batch(tasks, dir.path()));
    assert!(
        out.contains("\u{2500}\u{2500} parse \u{2500}\u{2500}"),
        "introduced error should surface a parse block: {out}"
    );
}

/// A file is code when its own name says so, though the call reached it by
/// one that does not: a link's, or its own in another case.
#[test]
fn an_edit_by_a_name_that_tells_no_language_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("m.rs");
    let mut names = Vec::new();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("m.rs", dir.path().join("notes.txt")).unwrap();
        names.push("notes.txt");
    }
    if cfg!(any(target_os = "macos", windows)) {
        names.push("M.RS");
    }
    for name in names {
        let content = "fn a() { 1 }\n";
        std::fs::write(&file, content).unwrap();
        let edit = edit_line(content, 1, "fn a() { 1");
        let out = answer(batch(
            vec![(&dir.path().join(name), vec![edit])],
            dir.path(),
        ));
        assert!(out.contains("── parse ──"), "{name}: {out}");
    }
}

/// #307: a file outside any package had its callers searched in the
/// process's working directory, whatever the call's scope. They are
/// searched in the scope the call passes.
#[test]
fn blast_radius_outside_any_package_searches_the_calls_scope() {
    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("lib.rs");
    let content = "fn target_zq() {}\n";
    std::fs::write(&lib, content).unwrap();
    std::fs::write(
        dir.path().join("user.rs"),
        "fn user_zq() {\n    target_zq();\n}\n",
    )
    .unwrap();
    let tasks = vec![(&lib, vec![edit_line(content, 1, "fn target_zq(n: u8) {}")])];
    let out = answer(batch(tasks, dir.path()));
    assert!(
        out.contains("user.rs") && out.contains("user_zq"),
        "the caller in the call's scope must be listed: {out}"
    );
}

#[test]
fn apply_batch_no_parse_block_on_clean_edit() {
    // Valid code edited into still-valid code → no `── parse ──` block.
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("m.rs");
    let content = "fn a() { 1 }\nfn b() { 2 }\n";
    std::fs::write(&f, content).unwrap();

    let tasks = vec![(&f, vec![edit_line(content, 1, "fn a() { 10 }")])];

    let out = answer(batch(tasks, dir.path()));
    assert!(
        !out.contains("\u{2500}\u{2500} parse \u{2500}\u{2500}"),
        "clean edit must not surface a parse block: {out}"
    );
}

/// A hash edit on a file that is not UTF-8 refuses and leaves every
/// byte as it was, even with an anchor from an earlier valid read.
/// Written back from its lossy text, each byte that is not UTF-8
/// outside the edited lines would become U+FFFD.
#[test]
fn a_hash_edit_refuses_a_file_that_is_not_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("latin1.c");
    let bytes = b"/* caf\xe9 */\nint a;\nint b;\n";
    std::fs::write(&path, "/* café */\nint a;\nint b;\n").unwrap();
    let cache = tilth_core::program::cache::OutlineCache::new();
    let view = crate::read::tests::read_whole(
        &path,
        crate::read::View::Auto { anchors: true },
        None,
        &cache,
    )
    .unwrap();
    let anchor = view
        .lines()
        .find_map(|line| line.strip_suffix("|int a;"))
        .unwrap();
    let anchor = Anchor::parse(anchor).unwrap();
    let edits = [Edit {
        start: anchor,
        end: anchor,
        content: "int c;".into(),
    }];
    std::fs::write(&path, bytes).unwrap();
    let Err(WriteError::Edit(err)) = edit_file(&path, &edits) else {
        panic!("the file must be refused");
    };
    assert_eq!(
        err.to_string(),
        format!(
            "{}: holds bytes that are not UTF-8, which a hash edit would rewrite as U+FFFD; nothing was written",
            shown::path(&path)
        )
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

/// The callers after a write are for a definition that existed before
/// it and whose signature it changed, or that it removed or renamed: the
/// calls that may break (#514). A new definition has no caller yet, and
/// an edit inside a body or above a definition breaks none.
#[test]
fn only_a_changed_removed_or_renamed_signature_lists_callers() {
    let lib = "fn keep(x: u8) -> u8 {\n    x\n}\n\nfn gone(x: u8) -> u8 {\n    x\n}\n";
    let user = "fn user() {\n    keep(1);\n    gone(2);\n    fresh();\n}\n";
    let cases: [(&str, Vec<Edit>, &[&str]); 6] = [
        (
            "a new function",
            vec![edit_line(lib, 4, "\nfn fresh() {}\n")],
            &[],
        ),
        (
            "an edit inside a body",
            vec![edit_line(lib, 2, "    x + 1")],
            &[],
        ),
        (
            "a line added above a definition",
            vec![edit_line(lib, 1, "// keep\nfn keep(x: u8) -> u8 {")],
            &[],
        ),
        (
            "a changed signature",
            vec![edit_line(lib, 1, "fn keep(x: u16) -> u8 {")],
            &["keep: 1 caller"],
        ),
        (
            "a removed function",
            vec![edit_lines(lib, 4, 7, "")],
            &["gone: 1 caller"],
        ),
        (
            "a renamed function",
            vec![edit_line(lib, 5, "fn went(x: u8) -> u8 {")],
            &["gone: 1 caller"],
        ),
    ];
    for (case, edits, want) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, lib).unwrap();
        std::fs::write(dir.path().join("user.rs"), user).unwrap();
        let out = answer(batch(vec![(&path, edits)], dir.path()));
        let blast: Vec<&str> = out
            .split("── blast radius ──\n")
            .nth(1)
            .map(|b| b.lines().filter(|l| l.contains(": ")).collect())
            .unwrap_or_default();
        assert_eq!(blast, want, "{case}: {out}");
    }
}

/// A line break ends a line, in `content` as in a file: a final one
/// adds no empty line after it, and an empty line needs a break of its
/// own. So `"}\n"` is the one line `}`, as `"}"` is.
#[test]
fn a_final_line_break_in_content_ends_its_last_line() {
    let text = "fn a() {\n    one();\n}\n";
    for (content, after) in [
        ("}", text),
        ("}\n", text),
        ("}\n\n", "fn a() {\n    one();\n}\n\n"),
        ("}\n\nfn b() {}\n", "fn a() {\n    one();\n}\n\nfn b() {}\n"),
        ("\n", "fn a() {\n    one();\n\n"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.rs");
        std::fs::write(&path, text).unwrap();
        edit_file(&path, &[edit_line(text, 3, content)]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            after,
            "{content:?}"
        );
    }
}

/// An edit that leaves the file as it was says so, and writes nothing:
/// the file keeps its inode, so no rename replaced it. It used to answer
/// with the file's lines alone, as a change does.
#[test]
fn an_edit_that_changes_nothing_says_so_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.rs");
    let text = "fn a() {\n    one();\n}\n";
    std::fs::write(&path, text).unwrap();
    let inode = |path: &Path| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Some(std::fs::metadata(path).unwrap().ino())
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None::<u64>
        }
    };
    let before = inode(&path);
    let outcomes = batch(vec![(&path, vec![edit_line(text, 3, "}\n")])], dir.path());
    assert!(
        matches!(
            outcomes[..],
            [Outcome::Unchanged {
                asked: Asked::Edits { final_break: true },
                ..
            }]
        ),
        "{outcomes:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(inode(&path), before);
}

/// An edit that changes nothing, with no line break at the end of its
/// content, says it changed nothing without the note on line breaks.
#[test]
fn a_change_of_nothing_without_a_final_break_leaves_out_its_note() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.rs");
    let text = "fn a() {\n    one();\n}\n";
    std::fs::write(&path, text).unwrap();
    let outcomes = batch(
        vec![(&path, vec![edit_line(text, 2, "    one();")])],
        dir.path(),
    );
    assert!(
        matches!(
            outcomes[..],
            [Outcome::Unchanged {
                asked: Asked::Edits { final_break: false },
                ..
            }]
        ),
        "{outcomes:?}"
    );
}

/// The context an edit answers with shows an empty line it ends on,
/// with its anchor. Joined into one text and split again, a final
/// empty line was dropped, so an edit that added one at the end of the
/// file seemed to have added nothing.
#[test]
fn the_context_shows_an_empty_last_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.rs");
    let text = "fn a() {\n    one();\n}\n";
    std::fs::write(&path, text).unwrap();
    let out = answer(batch(
        vec![(&path, vec![edit_line(text, 3, "}\n\n")])],
        dir.path(),
    ));
    let empty = format!("\n{}|", Anchor::of(4, ""));
    assert!(out.ends_with(&empty), "{out}");
}

/// The lines of `path` whose anchors in `edit` it is refused for, each
/// with the lines around it.
fn stale_lines(path: &Path, edit: &Edit) -> Vec<(u32, Lines)> {
    let result = edit_file(path, std::slice::from_ref(edit));
    let Err(WriteError::Mismatch(mismatches)) = result else {
        panic!("a stale anchor must mismatch: {result:?}");
    };
    let stale = |mismatch| match mismatch {
        Mismatch::Stale { expected, near, .. } => (expected.line, near),
        other => panic!("not a stale anchor: {other:?}"),
    };
    mismatches.into_iter().map(stale).collect()
}

/// A hash mismatch shows the lines around the anchor, an empty last
/// line of the file among them.
#[test]
fn a_mismatch_shows_an_empty_last_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.rs");
    std::fs::write(&path, "a\nb\n\n").unwrap();
    let stale = edit_line(
        "a
was
", 2, "c",
    );
    let near = stale_lines(&path, &stale);
    let [(2, near)] = &near[..] else {
        panic!("the anchor of line 2 is stale: {near:?}");
    };
    assert_eq!(numbers(near), (1, vec!["a", "b", ""]));
}

/// The bytes of a file holding `text` after `edits`.
fn after_edits(text: &str, edits: &[Edit]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    std::fs::write(&path, text).unwrap();
    edit_file(&path, edits).unwrap();
    std::fs::read_to_string(&path).unwrap()
}

/// An edit over several lines whose start anchor, end anchor or both
/// are stale is refused at the first stale line and writes nothing.
#[test]
fn a_stale_anchor_at_either_end_of_a_range_is_refused() {
    let text = "a\nb\nc\nd\n";
    let stale = LineHash::of("stale");
    for (case, stale_start, stale_end, named) in [
        ("start", true, false, 2),
        ("end", false, true, 3),
        ("both", true, true, 2),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, text).unwrap();
        let mut edit = edit_lines(text, 2, 3, "X");
        if stale_start {
            edit.start.hash = stale;
        }
        if stale_end {
            edit.end.hash = stale;
        }
        let stale: Vec<u32> = stale_lines(&path, &edit).iter().map(|s| s.0).collect();
        assert_eq!(stale, [named], "{case}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{case}");
    }
}

/// An edit of one line of a file that mixes `\n` and `\r\n` changes that
/// line alone. It used to give every line the `\r\n` the file held
/// somewhere (#527).
#[test]
fn an_edit_keeps_the_ending_of_every_line_it_does_not_touch() {
    let text = "line1\nline2\r\nline3\nline4\n";
    assert_eq!(
        after_edits(text, &[edit_line(text, 4, "LINE4")]),
        "line1\nline2\r\nline3\nLINE4\n"
    );
    assert_eq!(
        after_edits(text, &[edit_line(text, 2, "LINE2")]),
        "line1\nLINE2\r\nline3\nline4\n"
    );
}

/// Lines put in place of others take the ending of the first line they
/// replace, whatever endings the content sends between them.
#[test]
fn new_lines_take_the_ending_of_the_first_line_they_replace() {
    let text = "a\r\nb\nc\r\nd\n";
    for (start, content, after) in [
        (2, "x\ny\nz", "a\r\nx\ny\nz\nd\n"),
        (2, "x\r\ny\r\nz", "a\r\nx\ny\nz\nd\n"),
        (3, "x\ny\nz", "a\r\nb\nx\r\ny\r\nz\r\n"),
    ] {
        assert_eq!(
            after_edits(text, &[edit_lines(text, start, start + 1, content)]),
            after,
            "lines {start}-{} with {content:?}",
            start + 1
        );
    }
}

/// A file with no line break at its end keeps none, and a line added
/// past its end takes the ending of the last line that has one.
#[test]
fn an_edit_of_the_last_line_keeps_a_file_without_a_final_break_so() {
    let text = "a\r\nb\nc";
    for (start, end, content, after) in [
        (3, 3, "C", "a\r\nb\nC"),
        (3, 3, "C\nD", "a\r\nb\nC\nD"),
        (3, 3, "", "a\r\nb"),
        (2, 3, "", "a"),
        (1, 3, "x\ny", "x\r\ny"),
    ] {
        assert_eq!(
            after_edits(text, &[edit_lines(text, start, end, content)]),
            after,
            "lines {start}-{end} with {content:?}"
        );
    }
}

/// A file keeps its byte-order mark through an edit of its first line.
/// The mark is invisible in the line an agent reads, so the content it
/// sends rarely holds it.
#[test]
fn an_edit_of_the_first_line_keeps_the_byte_order_mark() {
    for (text, edit, after) in [
        ("\u{feff}a\nb\n", (1, 1, "A"), "\u{feff}A\nb\n"),
        ("\u{feff}a\r\nb\n", (1, 1, "A"), "\u{feff}A\r\nb\n"),
        ("\u{feff}a\nb\n", (1, 1, "\u{feff}A"), "\u{feff}A\nb\n"),
        ("\u{feff}a\nb\n", (1, 1, ""), "\u{feff}b\n"),
        ("\u{feff}a\nb\n", (2, 2, "B"), "\u{feff}a\nB\n"),
        ("\u{feff}a\n", (1, 1, ""), "\u{feff}\n"),
        ("\u{feff}a", (1, 1, ""), "\u{feff}"),
    ] {
        let (start, end, content) = edit;
        assert_eq!(
            after_edits(text, &[edit_lines(text, start, end, content)]),
            after,
            "{text:?}, lines {start}-{end} with {content:?}"
        );
    }
}

/// The anchors an edit answers with match the file it wrote, so a second
/// edit of a marked first line applies.
#[test]
fn the_context_anchors_the_first_line_with_its_mark() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.py");
    let text = "\u{feff}a\nb\n";
    std::fs::write(&path, text).unwrap();
    let edited = edit_file(&path, &[edit_line(text, 1, "A")]).unwrap();
    assert_eq!(numbers(&edited.context[0]), (1, vec!["\u{feff}A", "b"]));
}

/// The lines an edit answers with are the file's as it was written, so
/// each anchor names a line the next edit finds: also where the content
/// ends an open file in an empty line, or a line in a lone `\r`.
#[test]
fn the_context_and_the_diff_hold_the_lines_the_file_holds() {
    for (text, content) in [
        ("a\nb", "x\n\n"),
        ("a\nb", "\n"),
        ("a\nb\n", "x\r\r\ny"),
        ("a\nb\n", ""),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, text).unwrap();
        let edited = edit_file(&path, &[edit_line(text, 2, content)]).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        let new = edited.hunks.iter().map(|hunk| &hunk.new);
        for lines in edited.context.iter().chain(new) {
            let held = after.lines().skip(lines.first as usize - 1);
            let held: Vec<&str> = held.take(lines.text.len()).collect();
            assert_eq!(lines.text, held, "{text:?} with {content:?}: {after:?}");
        }
    }
}

/// Every file of one to five lines, each ending in `\n` or `\r\n`, with
/// and without a break at its end, some lines holding a lone `\r`: an
/// edit of any one line leaves the bytes of every other line as they
/// were. Every pattern is tried, so no seed is needed.
#[test]
fn an_edit_of_one_line_leaves_every_other_line_byte_for_byte() {
    for count in 1..=5_usize {
        for pattern in 0..1_u32 << count {
            for open in [false, true] {
                let pieces: Vec<String> = (0..count)
                    .map(|i| {
                        let text = if i % 2 == 0 {
                            format!("l{i}")
                        } else {
                            format!("l\r{i}")
                        };
                        let end = if open && i == count - 1 {
                            ""
                        } else if (pattern >> i) & 1 == 1 {
                            "\r\n"
                        } else {
                            "\n"
                        };
                        format!("{text}{end}")
                    })
                    .collect();
                let text = pieces.concat();
                for line in 1..=count {
                    let before = pieces[..line - 1].concat();
                    let after = pieces[line..].concat();
                    for content in ["EDIT", "E1\nE2"] {
                        let out = after_edits(&text, &[edit_line(&text, line as u32, content)]);
                        assert!(
                            out.starts_with(&before) && out.ends_with(&after),
                            "{text:?}, line {line} with {content:?}: {out:?}"
                        );
                    }
                    let old = &pieces[line - 1];
                    let end = &old[old.trim_end_matches(['\r', '\n']).len()..];
                    assert_eq!(
                        after_edits(&text, &[edit_line(&text, line as u32, "EDIT")]),
                        format!("{before}EDIT{end}{after}"),
                        "{text:?}, line {line}"
                    );
                }
            }
        }
    }
}

/// A file with one line ending throughout comes out as it did before
/// each line kept its own ending: these are the bytes that code wrote.
#[test]
fn a_file_with_one_ending_throughout_is_written_as_before() {
    for (text, edit, after) in [
        ("a\nb\nc", (3, 3, ""), "a\nb"),
        ("a\r\nb\r\nc", (3, 3, ""), "a\r\nb"),
        ("a\nb", (2, 2, "x\n\n"), "a\nx\n"),
        ("a\n", (1, 1, ""), "\n"),
        ("a\r\n", (1, 1, ""), "\r\n"),
        ("a", (1, 1, ""), ""),
        ("a", (1, 1, "x\ny"), "x\ny"),
        ("a\r\nb\r\n", (2, 2, "x\ny"), "a\r\nx\r\ny\r\n"),
        ("a\nb\n", (2, 2, "x\r\ny"), "a\nx\ny\n"),
        ("a\rb\nc\n", (2, 2, "C"), "a\rb\nC\n"),
    ] {
        let (start, end, content) = edit;
        assert_eq!(
            after_edits(text, &[edit_lines(text, start, end, content)]),
            after,
            "{text:?}, lines {start}-{end} with {content:?}"
        );
    }
}
