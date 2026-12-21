use std::fmt::Write;
use std::path::Path;

use crate::budget::{Section, Sections};
use crate::format::{noun, rel};
use crate::types::estimate_tokens;
use tilth_core::shown;

use super::{
    Answer, ChangeType, CommitSummary, Conflict, DiffLine, DiffLineKind, FileOverlay, Function,
    MatchConfidence, Nothing, SymbolChange, Warning,
};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// The text of `answer`, fitted to `budget`. It reads nothing: no file, no
/// git, no clock.
pub(crate) fn print(answer: &Answer, budget: Option<u64>) -> String {
    let (text, files) = match answer {
        Answer::Nothing(nothing) => return nothing_line(nothing),
        Answer::Overview {
            label,
            files,
            warnings,
            expanded,
        } => (
            format_overview(files, warnings, label, expanded, budget),
            files.as_slice(),
        ),
        Answer::File { file, warnings } => (
            format_file_detail(file, warnings, budget),
            std::slice::from_ref(file),
        ),
        Answer::Function { file, function } => (
            format_function_detail(file, function, budget),
            std::slice::from_ref(file),
        ),
        Answer::Log {
            range,
            commits,
            now,
        } => return format_log(commits, range, *now, budget),
    };
    with_conflicts(text, files, budget)
}

fn nothing_line(nothing: &Nothing) -> String {
    match nothing {
        Nothing::Changes => "No changes.".to_string(),
        Nothing::InScope(scope) => format!("No changes in {scope}."),
        Nothing::Matching(term) => format!("No changes matching '{term}'."),
        Nothing::Commits => "No commits found.".to_string(),
    }
}

/// `text` and the conflict blocks of `files` after it. Those blocks join
/// after the fit, so with any of them the whole text is cut again to
/// `budget` by position.
fn with_conflicts(mut text: String, files: &[FileOverlay], budget: Option<u64>) -> String {
    let mut any = false;
    for file in files.iter().filter(|f| !f.conflicts.is_empty()) {
        text.push('\n');
        text.push_str(&format_conflicts(&file.conflicts, &file.path));
        any = true;
    }
    match budget {
        Some(budget) if any => crate::budget::apply(&text, budget),
        _ => text,
    }
}

/// Format a high-level overview of all changed files with per-symbol markers.
///
/// Layout:
/// ```text
/// # Diff: {source_label} — N files, M modified, K added (~X tokens)
///
/// ## path (N symbols)
///   [~:sig]  name — fn name(old) → fn name(new)    L42
///   [~]      Type::name                            L88  (body, 44→51 lines)
///   [+]      name                                  L120 (new, 18 lines)
///
/// ## package-lock.json (generated, N lines changed — summarized)
///
/// ## path (symbols unavailable: why a side could not be read)
///
/// ## [~] path:Type::name — body changed (L88-138)
///   -  90| removed line (old-file line number)
///   +  90| added line
/// ```
///
/// The sections at the end belong to the `expanded` symbols, after the
/// warnings.
///
/// Over `budget`, each section shows the same number of its first lines
/// (symbols, warnings or patch lines), as many as fit, under its heading, so
/// every file is still named while the headings alone fit
/// ([`Sections::fit`]).
fn format_overview(
    overlays: &[FileOverlay],
    warnings: &[Warning],
    source_label: &str,
    expanded: &[(usize, usize)],
    budget: Option<u64>,
) -> String {
    let scope = Path::new(".");

    // Count stats for header.
    let file_count = overlays.len();
    let mut fn_modified: usize = 0;
    let mut fn_added: usize = 0;
    for overlay in overlays {
        for change in &overlay.symbol_changes {
            match &change.change {
                ChangeType::BodyChanged | ChangeType::SignatureChanged => fn_modified += 1,
                ChangeType::Added => fn_added += 1,
                _ => {}
            }
        }
    }

    let header = |tokens: Option<u64>| {
        let mut header = format!(
            "# Diff: {} — {} {}, {} modified, {} added",
            source_label,
            file_count,
            noun(file_count, "file", "files"),
            fn_modified,
            fn_added,
        );
        if let Some(tokens) = tokens {
            let _ = write!(header, " (~{tokens} tokens)");
        }
        header.push('\n');
        header
    };
    let mut doc = Sections {
        head: header(None),
        sections: Vec::new(),
    };

    for overlay in overlays {
        let rel_path = rel(&overlay.path, scope);

        if overlay.is_binary {
            doc.sections
                .push(Section::new(format!("\n## {rel_path} (binary)\n"), "  "));
            continue;
        }

        if overlay.is_generated {
            let changed_lines = overlay.added + overlay.removed;
            let heading = format!(
                "\n## {rel_path} (generated, {changed_lines} {} changed — summarized)\n",
                noun(changed_lines, "line", "lines")
            );
            doc.sections.push(Section::new(heading, "  "));
            continue;
        }

        if let Some(error) = &overlay.read_error {
            let heading = format!("\n## {rel_path} (symbols unavailable: {error})\n");
            doc.sections.push(Section::new(heading, "  "));
            continue;
        }

        // Normal file — show non-Unchanged symbol changes.
        let visible: Vec<&SymbolChange> = overlay
            .symbol_changes
            .iter()
            .filter(|c| !matches!(c.change, ChangeType::Unchanged))
            .collect();

        let sym_count = visible.len();
        let symbols = noun(sym_count, "symbol", "symbols");
        let mut section = Section::new(format!("\n## {rel_path} ({sym_count} {symbols})\n"), "  ");
        section.entries = visible
            .iter()
            .map(|change| format!("  {}", format_symbol_line(change)))
            .collect();
        doc.sections.push(section);
    }

    // Warnings at the bottom, then the expanded symbols.
    doc.sections.extend(warnings_section(warnings));
    doc.sections
        .extend(expanded_sections(overlays, scope, expanded));

    // The header counts the tokens of the whole diff, whatever a budget keeps.
    let tokens = estimate_tokens(doc.render().len() as u64);
    doc.head = header(Some(tokens));
    fit(
        &doc,
        budget,
        "Narrow with search or scope, or pass a larger budget.",
    )
}

