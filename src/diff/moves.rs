//! Symbols that went from one file of a diff to another.

use std::collections::HashMap;

use tilth_core::OutlineKind;

use super::change::{ChangeType, Edit, FileOverlay, MatchConfidence, OtherEnd, Versions};
use super::matching::{Keyed, edit_between, same_text, similar_text};
use super::overlay::Unlinked;

/// A symbol change, by the index of its file and its index in that file.
type At = (usize, usize);

/// The deleted and the added symbols of one kind and name.
#[derive(Default)]
struct Namesakes<'a> {
    deleted: Vec<Keyed<'a, At>>,
    added: Vec<Keyed<'a, At>>,
}

/// What some deletions and additions of one name are to each other.
enum Link {
    Move {
        from: At,
        to: At,
        edit: Option<Edit>,
        confidence: MatchConfidence,
    },
    /// They fit each other equally well.
    Ambiguous(Vec<At>),
}

/// Cross-file move detection. A symbol deleted in one file and added in
/// another has moved when kind, qualified name and text agree, so a method
/// moves only within its own type. Texts are judged as inside one file: the
/// same structure is a move, and a similar text a move with an edit.
pub(super) fn cross_file_matching(files: Vec<Unlinked>) -> Vec<FileOverlay> {
    let (mut overlays, alone): (Vec<_>, Vec<_>) = files
        .into_iter()
        .map(|file| (file.overlay, file.alone))
        .unzip();
    let mut namesakes: HashMap<(OutlineKind, String), Namesakes> = HashMap::new();
    for (file, alone) in alone.iter().enumerate() {
        for (at, symbol) in alone {
            let change = &overlays[file].symbol_changes[*at];
            let name = (change.kind, change.qualified_name());
            let group = namesakes.entry(name).or_default();
            let side = match change.spans {
                Versions::Old(_) => &mut group.deleted,
                _ => &mut group.added,
            };
            side.push(((file, *at), symbol));
        }
    }
    // No change is in two links, so their order does not matter.
    for link in namesakes.into_values().flat_map(links) {
        match link {
            // Inside one file `match_symbols` has decided.
            Link::Move { from, to, .. } if from.0 == to.0 => {}
            Link::Move {
                from,
                to,
                edit,
                confidence,
            } => mark_moved(&mut overlays, from, to, edit, confidence),
            Link::Ambiguous(candidates) => {
                for (file, at) in candidates {
                    overlays[file].symbol_changes[at].match_confidence = MatchConfidence::Ambiguous;
                }
            }
        }
    }
    overlays
}

/// The links between symbols of one kind and name: first those with the same
/// text, then the most alike.
fn links(namesakes: Namesakes) -> Vec<Link> {
    let Namesakes {
        mut deleted,
        mut added,
    } = namesakes;
    let mut links = Vec::new();
    for (from, to) in same_text(&deleted, &added) {
        deleted.retain(|(at, _)| !from.contains(at));
        added.retain(|(at, _)| !to.contains(at));
        links.push(match (&from[..], &to[..]) {
            (&[from], &[to]) => Link::Move {
                from,
                to,
                edit: None,
                confidence: MatchConfidence::Structural,
            },
            _ => Link::Ambiguous([from, to].concat()),
        });
    }

    let mut similar = similar_text(&deleted, &added);
    while let Some(&((from, old), (to, new), score)) = similar.first() {
        let mut ends: Vec<At> = similar
            .iter()
            .take_while(|rival| rival.2 >= score)
            .map(|((from, _), (to, _), _)| [*from, *to])
            .filter(|ends| ends[0] == from || ends[1] == to)
            .flatten()
            .collect();
        ends.sort_unstable();
        ends.dedup();
        similar.retain(|((from, _), (to, _), _)| !ends.contains(from) && !ends.contains(to));
        links.push(if ends.len() == 2 {
            Link::Move {
                from,
                to,
                edit: Some(edit_between(old, new)),
                confidence: MatchConfidence::Fuzzy,
            }
        } else {
            Link::Ambiguous(ends)
        });
    }
    links
}

