use std::fmt::Write;
use std::path::Path;

use crate::format::{noun, rel};
use crate::types::estimate_tokens;
use tilth_core::shown;

use super::fit::{Doc, Item, Section};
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
/// Over `budget`, the warnings come first, then every file's heading, then
/// the symbol lines and last the patch lines, a line of each section at a
/// time ([`Doc::fit`]).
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
    let mut sections: Vec<Section> = overlays
        .iter()
        .map(|overlay| file_section(overlay, scope))
        .collect();
    // Warnings at the bottom, then the expanded symbols.
    sections.extend(warnings_section(warnings));
    sections.extend(expanded.iter().map(|&(file, symbol)| {
        let overlay = &overlays[file];
        let change = &overlay.symbol_changes[symbol];
        // Named as a scope names it.
        let name = format!("{}:{}", rel(&overlay.path, scope), change.qualified_name());
        Section {
            names: None,
            ..change_section(&name, change)
        }
    }));
    let mut doc = Doc {
        head: header(None),
        sections,
    };

    // The header counts the tokens of the whole diff, whatever a budget keeps.
    let tokens = estimate_tokens(doc.whole().len() as u64);
    doc.head = header(Some(tokens));
    doc.fit(
        budget,
        "Narrow with search or scope, or pass a larger budget.",
    )
}

/// One file's section of an overview: its changed symbols, or why it shows
/// none.
fn file_section(overlay: &FileOverlay, scope: &Path) -> Section {
    let rel_path = rel(&overlay.path, scope);
    let mut lines = Vec::new();
    let about = if overlay.is_binary {
        "binary".to_string()
    } else if overlay.is_generated {
        let changed = overlay.added + overlay.removed;
        format!(
            "generated, {changed} {} changed — summarized",
            noun(changed, "line", "lines")
        )
    } else if let Some(error) = &overlay.read_error {
        format!("symbols unavailable: {error}")
    } else {
        lines = overlay
            .symbol_changes
            .iter()
            .filter(|c| !matches!(c.change, ChangeType::Unchanged))
            .map(|change| format!("  {}", format_symbol_line(change)))
            .collect();
        format!("{} {}", lines.len(), noun(lines.len(), "symbol", "symbols"))
    };
    Section {
        heading: format!("\n## {rel_path} ({about})\n"),
        names: Some(Item::File),
        holds: Item::Symbol,
        lines,
    }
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
    let mut sections: Vec<Section> = overlay
        .symbol_changes
        .iter()
        .map(|change| change_section(&change.qualified_name(), change))
        .collect();

    // Lines no symbol holds: all of a text file, or imports and comments
    // between symbols. A file with no symbols needs no heading for them.
    if !overlay.other_lines.is_empty() {
        let heading = if overlay.symbol_changes.is_empty() {
            "\n"
        } else {
            "\n## outside symbols\n"
        };
        sections.push(Section {
            heading: heading.to_string(),
            names: None,
            holds: Item::Line,
            lines: patch_lines(&overlay.other_lines).collect(),
        });
    }
    sections.extend(warnings_section(warnings));

    let doc = Doc {
        head: format!(
            "# Diff: {rel_path} — {symbols}, +{}/\u{2212}{} lines\n",
            overlay.added, overlay.removed
        ),
        sections,
    };
    let how = format!("Scope to {rel_path}:<symbol> for one symbol, or pass a larger budget.");
    doc.fit(budget, &how)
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
    let doc = Doc {
        head: format!(
            "# Diff: {path} — {marker} {name} (L{line}-{end_line})\n  {name} ({label})\n"
        ),
        sections: vec![Section {
            heading: String::new(),
            names: None,
            holds: Item::Line,
            lines: change_lines(change),
        }],
    };
    let how =
        format!("Read L{line}-{end_line} of {path} with tilth_read, or pass a larger budget.");
    doc.fit(budget, &how)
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
    let sections = summaries
        .iter()
        .map(|summary| {
            let short_hash = &summary.hash[..summary.hash.len().min(7)];
            let age = format_age(now - summary.timestamp);
            Section {
                heading: format!(
                    "\n## {short_hash} — \"{}\" ({age}, @{})\n",
                    summary.message, summary.author
                ),
                names: Some(Item::Commit),
                holds: Item::File,
                lines: summary
                    .overlays
                    .iter()
                    .filter_map(|overlay| log_line(overlay, path_scope))
                    .collect(),
            }
        })
        .collect();
    let doc = Doc {
        head: format!(
            "# Log: {scope} — {n_commits} {}, {total_files} {}, {total_fns} {} touched\n",
            noun(n_commits, "commit", "commits"),
            noun(total_files, "file", "files"),
            noun(total_fns, "function", "functions"),
        ),
        sections,
    };
    doc.fit(
        budget,
        "Narrow the range or scope, or pass a larger budget.",
    )
}

