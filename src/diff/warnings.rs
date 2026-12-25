//! What a diff warns about: a signature changed in several files, and the
//! callers of each one that changed.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tilth_core::{Walk, WalkConfig};

use super::change::{Edit, FileOverlay};

#[derive(Debug)]
pub(crate) enum Warning {
    /// One qualified name's signature changed in `count` files.
    SignatureInMany { name: String, count: u32 },
    /// The callers of a symbol whose signature changed; `at_least` when the
    /// count stopped at its bound.
    Blast {
        name: String,
        callers: usize,
        at_least: bool,
    },
    /// Files under `under` too large to search for callers of `names`.
    BlastSkipped {
        files: Vec<PathBuf>,
        names: Vec<String>,
        under: PathBuf,
    },
    /// Untracked files past [`super::untracked::CAP`], neither read nor shown.
    UntrackedLeftOut(usize),
}

/// Warn when the same symbol has its signature changed in several files.
/// Sorted, so the warnings come out in the same order every run.
pub(super) fn signature_warnings<'a>(
    overlays: impl IntoIterator<Item = &'a FileOverlay>,
) -> Vec<Warning> {
    let mut counts: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for overlay in overlays {
        for change in &overlay.symbol_changes {
            // The file a symbol moved from shows the change a second time.
            let signature = change.change.edit() == Some(Edit::Signature);
            if signature && !change.change.moved_away() {
                *counts.entry(change.qualified_name()).or_default() += 1;
            }
        }
    }

    counts
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(name, count)| Warning::SignatureInMany { name, count })
        .collect()
}

/// Call sites of one symbol after which a blast walk, a diff's or a write's
/// (`crate::blast`), stops looking for it. A write that touches a definition
/// always walks, so it must stay fast on a huge tree; past this many sites a
/// symbol's counts are labelled lower bounds.
pub(crate) const BLAST_STOP_AFTER: usize = 50;

