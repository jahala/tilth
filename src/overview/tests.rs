//! The overview of small projects, line by line, and what its deadline
//! cuts short.

use super::*;
use crate::git::tests::git;
use std::cell::Cell;
use std::fs;

#[test]
fn test_fingerprint_on_tilth() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = fingerprint(root, WalkConfig::default(), far_off()).text;

    assert!(!output.is_empty(), "fingerprint should not be empty");
    assert!(
        output.contains("Rust"),
        "should detect Rust as primary language"
    );
    assert!(output.contains("Cargo.toml"), "should detect manifest");
    assert!(output.contains("tilth"), "should find project name");

    // Token budget: output should be compact
    let estimated_tokens = output.len() / 4;
    assert!(
        estimated_tokens < 300,
        "fingerprint should be <300 tokens, got {estimated_tokens}"
    );
}

/// The header line of the overview of the Python project in `dir`: it
/// names the directory it describes, then `counts`.
fn python_header(dir: &Path, counts: &str) -> String {
    format!("[tilth] Python project in {} — {counts}", shown::path(dir))
}

/// Counts that tie are ordered by name, so the same tree gives the same
/// overview on every build. The counts came out of hash maps, and each
/// map iterates in its own random order, so ties used to land anywhere
/// (#281). Here eight directories tie on file count and two languages
/// tie as the primary one.
#[test]
fn tied_counts_give_the_same_overview_every_time() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = [
        "golf", "alpha", "hotel", "delta", "bravo", "foxtrot", "charlie", "echo",
    ];
    for dir in dirs {
        let path = tmp.path().join(dir);
        fs::create_dir_all(&path).unwrap();
        for file in ["a.py", "b.py", "a.rs", "b.rs"] {
            fs::write(path.join(file), "x = 1\n").unwrap();
        }
    }
    let expected = format!(
        "{}\n  dirs: alpha/ bravo/ charlie/ delta/ echo/ foxtrot/ golf/ hotel/",
        python_header(tmp.path(), "16 source files, 8 directories")
    );
    for _ in 0..10 {
        assert_eq!(
            fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
            expected
        );
    }
}

/// A tree of `n` directories that each hold two Python files.
fn tree_of_dirs(n: usize) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    for i in 0..n {
        let dir = tmp.path().join(format!("d{i:02}"));
        fs::create_dir_all(&dir).unwrap();
        for file in ["a.py", "b.py"] {
            fs::write(dir.join(file), "x = 1\n").unwrap();
        }
    }
    tmp
}

/// The summary listed ten directories and counted only those ten in its
/// header, so a tree with more read as if it had ten (#343).
#[test]
fn the_startup_summary_counts_the_dirs_it_leaves_out() {
    let tmp = tree_of_dirs(DIRS_SHOWN + 1);
    let expected = format!(
        "{}\n  dirs: d00/ d01/ d02/ d03/ d04/ d05/ d06/ d07/ d08/ d09/ and 1 more",
        python_header(tmp.path(), "22 source files, 11 directories")
    );
    assert_eq!(
        fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
        expected
    );

    let tmp = tree_of_dirs(DIRS_SHOWN);
    let expected = format!(
        "{}\n  dirs: d00/ d01/ d02/ d03/ d04/ d05/ d06/ d07/ d08/ d09/",
        python_header(tmp.path(), "20 source files, 10 directories")
    );
    assert_eq!(
        fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
        expected
    );
}

