//! Writes a grok [`Answer`], fitted to its budget when it has one, and
//! reads nothing.

use std::fmt::Write as _;
use std::path::Path;

use super::{Answer, Body};
use crate::budget::{Section, Sections};
use crate::format::{noun, rel};
use crate::scope::Fallback;
use crate::search::window;
use tilth_core::search::callees::ResolvedCallee;
use tilth_core::search::callers::CallerMatch;
use tilth_core::types::OutlineKind;

/// Print `answer` as compact markdown, its paths relative to `scope`.
///
/// `fallback` comes first, as a warning about the call does. Sections are
/// skipped when empty, and a heading counts what the caps left out
/// (`## callers (5 of 23)`). The caps bound each section's lines but not
/// their length, so a body of long lines can run far over a host's limit.
/// Over `budget`, the whole response, `fallback` included, keeps every
/// section's heading and the same number of its first lines, as many as
/// fit, and the last line names the definition's lines to read for the rest.
pub(crate) fn print(
    answer: &Answer,
    scope: &Path,
    fallback: Option<&Fallback>,
    budget: Option<u64>,
) -> String {
    let mut doc = grok_sections(answer, scope);
    if let Some(fallback) = fallback {
        doc.head.insert_str(0, &fallback.to_string());
    }
    let Some(budget) = budget else {
        return doc.render();
    };
    let target = &answer.target;
    let how = format!(
        "Read L{}-{} of {} with tilth_read for the whole definition.",
        target.start_line,
        target.end_line,
        rel(&target.path, scope)
    );
    doc.fit(budget, &how)
}

/// The lines of a body, with one in place of those the cap left out. A body
/// line holds no hit, so one longer than the line width shows its start.
fn body_entries(body: &Body) -> Vec<String> {
    let mut entries: Vec<String> = body
        .lines
        .iter()
        .map(|line| window::line(line, None).to_string())
        .collect();
    if body.left_out > 0 {
        let elision = format!(
            "... ({} {} elided — use tilth_read for full body)",
            body.left_out,
            noun(body.left_out, "line", "lines")
        );
        entries.insert(body.head, elision);
    }
    entries
}