/// Marks the deletion `from` and the addition `to` as one move: each names
/// the other's file, and both hold the symbol's old and new side.
fn mark_moved(
    files: &mut [FileOverlay],
    from: At,
    to: At,
    edit: Option<Edit>,
    confidence: MatchConfidence,
) {
    let old_file = files[from.0].path_before().to_path_buf();
    let new_file = files[to.0].path.clone();
    let old = &files[from.0].symbol_changes[from.1];
    let old_sig = old.old_sig.clone();
    let new = &files[to.0].symbol_changes[to.1];
    let new_sig = new.new_sig.clone();
    let spans = Versions::Both(old.span(), new.span());
    for ((file, at), other) in [
        (from, OtherEnd::To(new_file)),
        (to, OtherEnd::From(old_file)),
    ] {
        let change = &mut files[file].symbol_changes[at];
        change.change = ChangeType::Moved { other, edit };
        change.match_confidence = confidence;
        change.spans = spans;
        change.old_sig.clone_from(&old_sig);
        change.new_sig.clone_from(&new_sig);
    }
}

#[cfg(test)]
mod tests {
    use crate::diff::sides::Source;
    use crate::diff::tests::{
        TOTAL, commit_all, diff_at, last_commit, repo_with, rows, rows_of, write_files,
    };
    use crate::git::tests::git;

    const OTHER_TOTAL: &str = "fn total(items: &[u32]) -> u32 {\n    db::query(\"select count(*) from orders\").rows().len() as u32\n}\n";

    #[test]
    fn a_symbol_with_the_same_body_moves_and_each_row_names_the_other_file() {
        // Comments and layout are no part of a body.
        let indented = TOTAL.replace("    sum\n", "    // Done.\n    sum\n");
        assert_eq!(
            rows(
                &[("a.rs", TOTAL), ("b.rs", "")],
                &[("a.rs", ""), ("b.rs", &indented)]
            ),
            [
                "a.rs: [↦] total L1 (to b.rs)",
                "b.rs: [↦] total L1 (from a.rs)"
            ]
        );
    }

    /// The old end is named by the path and the line it had then, though its
    /// file has another path now.
    #[test]
    fn a_move_out_of_a_renamed_file_names_the_old_path_and_lines() {
        let kept = "// A line that stays.\n".repeat(20);
        let dir = repo_with(&[("a.rs", &format!("{kept}{TOTAL}")), ("b.rs", "")]);
        git(dir.path(), &["mv", "a.rs", "z.rs"]);
        write_files(dir.path(), &[("z.rs", &kept), ("b.rs", TOTAL)]);
        commit_all(dir.path(), "rename one, move one");
        let out = diff_at(dir.path(), last_commit(), None).unwrap();
        assert_eq!(
            rows_of(&out),
            [
                "b.rs: [↦] total L1 (from a.rs)",
                "z.rs: [↦] total L21 (to b.rs)"
            ]
        );
        assert!(
            out.contains("z.rs (+0/\u{2212}7, renamed from a.rs, "),
            "{out}"
        );
        assert!(out.contains("; symbols: 1 moved (~"), "{out}");
    }

    /// `A::total` of a module and of an impl read alike, and a third symbol
    /// has their body, so which became which is not known. No file is the
    /// other end of its own move.
    #[test]
    fn a_symbol_never_moves_within_its_file() {
        let within = |head: &str| format!("{head} {{\n{TOTAL}}}\n");
        let before = [within("mod A"), within("mod B").replace("total", "sum")].concat();
        let rows = rows(&[("a.rs", &before)], &[("a.rs", &within("impl A"))]);
        let functions = rows.iter().filter(|row| row.contains("::"));
        let functions: Vec<&String> = functions.collect();
        assert_eq!(functions.len(), 3, "{rows:#?}");
        assert!(
            functions.iter().all(|row| row.contains("[?→]")),
            "{rows:#?}"
        );
    }

    #[test]
    fn a_symbol_with_a_similar_body_moves_with_a_change() {
        let longer = TOTAL.replace("    sum\n", "    sum += 1;\n    sum\n");
        assert_eq!(
            rows(
                &[("a.rs", TOTAL), ("b.rs", "")],
                &[("a.rs", ""), ("b.rs", &longer)]
            ),
            [
                "a.rs: [↦] total L1 (to b.rs; body, 7→8 lines)",
                "b.rs: [↦] total L1 (from a.rs; body, 7→8 lines)",
            ]
        );
    }