/// A tree holding each of `files`: a path relative to its root, and its
/// text.
fn tree_of(files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    for (file, text) in files {
        let path = tmp.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    tmp
}

/// A tree holding each of `files`, with one line of Python in it.
fn tree_of_files(files: &[&str]) -> tempfile::TempDir {
    let files: Vec<_> = files.iter().map(|file| (*file, "x = 1\n")).collect();
    tree_of(&files)
}

/// The `dirs:` line of the overview of `root`.
fn dirs_line(root: &Path) -> Option<String> {
    let text = fingerprint(root, WalkConfig::default(), far_off()).text;
    text.lines()
        .find(|line| line.starts_with("  dirs: "))
        .map(str::to_string)
}

/// A folder of tests, docs, examples or tooling is no part of what a project
/// is, however deep it lies and by whichever rule its name is known.
#[test]
fn the_dirs_line_leaves_out_folders_that_hold_no_source() {
    let aside = [
        "tests/unit",
        "web/__tests__",
        "Documentation/api",
        "docs_src/first",
        "app/mocks",
        "scripts",
    ];
    let files: Vec<String> = ["app", "app/latest"]
        .iter()
        .chain(&aside)
        .flat_map(|dir| [format!("{dir}/a.py"), format!("{dir}/b.py")])
        .collect();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let tmp = tree_of_files(&files);
    assert_eq!(
        dirs_line(tmp.path()).as_deref(),
        Some("  dirs: app/ app/latest/")
    );
}

/// A `**` stands for any number of directories, and pnpm lists its members in
/// a file of its own.
#[test]
fn a_member_at_any_depth_is_sampled() {
    let source = "export const a = 1;\n";
    for manifest in [
        (
            "package.json",
            "{\"workspaces\": [\"parts/**\", \"!parts/**/apart\"]}",
        ),
        (
            "pnpm-workspace.yaml",
            "packages:\n  - '.'\n  - parts/** # all\n  - \"!parts/**/apart\"\n",
        ),
    ] {
        let tmp = tree_of(&[
            ("package.json", "{}"),
            manifest,
            ("src/a.ts", source),
            ("src/b.ts", source),
            ("parts/near/package.json", "{}"),
            ("parts/near/src/a.ts", source),
            ("parts/far/off/package.json", "{}"),
            ("parts/far/off/src/a.ts", source),
            ("parts/far/off/src/b.ts", source),
            ("parts/far/apart/package.json", "{}"),
            ("parts/far/apart/src/a.ts", source),
        ]);
        assert_eq!(
            dirs_line(tmp.path()).as_deref(),
            Some("  dirs: parts/far/off/ src/ parts/near/"),
            "{manifest:?}"
        );
    }
}

/// The sources of a member lie deeper than those of its project, so a
/// workspace showed none of them (#532).
#[test]
fn a_workspace_is_sampled_by_its_members() {
    for (manifest, text, source) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"parts/*\"]\nexclude = [\"parts/apart\"]\n",
            "rs",
        ),
        (
            "package.json",
            "{\"workspaces\": [\"parts/*\", \"!parts/apart\"]}",
            "ts",
        ),
        (
            "package.json",
            "{\"workspaces\": {\"packages\": [\"parts/engine\", \"parts/s*\"]}}",
            "ts",
        ),
    ] {
        let tmp = tree_of(&[(manifest, text)]);
        for (dir, files) in [
            ("src", &["a", "b"][..]),
            ("parts/engine", &["src/a", "src/b", "src/deep/c"]),
            ("parts/small", &["src/a"]),
            ("parts/apart", &["src/a", "src/b"]),
            ("parts/no_package", &["src/a", "src/b"]),
        ] {
            let dir = tmp.path().join(dir);
            for file in files {
                let path = dir.join(file).with_extension(source);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, "").unwrap();
            }
            if dir.parent().unwrap().ends_with("parts") && !dir.ends_with("no_package") {
                fs::write(dir.join(manifest), "{}").unwrap();
            }
        }
        assert_eq!(
            dirs_line(tmp.path()).as_deref(),
            Some("  dirs: parts/engine/ src/ parts/small/"),
            "{text}"
        );
    }
}

#[test]
fn a_member_tilthignore_hides_is_not_sampled() {
    let tmp = tree_of(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
        ),
        (".tilthignore", "crates/b/\n"),
        ("crates/a/Cargo.toml", ""),
        ("crates/a/src/lib.rs", ""),
        ("crates/b/Cargo.toml", ""),
        ("crates/b/src/lib.rs", ""),
    ]);
    assert_eq!(dirs_line(tmp.path()).as_deref(), Some("  dirs: crates/a/"));
}

/// The overview counted the importers of a file among the 100 smallest,
/// and labelled `types.rs` of one crate with a name of the other's
/// (#532). Every importer cannot be counted within the limit, so it
/// counts none.
#[test]
fn the_overview_makes_no_claim_about_importers() {
    let user = "use crate::types::Match;\nuse engine::types::Lang;\n";
    let tmp = tree_of(&[
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\n\n[workspace]\nmembers = [\"engine\"]\n",
        ),
        ("src/main.rs", user),
        ("src/cli.rs", user),
        ("src/types.rs", "pub struct Match;\n"),
        ("engine/Cargo.toml", "[package]\nname = \"engine\"\n"),
        ("engine/src/lib.rs", "pub mod types;\n"),
        ("engine/src/types.rs", "pub struct Lang;\n"),
    ]);
    assert_eq!(
        fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
        format!(
            "[tilth] Rust project in {} — 5 source files, 2 directories\n  \
             dirs: src/ engine/\n  manifest: Cargo.toml (app)",
            shown::path(tmp.path())
        )
    );
}