/// Format detailed view of a single file's diff, with per-symbol sections.
///
/// Layout:
/// ```text
/// # Diff: path — N symbols touched, +X/−Y lines
///
/// ## [~:sig] Type::name — signature changed (L42-93)
///   BEFORE: old_sig
///   AFTER:  new_sig
///   +  48| added line
///   -  49| removed line (old-file line number)
///      50| context line
///
/// ## [ ] unchanged_name (L100-120, unchanged)
///
/// ## outside symbols
///   +   3| use std::io;
/// ```
fn format_file_detail(overlay: &FileOverlay, warnings: &[Warning], budget: Option<u64>) -> String {
    let scope = Path::new(".");
    let rel_path = rel(&overlay.path, scope);

    let sym_touched: usize = overlay
        .symbol_changes
        .iter()
        .filter(|c| !matches!(c.change, ChangeType::Unchanged))
        .count();

    let symbols = overlay.read_error.as_ref().map_or_else(
        || {
            let symbols = noun(sym_touched, "symbol", "symbols");
            format!("{sym_touched} {symbols} touched")
        },
        |error| format!("symbols unavailable: {error}"),
    );
    let mut doc = Sections {
        head: format!(
            "# Diff: {rel_path} — {symbols}, +{}/\u{2212}{} lines\n",
            overlay.added, overlay.removed
        ),
        sections: Vec::new(),
    };

    for change in &overlay.symbol_changes {
        let (line, end_line) = change.span();
        let name = change.qualified_name();

        doc.sections
            .push(if matches!(change.change, ChangeType::Unchanged) {
                Section::new(
                    format!("\n## [ ] {name} (L{line}-{end_line}, unchanged)\n"),
                    "  ",
                )
            } else {
                change_section(&name, change)
            });
    }

    // Lines no symbol holds: all of a text file, or imports and comments
    // between symbols. A file with no symbols needs no heading for them.
    if !overlay.other_lines.is_empty() {
        let heading = if overlay.symbol_changes.is_empty() {
            "\n"
        } else {
            "\n## outside symbols\n"
        };
        let mut section = Section::new(heading, "  ");
        section.entries = diff_entries(&overlay.other_lines).collect();
        doc.sections.push(section);
    }

    doc.sections.extend(warnings_section(warnings));

    let how = format!("Scope to {rel_path}:<symbol> for one symbol, or pass a larger budget.");
    fit(&doc, budget, &how)
}