    #[test]
    fn a_move_with_another_signature_shows_both() {
        let wider = TOTAL.replace("u32", "u64");
        let signatures = "fn total(items: &[u32]) -> u32 → fn total(items: &[u64]) -> u64";
        assert_eq!(
            rows(
                &[("a.rs", TOTAL), ("b.rs", "")],
                &[("a.rs", ""), ("b.rs", &wider)]
            ),
            [
                format!("a.rs: [↦] total — {signatures} L1 (to b.rs)"),
                format!("b.rs: [↦] total — {signatures} L1 (from a.rs)"),
            ]
        );
    }

    #[test]
    fn a_symbol_with_another_body_is_a_deletion_and_an_addition() {
        assert_eq!(
            rows(
                &[("a.rs", TOTAL), ("b.rs", "")],
                &[("a.rs", ""), ("b.rs", OTHER_TOTAL)]
            ),
            [
                "a.rs: [-] total L1 (deleted, 7 lines)",
                "b.rs: [+] total L1 (new, 3 lines)"
            ]
        );
    }

    #[test]
    fn an_import_or_an_export_never_moves() {
        for (line, name) in [
            ("import { a } from './a';", "a.ts"),
            ("export * from './a';", "a.ts"),
        ] {
            let kept = "function kept() {}\n";
            let with = format!("{line}\n{kept}");
            let rows = rows(
                &[(name, &with), ("b.ts", kept)],
                &[(name, kept), ("b.ts", &with)],
            );
            let markers: Vec<&str> = rows.iter().filter_map(|r| r.split(' ').nth(1)).collect();
            assert_eq!(markers, ["[-]", "[+]"], "{rows:#?}");
        }
    }

    /// Three files lose or gain a `total`. The two with one body are a move,
    /// whichever file the third is.
    #[test]
    fn bodies_settle_which_of_several_symbols_moved() {
        let moved = ["(from", "(to"];
        for (gone, come, other_is_new) in [("a.rs", "b.rs", true), ("c.rs", "a.rs", false)] {
            let other = if gone == "a.rs" { "c.rs" } else { "b.rs" };
            let (before, after) = if other_is_new {
                ("", OTHER_TOTAL)
            } else {
                (OTHER_TOTAL, "")
            };
            let rows = rows(
                &[(gone, TOTAL), (come, ""), (other, before)],
                &[(gone, ""), (come, TOTAL), (other, after)],
            );
            for row in &rows {
                let is_other = row.starts_with(other);
                assert_eq!(
                    moved.iter().any(|m| row.contains(m)),
                    !is_other,
                    "{rows:#?}"
                );
                assert!(!row.contains("[?→]"), "{rows:#?}");
            }
            assert_eq!(rows.len(), 3, "{rows:#?}");
        }
    }

    /// Two files gain the body one lost: neither is known to be its move,
    /// also where both copies are edited alike.
    #[test]
    fn symbols_that_fit_equally_well_stay_ambiguous() {
        let edited = TOTAL.replace("sum += item", "sum += item + 1");
        for copy in [TOTAL, &edited] {
            let rows = rows(
                &[("a.rs", TOTAL), ("b.rs", ""), ("c.rs", "")],
                &[("a.rs", ""), ("b.rs", copy), ("c.rs", copy)],
            );
            assert_eq!(rows.len(), 3, "{rows:#?}");
            assert!(
                rows.iter().all(|row| row.contains("[?→] total")),
                "{rows:#?}"
            );
        }
    }

    /// A move keeps its owner: `A::run` gone from one file and `B::run` new
    /// in another are a deletion and an addition, while a top-level
    /// function that changes file is a move.
    #[test]
    fn a_move_across_files_keeps_the_symbol_s_owner() {
        let dir = repo_with(&[
            (
                "a.ts",
                "class A {\n  run() {\n    return 1;\n  }\n}\n\nfunction helper() {\n  return 2;\n}\n",
            ),
            ("b.ts", "class B {\n  stop() {\n    return 3;\n  }\n}\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("a.ts", "class A {\n}\n"),
                (
                    "b.ts",
                    "class B {\n  stop() {\n    return 3;\n  }\n  run() {\n    return 1;\n  }\n}\n\nfunction helper() {\n  return 2;\n}\n",
                ),
            ],
        );
        let out = diff_at(dir.path(), Source::Uncommitted, None).unwrap();
        assert!(out.contains("[-]      A::run"), "{out}");
        assert!(out.contains("[+]      B::run"), "{out}");
        assert!(out.contains("[↦]      helper"), "{out}");
    }
}