/// The header counted the files of the top two directory levels and
/// called that the project's size (#383).
#[test]
fn the_file_count_covers_the_whole_tree() {
    let tmp = tree_of_files(&[
        "pkg/mod/a.py",
        "pkg/mod/b.py",
        "pkg/mod/sub/c.py",
        "pkg/mod/sub/deeper/d.py",
    ]);
    assert_eq!(
        fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
        format!(
            "{}\n  dirs: pkg/mod/",
            python_header(tmp.path(), "4 source files, 1 directory")
        )
    );
}

/// A `test_*.py` file below the root shows the Python test style with
/// either separator. The check looked for `/test_` in the path's text,
/// which a Windows path never holds (#428).
#[test]
fn a_python_test_file_in_a_subdirectory_shows_its_style() {
    let style_of = |file: &str| {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("pkg");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(file), "x = 1\n").unwrap();
        let deadline = Deadline::new(far_off());
        let sample = sample_files(tmp.path(), &[], WalkConfig::default(), deadline).unwrap();
        test_style(Ok(&sample), Some(Lang::Python), deadline)
    };
    assert_eq!(style_of("test_a.py"), Ok(Some("test_*.py".to_string())));
    assert_eq!(style_of("contest_a.py"), Ok(None));
    // `test_*.py` is a Python convention: a Go helper named `test_*.go`
    // does not show it.
    assert_eq!(style_of("test_helpers.go"), Ok(None));
}

/// The files of a source set lie deeper than the sample, so its folder
/// shows the style, in a project of a language that has source sets.
#[test]
fn a_source_set_of_tests_shows_its_style() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("src/commonTest/kotlin")).unwrap();
    let deadline = Deadline::new(far_off());
    let sample = sample_files(tmp.path(), &[], WalkConfig::default(), deadline).unwrap();
    let style = |lang| test_style(Ok(&sample), Some(lang), deadline);
    assert_eq!(style(Lang::Kotlin), Ok(Some("*Test*/".to_string())));
    assert_eq!(style(Lang::Go), Ok(None));
}

/// Rust keeps tests in the application's own files, so the line says so
/// when one of them holds the attribute that marks them.
#[test]
fn rust_tests_in_an_application_file_show_their_style() {
    let style_of = |source: &str| {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("lib.rs"), source).unwrap();
        let deadline = Deadline::new(far_off());
        let sample = sample_files(tmp.path(), &[], WalkConfig::default(), deadline).unwrap();
        test_style(Ok(&sample), Some(Lang::Rust), deadline)
    };
    assert_eq!(
        style_of("fn f() {}\n\n#[cfg(test)]\nmod tests {}\n"),
        Ok(Some("in-source #[cfg(test)]".to_string()))
    );
    assert_eq!(style_of("fn f() {}\n"), Ok(None));
}

/// The overview walked by hand, so it counted what `.tilthignore` hides
/// from every search (#383).
#[test]
fn the_overview_skips_what_tilthignore_hides() {
    let tmp = tree_of_files(&["app/a.py", "app/b.py", "gen/x.py", "gen/y.py", "gen/z.py"]);
    fs::write(tmp.path().join(".tilthignore"), "gen/\n").unwrap();
    assert_eq!(
        fingerprint(tmp.path(), WalkConfig::default(), far_off()).text,
        format!(
            "{}\n  dirs: app/",
            python_header(tmp.path(), "2 source files, 1 directory")
        )
    );
}

/// The count follows the gitignore setting, as every search does.
#[test]
fn the_file_count_follows_the_gitignore_setting() {
    let tmp = tree_of_files(&["app/a.py", "app/b.py", "gen/x.py"]);
    fs::write(tmp.path().join(".gitignore"), "gen/\n").unwrap();
    let header = |respect_gitignore| {
        let walk = WalkConfig {
            respect_gitignore,
            ..WalkConfig::default()
        };
        fingerprint(tmp.path(), walk, far_off())
            .text
            .lines()
            .next()
            .map(str::to_string)
    };
    assert_eq!(
        header(false),
        Some(python_header(tmp.path(), "3 source files, 1 directory"))
    );
    assert_eq!(
        header(true),
        Some(python_header(tmp.path(), "2 source files, 1 directory"))
    );
}