/// Format detailed view of the one function of a file's diff that `function`
/// found, or why it found none.
fn format_function_detail(
    overlay: &FileOverlay,
    function: &Function,
    budget: Option<u64>,
) -> String {
    let change = match function {
        Function::NotFound(fn_name) => {
            let why = overlay
                .read_error
                .as_ref()
                .map_or_else(String::new, |error| {
                    format!(" (symbols unavailable: {error})")
                });
            return format!(
                "# Diff: {} — `{fn_name}` not found in diff{why}",
                shown::path(&overlay.path)
            );
        }
        Function::Found(i) => &overlay.symbol_changes[*i],
        Function::Ambiguous {
            name: fn_name,
            matches,
        } => {
            let names: Vec<String> = matches
                .iter()
                .map(|&i| overlay.symbol_changes[i].qualified_name())
                .collect();
            return format!(
                "# Diff: {} — `{fn_name}` is ambiguous: {}. Name one as path:Type::{fn_name}",
                shown::path(&overlay.path),
                names.join(", ")
            );
        }
    };

    let marker = format_marker(&change.change, &change.match_confidence);
    let label = change_type_label(&change.change);
    let (line, end_line) = change.span();
    let name = change.qualified_name();

    let path = shown::path(&overlay.path);
    let mut section = Section::new(format!("  {name} ({label})\n"), "  ");
    section.entries = signature_entries(change)
        .into_iter()
        .chain(diff_entries(&change.lines))
        .collect();
    let doc = Sections {
        head: format!("# Diff: {path} — {marker} {name} (L{line}-{end_line})\n"),
        sections: vec![section],
    };
    let how =
        format!("Read L{line}-{end_line} of {path} with tilth_read, or pass a larger budget.");
    fit(&doc, budget, &how)
}

/// Format merge conflict blocks for a file.
///
/// Layout:
/// ```text
/// # Conflicts: N in path
///
/// ## fn enclosing_name (LN)
///   OURS:
///     ...
///   THEIRS:
///     ...
/// ```
fn format_conflicts(conflicts: &[Conflict], path: &Path) -> String {
    let scope = Path::new(".");
    let rel_path = rel(path, scope);

    let mut out = String::new();
    let _ = writeln!(out, "# Conflicts: {} in {rel_path}", conflicts.len());

    for conflict in conflicts {
        let fn_label = conflict.enclosing_fn.as_deref().unwrap_or("<top level>");
        let cline = conflict.line;
        let _ = writeln!(out, "\n## {fn_label} (L{cline})");
        let _ = writeln!(out, "  OURS:");
        for l in conflict.ours.lines() {
            let _ = writeln!(out, "    {l}");
        }
        let _ = writeln!(out, "  THEIRS:");
        for l in conflict.theirs.lines() {
            let _ = writeln!(out, "    {l}");
        }
    }

    out
}