/// One file's line under its commit: each changed symbol by its marker and
/// name. None for a file with no changed symbol.
fn log_line(overlay: &FileOverlay, scope: &Path) -> Option<String> {
    let markers: Vec<String> = overlay
        .symbol_changes
        .iter()
        .filter(|c| !matches!(c.change, ChangeType::Unchanged))
        .map(|c| {
            format!(
                "{} {}",
                format_marker(&c.change, &c.match_confidence),
                c.qualified_name()
            )
        })
        .collect();
    (!markers.is_empty())
        .then(|| format!("  {}:  {}", rel(&overlay.path, scope), markers.join(", ")))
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

/// One symbol's section, under `name`: its heading, any signature change,
/// and its patch lines, of which an unchanged symbol has none.
fn change_section(name: &str, change: &SymbolChange) -> Section {
    let (line, end_line) = change.span();
    let marker = format_marker(&change.change, &change.match_confidence);
    let label = change_type_label(&change.change);
    Section {
        heading: if matches!(change.change, ChangeType::Unchanged) {
            format!("\n## [ ] {name} (L{line}-{end_line}, unchanged)\n")
        } else {
            format!("\n## {marker} {name} — {label} (L{line}-{end_line})\n")
        },
        names: Some(Item::Symbol),
        holds: Item::Line,
        lines: change_lines(change),
    }
}

/// BEFORE and AFTER lines for a signature change, then the patch lines.
fn change_lines(change: &SymbolChange) -> Vec<String> {
    let signature = [("BEFORE:", &change.old_sig), ("AFTER: ", &change.new_sig)];
    signature
        .into_iter()
        .filter(|_| matches!(change.change, ChangeType::SignatureChanged))
        .filter_map(|(side, sig)| Some(format!("  {side} {}", sig.as_ref()?)))
        .chain(patch_lines(&change.lines))
        .collect()
}

/// Diff lines with +/-/space prefixes and their file line numbers: the
/// old file's for a removed line, the new file's otherwise.
fn patch_lines(lines: &[DiffLine]) -> impl Iterator<Item = String> + '_ {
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
    let lines: Vec<String> = warnings
        .iter()
        .filter_map(warning_line)
        .map(|w| format!("⚠ {w}"))
        .collect();
    (!lines.is_empty()).then(|| Section {
        heading: "\n".to_string(),
        names: None,
        holds: Item::Warning,
        lines,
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
        assert!(crate::fit::fits(&out, 500), "{out}");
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

    /// An answer, and the words that stand in its text for each kind of thing
    /// it holds, under the noun the left-out line has for the kind.
    type Generated = (Answer, Vec<(&'static str, Vec<String>)>);

    /// The words `letter` and a number, for each of `numbers`.
    fn words(letter: char, numbers: impl IntoIterator<Item = usize>) -> Vec<String> {
        numbers
            .into_iter()
            .map(|n| format!("{letter}{n}"))
            .collect()
    }

    /// Makes symbols `s0`, `s1` and so on, and patch lines `l0`, `l1`.
    #[derive(Default)]
    struct Maker {
        symbols: usize,
        lines: usize,
    }

    impl Maker {
        fn change(&mut self, kind: ChangeType, lines: usize) -> SymbolChange {
            let mut change = make_change(&format!("s{}", self.symbols), kind);
            self.symbols += 1;
            change.lines = self.patch(lines);
            change
        }

        /// Two lines of three are shorter than the line that would count one.
        fn patch(&mut self, n: usize) -> Vec<DiffLine> {
            let numbers = self.lines..self.lines + n;
            self.lines += n;
            numbers
                .map(|n| {
                    let rest = if n % 3 == 1 { " = compute(value);" } else { "" };
                    line(DiffLineKind::Added, 1, &format!("l{n}{rest}"))
                })
                .collect()
        }
    }

    fn blasts(n: usize) -> Vec<Warning> {
        words('w', 0..n)
            .into_iter()
            .map(|name| Warning::Blast {
                name,
                callers: 2,
                at_least: false,
            })
            .collect()
    }

    /// Seven files of no, one and many symbols, three symbols expanded.
    fn generated_overview() -> Generated {
        let mut make = Maker::default();
        let mut files: Vec<FileOverlay> = [3, 0, 1, 7, 2, 0, 5]
            .into_iter()
            .enumerate()
            .map(|(i, n)| {
                let changes = (0..n).map(|_| make.change(ChangeType::BodyChanged, 3));
                make_overlay(&format!("f{i}"), changes.collect())
            })
            .collect();
        files[1].is_binary = true;
        let answer = Answer::Overview {
            label: "HEAD".to_string(),
            files,
            warnings: blasts(3),
            expanded: vec![(0, 0), (0, 2), (3, 1)],
        };
        let holds = vec![
            ("warning", words('w', 0..3)),
            ("file", words('f', 0..7)),
            ("symbol", words('s', 0..18)),
            // The expanded symbols are s0, s2 and s5.
            ("line", words('l', (0..3).chain(6..9).chain(15..18))),
        ];
        (answer, holds)
    }

    /// Five symbols, two of them unchanged, and lines outside them.
    fn generated_file() -> Generated {
        let mut make = Maker::default();
        let changes = vec![
            make.change(ChangeType::Unchanged, 0),
            make.change(ChangeType::BodyChanged, 1),
            make.change(ChangeType::Unchanged, 0),
            make.change(ChangeType::Added, 12),
            make.change(ChangeType::BodyChanged, 4),
        ];
        let mut file = make_overlay("src/lib.rs", changes);
        file.other_lines = make.patch(5);
        let answer = Answer::File {
            file,
            warnings: blasts(2),
        };
        let holds = vec![
            ("warning", words('w', 0..2)),
            ("symbol", words('s', 0..5)),
            ("line", words('l', 0..22)),
        ];
        (answer, holds)
    }

    fn generated_function() -> Generated {
        let change = Maker::default().change(ChangeType::BodyChanged, 30);
        let answer = Answer::Function {
            file: make_overlay("src/lib.rs", vec![change]),
            function: Function::Found(0),
        };
        (answer, vec![("line", words('l', 0..30))])
    }

    /// Five commits of no, one and several files.
    fn generated_log() -> Generated {
        let mut paths = words('f', 0..14).into_iter();
        let commits = [1, 6, 0, 2, 5]
            .into_iter()
            .zip(words('c', 100_000..100_005))
            .map(|(files, hash)| CommitSummary {
                hash,
                timestamp: 0,
                message: "m".to_string(),
                author: "a".to_string(),
                overlays: paths
                    .by_ref()
                    .take(files)
                    .map(|path| make_overlay(&path, vec![make_change("x", ChangeType::Added)]))
                    .collect(),
            })
            .collect();
        let answer = Answer::Log {
            range: "HEAD".to_string(),
            commits,
            now: 60,
        };
        let holds = vec![
            ("commit", words('c', 100_000..100_005)),
            ("file", words('f', 0..14)),
        ];
        (answer, holds)
    }

    fn generated() -> [Generated; 4] {
        [
            generated_overview(),
            generated_file(),
            generated_function(),
            generated_log(),
        ]
    }

    /// Checks each generated answer, whole and as it prints at every budget
    /// up to past its size.
    fn each_fit(check: impl Fn(&Generated, &str, u64, &str)) {
        for generated in generated() {
            let whole = print(&generated.0, None);
            for budget in 1..=estimate_tokens(whole.len() as u64) + 1 {
                check(
                    &generated,
                    &whole,
                    budget,
                    &print(&generated.0, Some(budget)),
                );
            }
        }
    }

    fn holds(text: &str, word: &str) -> bool {
        text.split(|c: char| !c.is_alphanumeric())
            .any(|w| w == word)
    }

    /// The number before `noun`, singular or plural, in a left-out line.
    fn counted_as(note: &str, noun: &str) -> usize {
        let words: Vec<&str> = note.split([' ', ',']).collect();
        words
            .windows(2)
            .find(|pair| pair[1].strip_suffix('s').unwrap_or(pair[1]) == noun)
            .map_or(0, |pair| pair[0].parse().unwrap())
    }

    #[test]
    fn every_warning_is_kept_before_any_file_or_symbol() {
        each_fit(|(answer, _), _, budget, out| {
            let (Answer::Overview { warnings, .. } | Answer::File { warnings, .. }) = answer else {
                return;
            };
            let kept = out.lines().filter(|l| l.starts_with("⚠ ")).count();
            assert!(
                kept == warnings.len() || !out.contains("\n## "),
                "{kept} of {} warnings at {budget}:\n{out}",
                warnings.len()
            );
        });
    }

    /// A cut answer stops where its next line does not fit: the room it
    /// leaves is less than its longest line and a line that counts the rest.
    #[test]
    fn a_cut_answer_leaves_no_room_for_its_next_line() {
        each_fit(|_, whole, budget, out| {
            let longest = whole.lines().map(str::len).max().unwrap();
            let step = longest + "\n\n  ... and 99 more\n".len();
            let unused = crate::fit::bytes(budget).saturating_sub(out.len());
            assert!(
                out == whole || unused < step,
                "{unused} bytes unused at {budget}:\n{out}"
            );
        });
    }

    #[test]
    fn a_cut_answer_fits_or_is_its_floor() {
        each_fit(|_, whole, budget, out| {
            let floor = out
                .split_once("\n\n... truncated: ")
                .is_some_and(|(head, note)| {
                    whole.starts_with(head) && !head.contains("\n\n") && !note.contains('\n')
                });
            assert!(
                crate::fit::fits(out, budget) || floor,
                "over {budget}:\n{out}"
            );
        });
    }

    #[test]
    fn a_larger_budget_keeps_every_line_a_smaller_one_kept() {
        for (answer, _) in generated() {
            let whole = print(&answer, None);
            let mut before: Vec<String> = Vec::new();
            for budget in 1..=estimate_tokens(whole.len() as u64) {
                let out = print(&answer, Some(budget));
                for line in &before {
                    assert!(
                        out.lines().any(|l| l == line),
                        "{line:?} is lost at {budget}:\n{out}"
                    );
                }
                before = out
                    .lines()
                    .filter(|l| !l.is_empty() && !l.trim_start().starts_with("... "))
                    .map(str::to_owned)
                    .collect();
            }
        }
    }

    /// The last line of a cut answer counts what the text does not name, kind
    /// by kind, and an answer without that line is whole.
    #[test]
    fn the_left_out_line_counts_everything_not_shown() {
        each_fit(|(_, held), whole, budget, out| {
            let Some((text, note)) = out.split_once("\n... truncated: ") else {
                assert_eq!(out, whole, "at {budget}");
                return;
            };
            let (what, _) = note.split_once(" left out").unwrap();
            assert!(!what.is_empty() && !note.contains('\n'), "{out}");
            for (noun, all) in held {
                let hidden = all.iter().filter(|word| !holds(text, word)).count();
                assert_eq!(counted_as(what, noun), hidden, "{noun} at {budget}:\n{out}");
            }
        });
    }

    /// A file whose diff is its head alone, as after a change of mode, has
    /// nothing a budget can leave out.
    #[test]
    fn an_answer_with_nothing_to_leave_out_is_printed_whole() {
        let answer = Answer::File {
            file: make_overlay("src/lib.rs", vec![]),
            warnings: vec![],
        };
        assert_eq!(print(&answer, Some(1)), print(&answer, None));
    }

    /// Under a heading, "and N more" counts the lines of that section the
    /// text does not show, and a section with every line has no such count.
    #[test]
    fn each_section_counts_the_lines_it_does_not_show() {
        each_fit(|_, whole, budget, out| {
            let text = out.split("\n\n... truncated: ").next().unwrap();
            for section in text.split("\n\n") {
                let first = section.lines().next().unwrap();
                let all = whole
                    .split("\n\n")
                    .find(|s| s.lines().next() == Some(first))
                    .unwrap_or_else(|| panic!("no section {first:?} in:\n{whole}"));
                let more = section
                    .lines()
                    .last()
                    .and_then(|l| l.trim_start().strip_prefix("... and "))
                    .and_then(|l| l.strip_suffix(" more"))
                    .map(|n| n.parse::<usize>().unwrap());
                if first.starts_with("# ") && more.is_none() {
                    // The head, which the left-out line alone follows.
                    continue;
                }
                let shown = section.lines().count() - usize::from(more.is_some());
                assert_eq!(
                    more,
                    Some(all.lines().count() - shown).filter(|&n| n > 0),
                    "{first:?} at {budget}:\n{out}"
                );
            }
        });
    }

    /// The printer and its fit take only the answer: their code names no
    /// read of the disk, git or the clock.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the source it checks"
    )]
    fn the_printer_reads_nothing() {
        use crate::search::print::tests::{identifiers, READS};
        for file in ["format.rs", "fit.rs"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/diff")
                .join(file);
            let source = std::fs::read_to_string(path).unwrap();
            let names = identifiers(&source[..source.find("#[cfg(test)]").unwrap()]);
            let reads: Vec<&str> = READS
                .into_iter()
                .chain(["git", "Git", "SystemTime", "Instant"])
                .filter(|r| names.contains(r))
                .collect();
            assert!(reads.is_empty(), "{file} names {reads:?}");
        }
    }
}