/// A walk that stops at its cap shows its count as a lower bound,
/// never as an exact size (#383). The walk's entries are the root, the
/// directory and its files, so a cap of four counts two of three files.
/// The cap holds on every run, so it cuts nothing a faster run would
/// have shown, and no deadline note names the count.
#[test]
fn a_count_cut_short_says_so() {
    let tmp = tree_of_files(&["app/a.py", "app/b.py", "app/c.py"]);
    let overview = |cap| {
        let overview = fingerprint_inner(
            tmp.path(),
            WalkConfig::default(),
            cap,
            Deadline::new(far_off()),
        );
        let header = overview.text.lines().next().map(str::to_string);
        (header, overview.cut)
    };
    assert_eq!(
        overview(4),
        (
            Some(python_header(tmp.path(), "2+ source files, 1 directory")),
            vec![]
        )
    );
    assert_eq!(
        overview(5),
        (
            Some(python_header(tmp.path(), "3 source files, 1 directory")),
            vec![]
        )
    );
}

/// The `deps:` line of a manifest with `n` dependencies.
fn deps_line(n: usize) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let deps: Vec<String> = (0..n).map(|i| format!("\"dep{i:02}\": \"1\"")).collect();
    fs::write(
        tmp.path().join("package.json"),
        format!("{{\"dependencies\": {{{}}}}}", deps.join(", ")),
    )
    .unwrap();
    let summary = fingerprint(tmp.path(), WalkConfig::default(), far_off()).text;
    summary
        .lines()
        .find(|line| line.starts_with("  deps: "))
        .unwrap_or_else(|| panic!("no deps line: {summary}"))
        .to_string()
}

/// The summary listed ten dependencies and said nothing of the rest
/// (#343).
#[test]
fn the_startup_summary_counts_the_deps_it_leaves_out() {
    assert_eq!(
        deps_line(DEPS_SHOWN + 1),
        "  deps: dep00, dep01, dep02, dep03, dep04, dep05, dep06, dep07, dep08, dep09, \
         and 1 more"
    );
    assert_eq!(
        deps_line(DEPS_SHOWN),
        "  deps: dep00, dep01, dep02, dep03, dep04, dep05, dep06, dep07, dep08, dep09"
    );
}