/// Format a git log range as a structured summary.
///
/// Layout:
/// ```text
/// # Log: range — N commits, M files, K functions touched
///
/// ## abc1234 — "message" (2h ago, @author)
///   path:  [~:sig] name, [+] name
/// ```
///
/// Each commit's age counts to `now`, in seconds since the Unix epoch.
fn format_log(summaries: &[CommitSummary], scope: &str, now: i64, budget: Option<u64>) -> String {
    let path_scope = Path::new(".");

    let total_files: usize = summaries.iter().map(|s| s.overlays.len()).sum();
    let total_fns: usize = summaries
        .iter()
        .flat_map(|s| s.overlays.iter())
        .flat_map(|o| o.symbol_changes.iter())
        .filter(|c| !matches!(c.change, ChangeType::Unchanged))
        .count();

    let n_commits = summaries.len();
    let mut doc = Sections {
        head: format!(
            "# Log: {scope} — {n_commits} {}, {total_files} {}, {total_fns} {} touched\n",
            noun(n_commits, "commit", "commits"),
            noun(total_files, "file", "files"),
            noun(total_fns, "function", "functions"),
        ),
        sections: Vec::new(),
    };

    for summary in summaries {
        let short_hash = &summary.hash[..summary.hash.len().min(7)];
        let age = format_age(now - summary.timestamp);
        let mut section = Section::new(
            format!(
                "\n## {short_hash} — \"{}\" ({age}, @{})\n",
                summary.message, summary.author
            ),
            "  ",
        );

        for overlay in &summary.overlays {
            let rel_path = rel(&overlay.path, path_scope);
            let changed: Vec<&SymbolChange> = overlay
                .symbol_changes
                .iter()
                .filter(|c| !matches!(c.change, ChangeType::Unchanged))
                .collect();

            if changed.is_empty() {
                continue;
            }

            let markers: Vec<String> = changed
                .iter()
                .map(|c| {
                    format!(
                        "{} {}",
                        format_marker(&c.change, &c.match_confidence),
                        c.qualified_name()
                    )
                })
                .collect();
            section
                .entries
                .push(format!("  {rel_path}:  {}", markers.join(", ")));
        }
        doc.sections.push(section);
    }

    fit(
        &doc,
        budget,
        "Narrow the range or scope, or pass a larger budget.",
    )
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Build the bracket marker for a symbol change.
/// `Ambiguous` confidence overrides to `[?→]` regardless of change type.
fn format_marker(change: &ChangeType, confidence: &MatchConfidence) -> String {
    if matches!(confidence, MatchConfidence::Ambiguous(_)) {
        return "[?→]".to_string();
    }
    match change {
        ChangeType::Added => "[+]".to_string(),
        ChangeType::Deleted => "[-]".to_string(),
        ChangeType::BodyChanged => "[~]".to_string(),
        ChangeType::SignatureChanged => "[~:sig]".to_string(),
        ChangeType::Renamed { .. } => "[→]".to_string(),
        ChangeType::Moved { .. } => "[↦]".to_string(),
        ChangeType::RenamedAndMoved { .. } => "[→↦]".to_string(),
        ChangeType::Unchanged => "[ ]".to_string(),
    }
}

/// Number of lines in a span.
fn span_len((start, end): (u32, u32)) -> u32 {
    end.saturating_sub(start) + 1
}

/// Format one symbol change as a single overview line (used inside file sections).
fn format_symbol_line(change: &SymbolChange) -> String {
    let marker = format_marker(&change.change, &change.match_confidence);
    let (line_no, _) = change.span();

    let mut s = format!("{marker:<8} {}", change.qualified_name());

    // A signature already holds the name, so it follows the name whole.
    if matches!(change.change, ChangeType::SignatureChanged) {
        if let (Some(old), Some(new)) = (&change.old_sig, &change.new_sig) {
            let _ = write!(s, " — {old} → {new}");
        }
    }

    // Line number at column ~50, at least two spaces after the text.
    let pad = 50usize.saturating_sub(s.chars().count()).max(2);
    let _ = write!(s, "{:>pad$}L{line_no}", "");

    // Trailing annotation.
    match &change.change {
        ChangeType::BodyChanged => {
            if let (Some(old), Some(new)) = (change.old_span, change.new_span) {
                let (old, new) = (span_len(old), span_len(new));
                let lines = noun(new, "line", "lines");
                let _ = write!(s, "  (body, {old}→{new} {lines})");
            }
        }
        ChangeType::Added => {
            if let Some(new) = change.new_span {
                let new = span_len(new);
                let _ = write!(s, "  (new, {new} {})", noun(new, "line", "lines"));
            }
        }
        ChangeType::Deleted => {
            if let Some(old) = change.old_span {
                let old = span_len(old);
                let _ = write!(s, "  (deleted, {old} {})", noun(old, "line", "lines"));
            }
        }
        _ => {}
    }

    s
}

/// Human-readable label for a change type.
fn change_type_label(change: &ChangeType) -> &'static str {
    match change {
        ChangeType::Added => "added",
        ChangeType::Deleted => "deleted",
        ChangeType::BodyChanged => "body changed",
        ChangeType::SignatureChanged => "signature changed",
        ChangeType::Renamed { .. } => "renamed",
        ChangeType::Moved { .. } => "moved",
        ChangeType::RenamedAndMoved { .. } => "renamed and moved",
        ChangeType::Unchanged => "unchanged",
    }
}

/// One changed symbol's section, under `name`: its heading, any signature
/// change, and its patch lines.
fn change_section(name: &str, change: &SymbolChange) -> Section {
    let (line, end_line) = change.span();
    let marker = format_marker(&change.change, &change.match_confidence);
    let label = change_type_label(&change.change);
    let mut section = Section::new(
        format!("\n## {marker} {name} — {label} (L{line}-{end_line})\n"),
        "  ",
    );
    section.entries = signature_entries(change)
        .into_iter()
        .chain(diff_entries(&change.lines))
        .collect();
    section
}

/// The sections of the `expanded` symbols, each named `path:symbol` as a
/// scope names it.
fn expanded_sections(
    overlays: &[FileOverlay],
    scope: &Path,
    expanded: &[(usize, usize)],
) -> Vec<Section> {
    expanded
        .iter()
        .map(|&(file, symbol)| {
            let overlay = &overlays[file];
            let change = &overlay.symbol_changes[symbol];
            let name = format!("{}:{}", rel(&overlay.path, scope), change.qualified_name());
            change_section(&name, change)
        })
        .collect()
}

/// BEFORE and AFTER lines for a signature change.
fn signature_entries(change: &SymbolChange) -> Vec<String> {
    if !matches!(change.change, ChangeType::SignatureChanged) {
        return Vec::new();
    }
    let before = change.old_sig.iter().map(|sig| format!("  BEFORE: {sig}"));
    let after = change.new_sig.iter().map(|sig| format!("  AFTER:  {sig}"));
    before.chain(after).collect()
}