#[expect(
    clippy::too_many_lines,
    reason = "renderers become functions of a result model in #311"
)]
fn grok_sections(result: &Answer, scope: &Path) -> Sections {
    let target_rel = rel(&result.target.path, scope);
    let mut doc = Sections {
        head: format!(
            "# grok: {} [{}:{}]\n",
            result.target.name, target_rel, result.target.start_line
        ),
        sections: Vec::new(),
    };
    let mut push = |heading: String, entries: Vec<String>| {
        let mut section = Section::new(heading, "");
        section.entries = entries;
        doc.sections.push(section);
    };

    if result.target.other_def_count > 0 {
        let (suffix, verb) = if result.target.other_def_count == 1 {
            ("", "matches")
        } else {
            ("s", "match")
        };
        push(
            format!(
                "\n> ambiguous: {} other definition{} {} this name — re-run with --scope to narrow\n",
                result.target.other_def_count, suffix, verb,
            ),
            Vec::new(),
        );
    }

    // Signature
    if let Some(sig) = &result.target.signature {
        push("\n## signature\n".to_string(), vec![sig.clone()]);
    }

    // Doc (1 line by default — caller can pass full doc if desired)
    if let Some(doc) = &result.target.doc {
        let first = doc.lines().next().unwrap_or("").trim();
        if !first.is_empty() {
            let first = window::line(first, None).to_string();
            push("\n## doc\n".to_string(), vec![first]);
        }
    }

    // Body — the target's own source. Skipped when empty (degenerate range)
    // or when caps suppressed it.
    if !result.body.lines.is_empty() {
        push("\n## body\n".to_string(), body_entries(&result.body));
    }

    // Delegate body — rendered immediately after the wrapper's own body
    // when the thin-wrapper predicate fired during assembly.
    if let Some((callee, callee_body)) = &result.delegate_body {
        let callee_rel = rel(&callee.file, scope);
        push(
            format!(
                "\n## delegate body — {}:{}\n",
                callee_rel, callee.start_line
            ),
            body_entries(callee_body),
        );
    }

    // Callees
    if !result.callees_internal.is_empty() || !result.callees_external.is_empty() {
        let internal_count = result.total_callees_internal;
        let external_count = result.total_callees_external;
        let mut entries = Vec::new();
        // Group internal callees by file so the agent sees the cross-file
        // dependency structure at a glance. BTreeMap keeps file order stable.
        let mut by_file: std::collections::BTreeMap<&Path, Vec<&ResolvedCallee>> =
            std::collections::BTreeMap::new();
        for c in &result.callees_internal {
            by_file.entry(c.file.as_path()).or_default().push(c);
        }
        for (file, mut callees) in by_file {
            callees.sort_by_key(|c| c.start_line);
            entries.push(format!("  {}", rel(file, scope)));
            for c in callees {
                let sig = c.signature.as_deref().unwrap_or("");
                entries.push(format!(
                    "    {:<20} [{}-{}]   {}",
                    c.name, c.start_line, c.end_line, sig
                ));
            }
        }
        for ext in &result.callees_external {
            entries.push(format!("{ext:<20} extern"));
        }
        let shown = result.callees_internal.len() + result.callees_external.len();
        let total = internal_count + external_count;
        if shown < total {
            entries.push(format!("... and {} more", total - shown));
        }
        for file in &result.callees_maybe_in {
            entries.push(format!(
                "callees may be defined in {} (over {}, not parsed)",
                rel(file, scope),
                tilth_core::source::max_file_size_label()
            ));
        }
        push(
            format!("\n## callees ({internal_count} internal, {external_count} extern)\n"),
            entries,
        );
    }

    // Callers
    if !result.callers.is_empty() {
        let mut entries = Vec::new();
        // Group callers by file — collapses the common case of multiple
        // call sites in the same file under one header.
        let mut by_file: std::collections::BTreeMap<&Path, Vec<&CallerMatch>> =
            std::collections::BTreeMap::new();
        for m in &result.callers {
            by_file.entry(m.path.as_path()).or_default().push(m);
        }
        for (file, mut callers) in by_file {
            callers.sort_by_key(|m| m.line);
            entries.push(format!("  {}", rel(file, scope)));
            for m in callers {
                entries.push(format!("    [{}]   in {}()", m.line, m.caller));
            }
        }
        if result.callers.len() < result.total_callers {
            entries.push(format!(
                "... and {} more",
                result.total_callers - result.callers.len()
            ));
        }
        // The note is part of the heading, so a budget that cuts callers
        // still says how the ones it shows were matched.
        let mut heading = format!(
            "\n## callers ({})\n",
            count_label(result.callers.len(), result.total_callers)
        );
        if result.callers_matched_by_name {
            let _ = writeln!(
                heading,
                "{}",
                crate::search::callers::matched_by_name_note(&result.target.name)
            );
        }
        push(heading, entries);
    }

    // Siblings
    if !result.siblings.is_empty() {
        let mut entries: Vec<String> = result
            .siblings
            .iter()
            .map(|s| {
                let label = s.signature.as_deref().unwrap_or_else(|| kind_label(s.kind));
                format!(
                    "{:<24} [{}-{}]   {}",
                    s.name, s.start_line, s.end_line, label
                )
            })
            .collect();
        if result.siblings.len() < result.total_siblings {
            entries.push(format!(
                "... and {} more",
                result.total_siblings - result.siblings.len()
            ));
        }
        push(format!("\n## siblings ({target_rel})\n"), entries);
    }

    // Tests
    if !result.tests.is_empty() {
        let mut entries: Vec<String> = result
            .tests
            .iter()
            .map(|t| {
                let r = rel(&t.path, scope);
                format!("{:<35} {}:{}", t.test_name, r, t.line)
            })
            .collect();
        if result.tests.len() < result.total_tests {
            entries.push(format!(
                "... and {} more",
                result.total_tests - result.tests.len()
            ));
        }
        let mut heading = format!(
            "\n## tests ({})\n",
            count_label(result.tests.len(), result.total_tests)
        );
        if result.tests_matched_by_name {
            let _ = writeln!(
                heading,
                "{}",
                crate::search::callers::matched_by_name_note(&result.target.name)
            );
        }
        push(heading, entries);
    }

    // The walk looked for the target's bare name, whatever qualified it.
    let held = crate::search::names_phrase([result.target.name.as_str()]);
    if let Some(sentence) = crate::search::skipped_files_note(&result.skipped_large, &held, scope) {
        push(format!("\n\n> {sentence}\n"), Vec::new());
    }

    doc
}