/// Find callers of signature-changed symbols under `scope` and return
/// warnings. `scope` is the caller's root, or the cwd without one.
pub(super) fn compute_blast(
    overlays: &[FileOverlay],
    scope: &Path,
    walk: WalkConfig,
) -> Vec<Warning> {
    let sig_changed: HashSet<String> = overlays
        .iter()
        .flat_map(|o| o.symbol_changes.iter())
        .filter(|c| c.change.edit() == Some(Edit::Signature))
        .map(|c| c.name.clone())
        .collect();

    if sig_changed.is_empty() {
        return Vec::new();
    }

    let bloom = tilth_core::BloomFilterCache::new();

    // Each name stops at the same bound as a write's blast radius, so a
    // diff stays fast on a huge tree; that count then says it is a lower
    // bound, and the other names are still counted in full.
    let limits: std::collections::HashMap<String, usize> = sig_changed
        .iter()
        .map(|name| (name.clone(), BLAST_STOP_AFTER))
        .collect();
    let per_file = tilth_core::find_callers_batch(
        &sig_changed,
        Walk::new(scope, walk),
        &bloom,
        Some(&limits),
        |sites| {
            let mut counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for (target, _) in sites {
                *counts.entry(target).or_default() += 1;
            }
            counts
        },
    );
    let Ok(walked) = per_file else {
        return Vec::new();
    };
    // A file skipped for size may hold callers the counts miss.
    let skipped = (!walked.skipped_large.is_empty()).then(|| Warning::BlastSkipped {
        files: walked.skipped_large,
        names: sig_changed.into_iter().collect(),
        under: scope.to_path_buf(),
    });
    // Sorted by name so the lines come out in the same order every run.
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for file in walked.per_file {
        for (target, n) in file {
            *counts.entry(target).or_default() += n;
        }
    }
    counts
        .into_iter()
        .map(|(name, callers)| Warning::Blast {
            at_least: walked.retired.contains(&name),
            name,
            callers,
        })
        .chain(skipped)
        .collect()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
mod tests {
    use std::fs;

    use super::*;
    use crate::diff::sides::Source;
    use crate::diff::tests::{
        TOTAL, diff_from, repo_with, run_diff_in, setup_test_repo, write_files,
    };
    use crate::git::tests::git;

    /// The callers of a method are counted when its type was renamed along
    /// with its signature.
    #[test]
    fn a_changed_signature_in_a_renamed_type_has_a_blast() {
        let before = format!("struct A;\nimpl A {{\n{TOTAL}}}\n");
        let calls = "fn caller() {\n    A::total(&[]);\n}\n";
        let dir = repo_with(&[("a.rs", &before), ("calls.rs", calls)]);
        let after = before.replace("impl A", "impl B");
        let edited = after.replacen("fn total(", "fn total(scale: u32, ", 1);
        write_files(dir.path(), &[("a.rs", &edited)]);
        let out = diff_from(
            Source::Uncommitted,
            dir.path(),
            None,
            None,
            Some(WalkConfig::default()),
            0,
            None,
        )
        .unwrap();
        assert!(out.contains("(from A::total)"), "{out}");
        assert!(
            out.contains("blast: `total` signature changed — 1 caller may need updating"),
            "{out}"
        );
    }

    /// The blast line of a diff that changes `hello`'s signature, in a repo
    /// where `files` more files call `hello` three times each (and `main`
    /// calls it once).
    fn hello_blast_line(files: usize) -> String {
        let dir = setup_test_repo();
        let calls = "fn caller() {\n    hello();\n    hello();\n    hello();\n}\n";
        for i in 0..files {
            fs::write(dir.path().join(format!("src/c{i:02}.rs")), calls).unwrap();
        }
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-m", "callers"]);
        let main_rs = dir.path().join("src/main.rs");
        let content = fs::read_to_string(&main_rs).unwrap();
        fs::write(
            &main_rs,
            content.replace("fn hello() {", "fn hello(n: u8) {"),
        )
        .unwrap();

        let out = diff_from(
            Source::Uncommitted,
            dir.path(),
            None,
            None,
            Some(WalkConfig::default()),
            0,
            None,
        )
        .unwrap();
        out.lines()
            .find(|l| l.contains("blast: `hello`"))
            .unwrap_or_else(|| panic!("no blast line in:\n{out}"))
            .to_string()
    }

    #[test]
    fn diff_blast_under_the_bound_gives_the_exact_count() {
        let line = hello_blast_line(4);
        assert!(line.ends_with("— 13 callers may need updating"), "{line}");
    }

    #[test]
    fn diff_blast_that_hits_the_bound_says_at_least() {
        // 40 × 3 + 1 = 121 calls, past the bound the walk stops at.
        let line = hello_blast_line(40);
        assert!(line.contains("— at least "), "{line}");
    }

    /// Each changed symbol has its own allowance of call sites: the search
    /// stops counting a busy one at its bound and goes on to count a quiet
    /// one in full (#485).
    #[test]
    fn diff_blast_counts_a_quiet_symbol_beside_a_busy_one() {
        let calls = "fn caller() {\n    hello();\n    hello();\n    hello();\n}\n";
        let mut files = vec![
            (
                "src/main.rs".to_string(),
                "fn hello() {\n    1;\n}\n\nfn quiet() {\n    2;\n}\n".to_string(),
            ),
            (
                "src/zz.rs".to_string(),
                "fn a() {\n    quiet();\n    quiet();\n}\n".to_string(),
            ),
        ];
        for i in 0..40 {
            files.push((format!("src/c{i:02}.rs"), calls.to_string()));
        }
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let dir = repo_with(&files);
        write_files(
            dir.path(),
            &[(
                "src/main.rs",
                "fn hello(n: u8) {\n    1;\n}\n\nfn quiet(n: u8) {\n    2;\n}\n",
            )],
        );
        let out = diff_from(
            Source::Uncommitted,
            dir.path(),
            None,
            None,
            Some(WalkConfig::default()),
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains("blast: `hello` signature changed — at least "),
            "{out}"
        );
        assert!(
            out.contains("blast: `quiet` signature changed — 2 callers may need updating"),
            "{out}"
        );
    }

    /// The callers of a function that moved and takes other arguments break
    /// as those of one that stayed do. One move is one changed signature.
    #[test]
    fn a_move_with_another_signature_warns_about_its_callers() {
        let dir = repo_with(&[
            ("a.rs", TOTAL),
            ("b.rs", ""),
            ("c.rs", "fn call() {\n    total(&[]);\n}\n"),
        ]);
        let wider = TOTAL.replace("u32", "u64");
        write_files(dir.path(), &[("a.rs", ""), ("b.rs", &wider)]);
        let walk = Some(WalkConfig::default());
        let out = diff_from(Source::Uncommitted, dir.path(), None, None, walk, 0, None).unwrap();
        let blast = "⚠ blast: `total` signature changed — 1 caller may need updating";
        assert!(out.contains(blast), "{out}");
        assert!(!out.contains("⚠ warning"), "{out}");
    }

    /// A file over the size cap is not searched for callers; when it names
    /// a changed symbol, the blast says so.
    #[test]
    fn diff_blast_names_a_big_file_it_did_not_search() {
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
        let big = format!("{pad}fn b() {{\n    hello();\n}}\n");
        let dir = repo_with(&[
            ("src/main.rs", "fn hello() {\n    1;\n}\n"),
            ("src/big.rs", &big),
        ]);
        write_files(
            dir.path(),
            &[("src/main.rs", "fn hello(n: u8) {\n    1;\n}\n")],
        );
        let out = diff_from(
            Source::Uncommitted,
            dir.path(),
            None,
            None,
            Some(WalkConfig::default()),
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains(
                "⚠ blast: 1 file over 500 KB contains `hello` and was not searched: src/big.rs"
            ),
            "{out}"
        );
    }

    /// Blast counts the callers under the caller's root, not under the whole
    /// repository the root sits in.
    #[test]
    fn diff_blast_counts_callers_under_root_only() {
        let calls = "fn caller() {\n    hello();\n}\n";
        let dir = repo_with(&[
            ("app/src/main.rs", "fn hello() {\n    1;\n}\n"),
            ("app/src/c.rs", calls),
            ("other/c.rs", calls),
        ]);
        write_files(
            dir.path(),
            &[("app/src/main.rs", "fn hello(n: u8) {\n    1;\n}\n")],
        );
        let out = diff_from(
            Source::Uncommitted,
            &dir.path().join("app"),
            None,
            None,
            Some(WalkConfig::default()),
            0,
            None,
        )
        .unwrap();
        assert!(
            out.contains("blast: `hello` signature changed — 1 caller may need updating"),
            "{out}"
        );
    }

    /// Blast reads an untracked file as any added file: its callers count,
    /// and the file is listed.
    #[test]
    fn blast_reads_an_untracked_file_as_any_added_file() {
        let dir = repo_with(&[("src/lib.rs", "pub fn hello(a: i32) {}\n")]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "pub fn hello(a: i32, b: i32) {}\n"),
                ("src/new.rs", "fn call() {\n    hello(1, 2);\n}\n"),
            ],
        );

        let out = run_diff_in(dir.path(), Source::Uncommitted, None, None, true, None).unwrap();

        assert!(
            out.contains("\n## src/new.rs (+3/−0, untracked, 1 symbol)\n"),
            "{out}"
        );
        assert!(
            out.contains("blast: `hello` signature changed — 1 caller may need updating"),
            "{out}"
        );
    }
}