/// Diff lines with +/-/space prefixes and their file line numbers: the
/// old file's for a removed line, the new file's otherwise.
fn diff_entries(lines: &[DiffLine]) -> impl Iterator<Item = String> + '_ {
    lines.iter().map(|dl| {
        let prefix = match dl.kind {
            DiffLineKind::Added => '+',
            DiffLineKind::Removed => '-',
            DiffLineKind::Context => ' ',
        };
        format!("  {prefix}{:>4}| {}", dl.line, dl.content)
    })
}

/// The warnings, after a blank line, or no section when there are none.
fn warnings_section(warnings: &[Warning]) -> Option<Section> {
    (!warnings.is_empty()).then(|| {
        let mut section = Section::new("\n", "");
        section.entries = warnings
            .iter()
            .filter_map(warning_line)
            .map(|w| format!("⚠ {w}"))
            .collect();
        section
    })
}

/// One warning's line; none for a skip note with no file to name.
fn warning_line(warning: &Warning) -> Option<String> {
    Some(match warning {
        Warning::SignatureInMany { name, count } => {
            format!("warning: `{name}` signature changed in {count} locations — check callers")
        }
        Warning::Blast {
            name,
            callers,
            at_least,
        } => format!(
            "blast: `{name}` signature changed — {}{callers} {} may need updating",
            if *at_least { "at least " } else { "" },
            noun(*callers, "caller", "callers")
        ),
        Warning::BlastSkipped {
            files,
            names,
            under,
        } => {
            let held = crate::search::names_phrase(names.iter().map(String::as_str));
            let note = crate::search::skipped_files_note(files, &held, under)?;
            format!("blast: {note}")
        }
        Warning::UntrackedLeftOut(n) => format!(
            "{n} more untracked {} not shown; narrow with scope",
            noun(*n, "file", "files")
        ),
    })
}

/// The whole of `doc`, or `doc` fitted to `budget` when there is one.
fn fit(doc: &Sections, budget: Option<u64>, how: &str) -> String {
    budget.map_or_else(|| doc.render(), |budget| doc.fit(budget, how))
}