/// A manifest the overview could not read took the `git:` and
/// `tests:` lines with it: they were written for a manifest that parsed
/// and for none at all, and a manifest found but not parsed took
/// neither branch (#484). Each kind of manifest, broken, keeps every
/// line the tree shows without it, and adds a `manifest:` line that
/// says it could not be read.
#[test]
fn a_manifest_that_does_not_parse_keeps_the_other_lines() {
    // A NUL makes a file binary. `go.mod` is read line by line, so no
    // text breaks it.
    let broken: [(&str, &[u8]); 4] = [
        ("Cargo.toml", b"[package"),
        ("package.json", b"{broken"),
        ("go.mod", b"module x\0"),
        ("pyproject.toml", b"[project"),
    ];
    for (file, content) in broken {
        let repo = crate::git::tests::repo();
        let root = repo.path();
        // Git leaves the manifest out of its count of changed files, so
        // the `git:` line is the same with it and without it.
        fs::write(root.join(".git/info/exclude"), file).unwrap();
        for (path, text) in [
            ("app/a.py", "x = 1\n"),
            ("app/b.py", "from . import a\n"),
            ("app/c.py", "from . import a\n"),
            ("tests/test_a.py", "x = 1\n"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let without = fingerprint(root, WalkConfig::default(), far_off()).text;
        for line in ["\n  git: ", "\n  tests: "] {
            assert!(without.contains(line), "{without}");
        }

        fs::write(root.join(file), content).unwrap();
        let with = fingerprint(root, WalkConfig::default(), far_off());
        assert_eq!(
            with.text,
            format!("{without}\n  manifest: {file}, unreadable")
        );
        // A manifest that cannot be read is not one the deadline cut.
        assert_eq!(with.cut, []);
    }
}

/// Git's output was read only once git exited, and a pipe holds 64 KiB,
/// so a `git status` that printed more waited for the time limit, and the
/// line then said `clean` (#356).
#[test]
fn a_status_longer_than_a_pipe_is_counted() {
    let repo = crate::git::tests::repo();
    for i in 0..2500 {
        fs::write(
            repo.path()
                .join(format!("untracked-file-with-a-long-name-{i}.txt")),
            "",
        )
        .unwrap();
    }
    let line = git_context(repo.path(), Deadline::new(far_off()))
        .unwrap()
        .expect("a git line");
    assert!(line.ends_with(", 2500 uncommitted files"), "{line}");
}

/// A deadline only a hung git would miss.
fn far_off() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

/// The branch is named, and on a detached HEAD the short commit id,
/// each as git itself names it.
#[test]
fn the_git_line_names_the_branch_or_the_detached_commit() {
    let repo = crate::git::tests::repo();
    let dir = repo.path();
    git(dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
    let branch = git(dir, &["branch", "--show-current"]);
    assert_eq!(
        git_context(dir, Deadline::new(far_off())),
        Ok(Some(format!("branch {branch}, clean")))
    );

    git(dir, &["checkout", "-q", "--detach"]);
    let commit = git(dir, &["rev-parse", "--short", "HEAD"]);
    assert_eq!(
        git_context(dir, Deadline::new(far_off())),
        Ok(Some(format!("detached at {commit}, clean")))
    );
}

/// A `git:` line git could not finish in time is left out, so it never
/// calls a dirty checkout `clean` (#356).
#[test]
fn a_git_line_out_of_time_is_left_out() {
    let repo = crate::git::tests::repo();
    fs::write(repo.path().join("new.txt"), "").unwrap();
    let line = git_context(repo.path(), Deadline::new(far_off()))
        .unwrap()
        .expect("a git line");
    assert!(line.ends_with(", 1 uncommitted file"), "{line}");
    assert_eq!(
        git_context(repo.path(), Deadline::new(Instant::now())),
        Err(OutOfTime)
    );
}

/// The 250 ms budget was a log line: the overview measured its time,
/// wrote to stderr when it ran over, and did all the work anyway
/// (#385). Each part now checks the deadline, so one already past
/// starts no part at all. This tree has a line of every kind, so each
/// part is shown to have work to skip.
#[test]
fn a_deadline_already_past_gives_no_overview() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let walk = WalkConfig::default();
    let past = Deadline::new(Instant::now());
    let ahead = Deadline::new(far_off());

    assert!(count_sources(root, walk, COUNT_CAP, ahead).is_ok());
    assert!(count_sources(root, walk, COUNT_CAP, past).is_err());

    let sample = sample_files(root, &[], walk, ahead).unwrap();
    assert!(sample_files(root, &[], walk, past).is_err());

    let rust = Some(Lang::Rust);
    let tests = test_style(Ok(&sample), rust, ahead);
    assert!(tests.is_ok_and(|tests| tests.is_some()));
    assert_eq!(test_style(Ok(&sample), rust, past), Err(OutOfTime));
    // Without Rust the line reads no files, and still starts no later.
    let tests = test_style(Ok(&sample), None, ahead);
    assert!(tests.is_ok_and(|tests| tests.is_some()));
    assert_eq!(test_style(Ok(&sample), None, past), Err(OutOfTime));

    assert_eq!(
        fingerprint(root, walk, past.at),
        Overview {
            text: String::new(),
            cut: Part::ALL.to_vec(),
        }
    );
}

/// A clock for a deadline at `at`: its first `before` reads fall before
/// `at`, and every read from then on falls on it. It counts its reads
/// in `reads`. Git's runner reads the system clock, so `at` decides
/// whether git has time.
fn clock(at: Instant, before: usize, reads: &Cell<usize>) -> impl Fn() -> Instant + '_ {
    move || {
        let read = reads.get();
        reads.set(read + 1);
        if read < before {
            at.checked_sub(Duration::from_secs(1))
                .expect("an instant a second before the deadline")
        } else {
            at
        }
    }
}

/// The overview of `root` with a deadline at `at` that the overview's
/// clock reaches on its read number `before`, and how many times the
/// clock was read.
fn overview_by(root: &Path, at: Instant, before: usize) -> (Overview, usize) {
    let reads = Cell::new(0);
    let now = clock(at, before, &reads);
    let overview = fingerprint_inner(
        root,
        WalkConfig::default(),
        COUNT_CAP,
        Deadline { at, now: &now },
    );
    (overview, reads.get())
}

/// A Python project whose overview has a line of every kind but `git:`.
fn project_of_every_line() -> tempfile::TempDir {
    let tmp = tree_of_files(&["app/a.py", "app/b.py", "tests/test_a.py"]);
    fs::write(
        tmp.path().join("pyproject.toml"),
        "[project]\nname = \"app\"\ndependencies = [\"requests\"]\n",
    )
    .unwrap();
    tmp
}

/// The note was written whenever the clock was past the deadline at the
/// end, so a last part that started in time and ended late got it,
/// though it left nothing out (#433). Here the deadline falls at every
/// read of the clock in turn, from before the first check to after the
/// last one, and the note comes exactly when the overview lacks a line
/// or shows a lower bound.
#[test]
fn the_note_comes_only_when_the_overview_lacks_something() {
    let tmp = project_of_every_line();
    let at = far_off();
    let (whole, reads) = overview_by(tmp.path(), at, usize::MAX);
    assert_eq!(whole.cut, []);
    for line in ["  dirs: ", "  deps: ", "  tests: ", "  manifest: "] {
        assert!(whole.text.contains(line), "{}", whole.text);
    }

    for before in 0..=reads {
        let (overview, _) = overview_by(tmp.path(), at, before);
        assert_eq!(
            overview.deadline_note().is_some(),
            overview.text != whole.text,
            "deadline at read {before} of {reads}: {overview:?}"
        );
    }
}

/// A deadline that cuts the `git:` line and nothing else gives a note
/// that names it (#433).
#[test]
fn a_deadline_that_cuts_the_git_line_names_it() {
    let repo = crate::git::tests::repo();
    fs::write(repo.path().join("a.py"), "x = 1\n").unwrap();
    // Past on the system clock, which git reads; the overview's own
    // clock never reaches it.
    let (overview, _) = overview_by(repo.path(), Instant::now(), usize::MAX);
    assert_eq!(overview.cut, [Part::Git]);
    let note = overview.deadline_note().expect("a deadline note");
    assert!(note.ends_with(Part::Git.name()), "{note}");
}

/// Wherever the deadline falls, the overview names each part it cut:
/// an earlier deadline cuts every part a later one cut, every part is
/// cut by some deadline, and a file count cut short reads as a lower
/// bound.
#[test]
fn every_part_the_deadline_cuts_is_named() {
    let tmp = project_of_every_line();
    let at = far_off();
    let (whole, checks) = overview_by(tmp.path(), at, usize::MAX);
    assert_eq!(whole.cut, []);

    let mut named = Vec::new();
    let mut cut_later: Vec<Part> = Vec::new();
    for before in (0..=checks).rev() {
        let (overview, _) = overview_by(tmp.path(), at, before);
        assert!(
            cut_later.iter().all(|part| overview.cut.contains(part)),
            "a deadline at read {before} cut {:?}, one read later {cut_later:?}",
            overview.cut
        );
        if overview.cut.contains(&Part::SourceFiles) && !overview.text.is_empty() {
            let header = overview.text.lines().next().unwrap_or_default();
            assert!(header.contains("+ source"), "{header}");
        }
        for part in &overview.cut {
            if !named.contains(part) {
                named.push(*part);
            }
        }
        cut_later = overview.cut;
    }
    named.sort_by_key(|part| Part::ALL.iter().position(|p| p == part));
    assert_eq!(named, Part::ALL);
}

/// The overview of a tree of 100,000 small files, all within the
/// sample's depth, ends within its limit and one step. Wall time is
/// measured here, never asserted in CI.
#[test]
#[ignore = "measures wall time: cargo test --release -- --ignored a_tree_of_100k"]
fn a_tree_of_100k_files_ends_within_the_limit() {
    let tmp = tempfile::tempdir().unwrap();
    for d in 0..100 {
        let dir = tmp.path().join(format!("d{d:02}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..1000 {
            fs::write(dir.join(format!("f{f:04}.py")), "x = 1\n").unwrap();
        }
    }
    let start = Instant::now();
    let summary = fingerprint(tmp.path(), WalkConfig::default(), start + LIMIT).text;
    let elapsed = start.elapsed();
    println!("{}ms\n{summary}", elapsed.as_millis());
    assert!(elapsed < LIMIT + Duration::from_millis(50), "{elapsed:?}");
}

#[test]
fn test_fingerprint_empty_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let output = fingerprint(tmp.path(), WalkConfig::default(), far_off()).text;

    // Empty dir: should produce minimal output or empty
    // With 0 files and 0 modules, the header will say "0 source files"
    // but that's fine — it's still useful context
    assert!(
        output.is_empty() || output.contains("0 source files"),
        "empty dir should produce empty or minimal output, got: {output}"
    );
}