fn count_label(shown: usize, total: usize) -> String {
    if shown == total {
        total.to_string()
    } else {
        format!("{shown} of {total}")
    }
}

fn kind_label(kind: OutlineKind) -> &'static str {
    match kind {
        OutlineKind::Function => "fn",
        OutlineKind::Struct => "struct",
        OutlineKind::Class => "class",
        OutlineKind::Enum => "enum",
        OutlineKind::TypeAlias => "type",
        OutlineKind::Interface => "trait",
        OutlineKind::Constant => "const",
        OutlineKind::Variable | OutlineKind::ImmutableVariable => "var",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grok::{ResolvedTarget, SiblingEntry};
    use std::path::PathBuf;

    /// A body line longer than the line width shows its start and its
    /// length; a short one shows whole.
    #[test]
    fn a_long_body_line_shows_its_start() {
        let long = format!("let s = \"{}\";", "x".repeat(1000));
        let content = format!("fn f() {{\n{long}\n}}");
        let entries = body_entries(&Body::slice(&content, 1, 3, 60));
        assert_eq!(entries[0], "fn f() {");
        assert_eq!(
            entries[1],
            format!("{}… [1011 chars]", &long[..window::LINE_WIDTH])
        );
        assert_eq!(entries[2], "}");
    }

    #[test]
    fn print_marks_an_ambiguous_target() {
        let target = ResolvedTarget {
            name: "foo".into(),
            path: PathBuf::from("src/a.rs"),
            start_line: 5,
            end_line: 8,
            kind: OutlineKind::Function,
            signature: Some("fn foo()".into()),
            doc: None,
            other_def_count: 3,
        };
        let result = Answer {
            target,
            body: Body::slice("", 1, 1, 0),
            callees_internal: Vec::new(),
            callees_external: Vec::new(),
            callees_maybe_in: Vec::new(),
            callers: Vec::new(),
            siblings: Vec::new(),
            tests: Vec::new(),
            total_callees_internal: 0,
            total_callees_external: 0,
            total_callers: 0,
            callers_matched_by_name: false,
            total_siblings: 0,
            total_tests: 0,
            tests_matched_by_name: false,
            delegate_body: None,
            skipped_large: Vec::new(),
        };
        let out = print(&result, Path::new("."), None, None);
        assert!(out.contains("ambiguous: 3 other definitions match"));
    }

    #[test]
    fn print_counts_the_siblings_the_caps_left_out() {
        let target = ResolvedTarget {
            name: "f".into(),
            path: PathBuf::from("src/a.rs"),
            start_line: 1,
            end_line: 2,
            kind: OutlineKind::Function,
            signature: None,
            doc: None,
            other_def_count: 0,
        };
        // Manually construct a result where callers count > total displayed.
        let result = Answer {
            target,
            body: Body::slice("", 1, 1, 0),
            callees_internal: Vec::new(),
            callees_external: Vec::new(),
            callees_maybe_in: Vec::new(),
            callers: Vec::new(),
            siblings: vec![SiblingEntry {
                name: "peer".into(),
                kind: OutlineKind::Function,
                start_line: 5,
                end_line: 8,
                signature: None,
            }],
            tests: Vec::new(),
            total_callees_internal: 0,
            total_callees_external: 0,
            total_callers: 0,
            callers_matched_by_name: false,
            total_siblings: 17,
            total_tests: 0,
            tests_matched_by_name: false,
            delegate_body: None,
            skipped_large: Vec::new(),
        };
        let out = print(&result, Path::new("."), None, None);
        assert!(out.contains("... and 16 more"));
    }

    /// The printer takes only the answer: its code names no read.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the source it checks"
    )]
    fn the_printer_reads_nothing() {
        use crate::search::print::tests::{identifiers, READS};
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/grok/print.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let names = identifiers(&source[..source.find("#[cfg(test)]").unwrap()]);
        // `tilth_core::source` holds the size limit the callees note names
        // beside its reads, so the reads are named one by one.
        let reads: Vec<&str> = READS
            .into_iter()
            .filter(|r| *r != "source")
            .chain(["read", "read_source", "read_to_string", "OpenFile"])
            .filter(|r| names.contains(r))
            .collect();
        assert!(reads.is_empty(), "print.rs names {reads:?}");
    }
}