/// Format a duration in seconds as a human-readable age string.
fn format_age(secs: i64) -> String {
    let secs = secs.max(0) as u64;
    if secs < 60 {
        return format!("{secs}s ago");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m ago");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    format!("{days}d ago")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{
        ChangeType, Conflict, DiffLine, DiffLineKind, FileOverlay, MatchConfidence, SymbolChange,
    };
    use std::path::PathBuf;
    use tilth_core::types::OutlineKind;

    fn make_overlay(path: &str, changes: Vec<SymbolChange>) -> FileOverlay {
        FileOverlay {
            path: PathBuf::from(path),
            old_path: None,
            symbol_changes: changes,
            other_lines: Vec::new(),
            added: 0,
            removed: 0,
            conflicts: Vec::new(),
            is_generated: false,
            is_binary: false,
            read_error: None,
            untracked: false,
        }
    }

    fn make_change(name: &str, change: ChangeType) -> SymbolChange {
        SymbolChange {
            name: name.to_string(),
            parent: String::new(),
            kind: OutlineKind::Function,
            change,
            match_confidence: MatchConfidence::Exact,
            old_span: Some((42, 51)),
            new_span: Some((42, 53)),
            old_sig: None,
            new_sig: None,
            lines: Vec::new(),
        }
    }

    fn make_sig_change(name: &str, old: &str, new: &str) -> SymbolChange {
        SymbolChange {
            name: name.to_string(),
            parent: String::new(),
            kind: OutlineKind::Function,
            change: ChangeType::SignatureChanged,
            match_confidence: MatchConfidence::Exact,
            old_span: Some((42, 51)),
            new_span: Some((42, 51)),
            old_sig: Some(old.to_string()),
            new_sig: Some(new.to_string()),
            lines: Vec::new(),
        }
    }

    // 1. All 6 change types produce correct markers
    #[test]
    fn test_overview_markers() {
        let changes = vec![
            make_change("fn_added", ChangeType::Added),
            make_change("fn_deleted", ChangeType::Deleted),
            make_change("fn_body", ChangeType::BodyChanged),
            make_sig_change("fn_sig", "old", "new"),
            make_change(
                "fn_renamed",
                ChangeType::Renamed {
                    old_name: "old_fn".to_string(),
                },
            ),
            make_change(
                "fn_moved",
                ChangeType::Moved {
                    old_path: PathBuf::from("old.rs"),
                },
            ),
        ];
        let overlay = make_overlay("src/lib.rs", changes);
        let out = format_overview(&[overlay], &[], "HEAD", &[], None);
        assert!(out.contains("[+]"), "missing [+]:\n{out}");
        assert!(out.contains("[-]"), "missing [-]:\n{out}");
        assert!(out.contains("[~]"), "missing [~]:\n{out}");
        assert!(out.contains("[~:sig]"), "missing [~:sig]:\n{out}");
        assert!(out.contains("[→]"), "missing [→]:\n{out}");
        assert!(out.contains("[↦]"), "missing [↦]:\n{out}");
    }

    // 2. Ambiguous confidence → [?→]
    #[test]
    fn test_overview_ambiguous_marker() {
        let mut change = make_change("fn_ambig", ChangeType::Added);
        change.match_confidence = MatchConfidence::Ambiguous(3);
        let overlay = make_overlay("src/lib.rs", vec![change]);
        let out = format_overview(&[overlay], &[], "HEAD", &[], None);
        assert!(out.contains("[?→]"), "expected [?→]:\n{out}");
    }

    // 3. Warnings appended at bottom
    #[test]
    fn test_overview_warnings() {
        let overlay = make_overlay("src/lib.rs", vec![]);
        let warnings = vec![Warning::SignatureInMany {
            name: "foo".to_string(),
            count: 2,
        }];
        let out = format_overview(&[overlay], &warnings, "HEAD", &[], None);
        assert!(
            out.contains("⚠ warning: `foo` signature changed in 2 locations — check callers"),
            "warnings not appended:\n{out}"
        );
        let warn_pos = out.find("warning: `foo`").unwrap();
        let file_pos = out.find("## src/lib.rs").unwrap();
        assert!(warn_pos > file_pos, "warning before file section:\n{out}");
    }

    // 4. Generated files show one-line summary
    #[test]
    fn test_overview_generated() {
        let mut overlay = make_overlay("package-lock.json", vec![]);
        // The counts come from the patch; a generated file has no symbols.
        overlay.added = 1;
        overlay.removed = 1;
        overlay.is_generated = true;
        let out = format_overview(&[overlay], &[], "HEAD", &[], None);
        assert!(out.contains("generated"), "missing 'generated':\n{out}");
        assert!(
            out.contains("lines changed"),
            "missing 'lines changed':\n{out}"
        );
        assert!(
            out.contains("2 lines changed"),
            "expected 2 changed lines:\n{out}"
        );
    }

    // 5. Binary files show "(binary)"
    #[test]
    fn test_overview_binary() {
        let mut overlay = make_overlay("image.png", vec![]);
        overlay.is_binary = true;
        let out = format_overview(&[overlay], &[], "HEAD", &[], None);
        assert!(out.contains("(binary)"), "missing (binary):\n{out}");
    }

    // 6. Small budget truncates with "... truncated"
    #[test]
    fn test_overview_budget() {
        let changes = vec![
            make_change("fn_a", ChangeType::Added),
            make_change("fn_b", ChangeType::BodyChanged),
            make_change("fn_c", ChangeType::Deleted),
        ];
        let overlay = make_overlay("src/lib.rs", changes);
        let out = format_overview(&[overlay], &[], "HEAD", &[], Some(5));
        assert!(out.contains("truncated"), "expected truncation:\n{out}");
    }

    // 7. Unchanged symbols NOT shown in overview
    #[test]
    fn test_overview_unchanged_hidden() {
        let changes = vec![
            make_change("fn_changed", ChangeType::BodyChanged),
            make_change("fn_unchanged", ChangeType::Unchanged),
        ];
        let overlay = make_overlay("src/lib.rs", changes);
        let out = format_overview(&[overlay], &[], "HEAD", &[], None);
        assert!(out.contains("fn_changed"), "changed fn missing:\n{out}");
        assert!(
            !out.contains("fn_unchanged"),
            "unchanged fn should be hidden:\n{out}"
        );
    }

    // 8. Multiple files — correct file count, both paths present
    #[test]
    fn test_overview_multiple_files() {
        let overlay_a = make_overlay("src/a.rs", vec![make_change("fn_a", ChangeType::Added)]);
        let overlay_b = make_overlay(
            "src/b.rs",
            vec![make_change("fn_b", ChangeType::BodyChanged)],
        );
        let out = format_overview(&[overlay_a, overlay_b], &[], "HEAD", &[], None);
        assert!(out.contains("2 files"), "wrong file count:\n{out}");
        assert!(out.contains("src/a.rs"), "missing a.rs:\n{out}");
        assert!(out.contains("src/b.rs"), "missing b.rs:\n{out}");
    }

    // 9. Signature annotation shows old→new for [~:sig]
    #[test]
    fn test_overview_signature_annotation() {
        let change = make_sig_change("process", "fn process(x: i32)", "fn process(x: i64)");
        let overlay = make_overlay("src/lib.rs", vec![change]);
        let out = format_overview(&[overlay], &[], "HEAD", &[], None);
        assert!(out.contains("[~:sig]"), "missing sig marker:\n{out}");
        assert!(
            out.contains("fn process(x: i32)"),
            "missing old sig:\n{out}"
        );
        assert!(
            out.contains("fn process(x: i64)"),
            "missing new sig:\n{out}"
        );
        assert!(out.contains('→'), "missing arrow:\n{out}");
    }

    /// The function view of the symbol `name` names in `overlay`.
    fn function_detail(overlay: &FileOverlay, name: &str, budget: Option<u64>) -> String {
        format_function_detail(overlay, &crate::diff::function(overlay, name), budget)
    }

    fn line(kind: DiffLineKind, line: u32, content: &str) -> DiffLine {
        DiffLine {
            kind,
            line,
            content: content.to_string(),
        }
    }

    // 10. File detail header — symbol count and the patch's +N/-N
    #[test]
    fn test_file_detail_header() {
        let mut overlay = make_overlay(
            "src/lib.rs",
            vec![make_change("foo", ChangeType::BodyChanged)],
        );
        overlay.added = 2;
        overlay.removed = 1;
        let out = format_file_detail(&overlay, &[], None);
        assert!(
            out.starts_with("# Diff: src/lib.rs — 1 symbol touched, +2/\u{2212}1 lines"),
            "bad header:\n{out}"
        );
    }

    // 11. File detail — +/-/space prefixes with each line's own number
    #[test]
    fn test_file_detail_diff_lines() {
        let mut change = make_change("foo", ChangeType::BodyChanged);
        change.lines = vec![
            line(DiffLineKind::Removed, 44, "removed line"),
            line(DiffLineKind::Added, 44, "added line"),
            line(DiffLineKind::Context, 45, "context line"),
        ];
        let mut overlay = make_overlay("src/lib.rs", vec![change]);
        overlay.other_lines = vec![line(DiffLineKind::Added, 3, "use x;")];
        let out = format_file_detail(&overlay, &[], None);
        assert!(out.contains("  -  44| removed line"), "{out}");
        assert!(out.contains("  +  44| added line"), "{out}");
        assert!(out.contains("     45| context line"), "{out}");
        assert!(out.contains("## outside symbols\n  +   3| use x;"), "{out}");
    }

    // 12. File detail — BEFORE/AFTER labels for sig change
    #[test]
    fn test_file_detail_before_after() {
        let overlay = make_overlay(
            "src/lib.rs",
            vec![make_sig_change("foo", "foo(x: i32)", "foo(x: i64)")],
        );
        let out = format_file_detail(&overlay, &[], None);
        assert!(out.contains("BEFORE:"), "missing BEFORE:\n{out}");
        assert!(out.contains("AFTER:"), "missing AFTER:\n{out}");
        assert!(out.contains("foo(x: i32)"), "missing old sig:\n{out}");
        assert!(out.contains("foo(x: i64)"), "missing new sig:\n{out}");
    }

    // 13. File detail — [ ] marker for unchanged symbols
    #[test]
    fn test_file_detail_unchanged_context() {
        let changes = vec![
            make_change("fn_changed", ChangeType::BodyChanged),
            make_change("fn_unchanged", ChangeType::Unchanged),
        ];
        let overlay = make_overlay("src/lib.rs", changes);
        let out = format_file_detail(&overlay, &[], None);
        assert!(
            out.contains("[ ] fn_unchanged"),
            "missing unchanged marker:\n{out}"
        );
        assert!(out.contains("unchanged"), "missing unchanged label:\n{out}");
    }

    // 14. Function detail — correct name and content
    #[test]
    fn test_function_detail_found() {
        let mut change = make_change("my_fn", ChangeType::BodyChanged);
        change.lines = vec![line(DiffLineKind::Added, 43, "new code")];
        let overlay = make_overlay("src/lib.rs", vec![change]);
        let out = function_detail(&overlay, "my_fn", None);
        assert!(out.contains("my_fn"), "missing fn name:\n{out}");
        assert!(out.contains("new code"), "missing diff content:\n{out}");
        assert!(!out.contains("not found"), "unexpected 'not found':\n{out}");
    }

    // 14b. Function detail — a bare name two types share is ambiguous; the
    // qualified name, in either spelling, picks one.
    #[test]
    fn test_function_detail_qualified() {
        let mut a = make_change("run", ChangeType::BodyChanged);
        a.parent = "A".to_string();
        a.lines = vec![line(DiffLineKind::Added, 3, "in A")];
        let mut b = make_change("run", ChangeType::BodyChanged);
        b.parent = "B".to_string();
        b.lines = vec![line(DiffLineKind::Added, 9, "in B")];
        let overlay = make_overlay("src/s.ts", vec![a, b]);
        let out = function_detail(&overlay, "run", None);
        assert!(
            out.contains("ambiguous") && out.contains("A::run, B::run"),
            "{out}"
        );
        for name in ["B::run", "B.run"] {
            let out = function_detail(&overlay, name, None);
            assert!(
                out.contains("in B") && !out.contains("in A"),
                "{name}:\n{out}"
            );
        }
    }

    // 14c. Function detail — a budget fits its lines; it ignored one (#422)
    #[test]
    fn test_function_detail_budget() {
        let mut change = make_change("big", ChangeType::BodyChanged);
        change.lines = (1..=2000)
            .map(|i| line(DiffLineKind::Added, i, "let value = compute(i);"))
            .collect();
        let overlay = make_overlay("src/lib.rs", vec![change]);
        let out = function_detail(&overlay, "big", Some(500));
        assert!(crate::budget::fits(&out, 500), "{out}");
        assert!(out.contains("  +   1| let value"), "{out}");
        assert!(
            out.ends_with("(budget: 500). Read L42-53 of src/lib.rs with tilth_read, or pass a larger budget."),
            "{out}"
        );
    }

    // 15. Function detail — "not found" message
    #[test]
    fn test_function_detail_not_found() {
        let overlay = make_overlay("src/lib.rs", vec![]);
        let out = function_detail(&overlay, "nonexistent", None);
        assert!(out.contains("not found"), "expected 'not found':\n{out}");
        assert!(out.contains("nonexistent"), "missing fn name:\n{out}");
    }

    // 16. Conflict format — ours/theirs with enclosing function
    #[test]
    fn test_conflict_format() {
        let conflicts = vec![Conflict {
            line: 42,
            ours: "let x = 1;".to_string(),
            theirs: "let x = 2;".to_string(),
            enclosing_fn: Some("compute".to_string()),
        }];
        let path = PathBuf::from("src/lib.rs");
        let out = format_conflicts(&conflicts, &path);
        assert!(out.starts_with("# Conflicts:"), "bad header:\n{out}");
        assert!(out.contains("compute"), "missing fn name:\n{out}");
        assert!(out.contains("L42"), "missing line number:\n{out}");
        assert!(out.contains("OURS:"), "missing OURS:\n{out}");
        assert!(out.contains("THEIRS:"), "missing THEIRS:\n{out}");
        assert!(out.contains("let x = 1;"), "missing ours content:\n{out}");
        assert!(out.contains("let x = 2;"), "missing theirs content:\n{out}");
    }

    // 17. Log format — per-commit with function markers
    #[test]
    fn test_log_format() {
        use crate::diff::CommitSummary;
        let overlay = make_overlay("src/lib.rs", vec![make_change("foo", ChangeType::Added)]);
        let summary = CommitSummary {
            hash: "abc1234def".to_string(),
            timestamp: 0,
            message: "add foo".to_string(),
            author: "alice".to_string(),
            overlays: vec![overlay],
        };
        let out = format_log(&[summary], "HEAD~1..HEAD", 3 * 24 * 3600, None);
        assert!(out.starts_with("# Log:"), "bad header:\n{out}");
        assert!(out.contains("abc1234"), "missing short hash:\n{out}");
        assert!(out.contains("add foo"), "missing commit message:\n{out}");
        assert!(
            out.contains("(3d ago, @alice)"),
            "missing age or author:\n{out}"
        );
        assert!(out.contains("[+]"), "missing marker:\n{out}");
        assert!(out.contains("foo"), "missing fn name:\n{out}");
    }

    /// The printer takes only the answer: its code names no read of the
    /// disk, git or the clock.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the source it checks"
    )]
    fn the_printer_reads_nothing() {
        use crate::search::print::tests::{identifiers, READS};
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/diff/format.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let names = identifiers(&source[..source.find("#[cfg(test)]").unwrap()]);
        let reads: Vec<&str> = READS
            .into_iter()
            .chain(["git", "Git", "SystemTime", "Instant"])
            .filter(|r| names.contains(r))
            .collect();
        assert!(reads.is_empty(), "format.rs names {reads:?}");
    }
}
