//! Prints an [`Answer`] as text. It reads nothing.

use std::collections::HashSet;
use std::fmt::Write;
use std::path::Path;

use crate::fit::counted;
use crate::format::{names_phrase, noun, rel, skipped_files_note, span};
use crate::types::{Skip, estimate_tokens};
use tilth_core::LineRange;

use super::answer::{Answer, CommitSummary, Function, Nothing};
use super::change::{
    ChangeType, Edit, FileOverlay, MatchConfidence, OtherEnd, SymbolChange, qualified,
};
use super::fit::{Doc, Item, Part, Section};
use super::gaps::{Gap, ViewLine};
use super::parse::{DiffLineKind, FileStatus};
use super::warnings::Warning;

/// The text of `answer`, fitted to `budget`. It reads nothing: no file, no
/// git, no clock.
pub(crate) fn print(answer: &Answer, budget: Option<u64>) -> String {
    match answer {
        Answer::Nothing(nothing) => nothing_line(nothing),
        Answer::Overview {
            label,
            files,
            warnings,
            expanded,
        } => format_overview(files, warnings, label, expanded, budget),
        Answer::File { file, warnings } => format_file_detail(file, warnings, budget),
        Answer::Function {
            file,
            function,
            on_disk,
        } => format_function_detail(file, function, *on_disk, budget),
        Answer::Log {
            range,
            commits,
            now,
        } => format_log(commits, range, *now, budget),
    }
}

fn nothing_line(nothing: &Nothing) -> String {
    match nothing {
        Nothing::Changes => "No changes.".to_string(),
        Nothing::InScope(scope) => format!("No changes in {scope}."),
        Nothing::Matching(term) => format!("No changes matching '{term}'."),
        Nothing::Commits => "No commits found.".to_string(),
    }
}

/// Format a high-level overview of all changed files with per-symbol markers.
///
/// Layout:
/// ```text
/// # Diff: {source_label} — N files; symbols: M changed and K new (~X tokens)
///
/// ## path (+A/−B, N symbols)
///   [~:sig]  name — fn name(old) → fn name(new)    L42
///   [~]      Type::name                            L88  (body, 44→51 lines)
///   [+]      name                                  L120 (new, 18 lines)
///
/// ## path (+A/−B, renamed from old_path)
///
/// ## [~] path:Type::name — body changed (L88-138)
///   -  90| removed line (old-file line number)
///   +  90| added line
/// ```
///
/// The sections at the end belong to the `expanded` symbols, after the
/// warnings; the files' conflicts follow them ([`conflict_sections`]).
///
/// Over `budget`, the warnings come first, then every file's heading, each
/// conflict's, the symbol lines, and last the lines of the expanded symbols
/// and the conflicts, a line of each section at a time ([`Doc::fit`]).
fn format_overview(
    overlays: &[FileOverlay],
    warnings: &[Warning],
    source_label: &str,
    expanded: &[(usize, usize)],
    budget: Option<u64>,
) -> String {
    let counts = tally([overlays]);
    let header = |tokens: Option<u64>| {
        let mut header = format!("# Diff: {source_label} — {counts}");
        if let Some(tokens) = tokens {
            let _ = write!(header, " (~{tokens} tokens)");
        }
        header.push('\n');
        header
    };
    let mut sections: Vec<Section> = overlays.iter().map(file_section).collect();
    // Warnings at the bottom, then the expanded symbols.
    sections.extend(warnings_section(warnings));
    sections.extend(expanded.iter().map(|&(file, symbol)| {
        let overlay = &overlays[file];
        let change = &overlay.symbol_changes[symbol];
        // Named as a scope names it.
        let name = format!("{}:{}", shown_path(&overlay.path), change.qualified_name());
        Section {
            names: None,
            ..change_section(&name, change)
        }
    }));
    sections.extend(overlays.iter().flat_map(conflict_sections));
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

/// How many files, and how many symbols of each kind of change, in some
/// diffs: `3 files; symbols: 2 changed and 1 new`. A move counts once, though
/// both its files show it.
fn tally<'a>(diffs: impl IntoIterator<Item = &'a [FileOverlay]>) -> String {
    let [
        mut n,
        mut changed,
        mut new,
        mut deleted,
        mut renamed,
        mut moved,
    ] = [0_usize; 6];
    for files in diffs {
        n += files.len();
        let mut moves = HashSet::new();
        for file in files {
            for symbol in &file.symbol_changes {
                match &symbol.change {
                    ChangeType::Edited(_) => changed += 1,
                    ChangeType::Added => new += 1,
                    ChangeType::Deleted => deleted += 1,
                    ChangeType::Renamed { .. } => renamed += 1,
                    ChangeType::Moved { other, .. } => {
                        // The same from either end.
                        let (from, to) = match other {
                            OtherEnd::From(old) => (old.as_path(), file.path.as_path()),
                            OtherEnd::To(new) => (file.path_before(), new.as_path()),
                        };
                        moves.insert((from, to, symbol.qualified_name(), symbol.spans.before()));
                    }
                    ChangeType::Unchanged => {}
                }
            }
        }
        moved += moves.len();
    }
    let files = format!("{n} {}", noun(n, "file", "files"));
    let symbols = counted([
        (changed, ("changed", "changed")),
        (new, ("new", "new")),
        (deleted, ("deleted", "deleted")),
        (renamed, ("renamed", "renamed")),
        (moved, ("moved", "moved")),
    ]);
    if symbols.is_empty() {
        files
    } else {
        format!("{files}; symbols: {symbols}")
    }
}

/// One file's section of an overview: its changed symbols.
fn file_section(overlay: &FileOverlay) -> Section {
    Section {
        heading: format!("\n## {}\n", title(overlay)),
        names: Some(Item::File),
        holds: Item::Symbol,
        parts: vec![Part::plain(
            overlay
                .changed_symbols()
                .map(|change| format!("  {}", format_symbol_line(change)))
                .collect(),
        )],
    }
}

/// A file's path, what happened to it and how many of its symbols changed,
/// where some did: `src/a.rs (+12/−3, 2 symbols)`.
fn title(file: &FileOverlay) -> String {
    let symbols = match file.changed_symbols().count() {
        0 => String::new(),
        n => format!(", {n} {}", noun(n, "symbol", "symbols")),
    };
    let path = shown_path(&file.path);
    format!("{path} ({}{symbols})", what_happened(file))
}

/// A changed path as an answer names it, from where the diff ran.
fn shown_path(path: &Path) -> String {
    rel(path, Path::new("."))
}

/// What happened to a file: its line counts, which a text file always has,
/// and what they do not say, such as `+0/−0, renamed from a.rs`.
fn what_happened(file: &FileOverlay) -> String {
    let from = |how: &str| {
        let old = file.old_path.as_deref()?;
        Some(format!("{how} from {}", shown_path(old)))
    };
    let lines = file
        .lines
        .map(|lines| format!("+{}/\u{2212}{}", lines.added, lines.removed));
    let status = match file.status {
        FileStatus::Modified => file.is_binary.then(|| "changed".to_string()),
        FileStatus::Added => Some("new".to_string()),
        FileStatus::Untracked => Some("untracked".to_string()),
        FileStatus::Deleted => Some("deleted".to_string()),
        FileStatus::Renamed => from("renamed"),
        FileStatus::Copied => from("copied"),
    };
    let mode = file
        .mode
        .map(|mode| format!("mode {:o}→{:o}", mode.old, mode.new));
    let unread = file
        .read_error
        .as_ref()
        .map(|error| format!("symbols unavailable: {error}"));
    let parts = [
        lines,
        file.is_binary.then(|| "binary".to_string()),
        file.is_generated.then(|| "generated".to_string()),
        status,
        mode,
        unread,
    ];
    parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
}

/// Format detailed view of a single file's diff, with per-symbol sections.
///
/// Layout:
/// ```text
/// # Diff: path (+A/−B, N symbols)
///
/// ## [~:sig] Type::name — signature changed (L42-93)
///   BEFORE: old_sig
///   AFTER:  new_sig
///   +  48| added line
///   -  49| removed line (old-file line number)
///      50| context line
///
/// ## outside symbols
///   +   3| use std::io;
/// ```
///
/// Over `budget`, the lines outside symbols are left out first ([`Item`]).
fn format_file_detail(overlay: &FileOverlay, warnings: &[Warning], budget: Option<u64>) -> String {
    let rel_path = shown_path(&overlay.path);

    let mut sections: Vec<Section> = overlay
        .changed_symbols()
        .map(|change| change_section(&change.qualified_name(), change))
        .collect();

    // Lines no symbol holds: all of a text file, or imports and comments
    // between symbols. With no symbol above them they need no heading.
    if !overlay.other_lines.is_empty() {
        let (heading, holds) = if sections.is_empty() {
            ("\n", Item::Line)
        } else {
            ("\n## outside symbols\n", Item::Outside)
        };
        sections.push(Section {
            heading: heading.to_string(),
            names: None,
            holds,
            parts: vec![Part::plain(view_lines(&overlay.other_lines).collect())],
        });
    }
    sections.extend(warnings_section(warnings));
    sections.extend(conflict_sections(overlay));

    let doc = Doc {
        head: format!("# Diff: {}\n", title(overlay)),
        sections,
    };
    let how = format!("Scope to {rel_path}:<symbol> for one symbol, or pass a larger budget.");
    doc.fit(budget, &how)
}

/// Format detailed view of the one function of a file's diff that `function`
/// found, or why it found none. A cut one names the lines to read instead
/// where they are `on_disk`.
fn format_function_detail(
    overlay: &FileOverlay,
    function: &Function,
    on_disk: bool,
    budget: Option<u64>,
) -> String {
    let path = shown_path(&overlay.path);
    let mut sections = Vec::new();
    let (head, how) = match function {
        Function::NotFound(fn_name) => {
            let why = overlay
                .read_error
                .as_ref()
                .map_or_else(String::new, |error| {
                    format!(" (symbols unavailable: {error})")
                });
            (
                format!("# Diff: {path} — `{fn_name}` not found in diff{why}"),
                "Pass a larger budget.".to_string(),
            )
        }
        Function::Found(i) => {
            let change = &overlay.symbol_changes[*i];
            let marker = format_marker(&change.change, change.match_confidence);
            let label = change_label(change);
            let span = format!("L{}-{}", change.span().first(), change.span().last());
            let name = change.qualified_name();
            sections.push(Section {
                heading: String::new(),
                names: None,
                holds: Item::Line,
                parts: vec![Part::plain(change_lines(change))],
            });
            let is_there = on_disk && change.is_in_new_file();
            let how = if is_there {
                format!("Read {span} of {path} with tilth_read, or pass a larger budget.")
            } else {
                "Pass a larger budget.".to_string()
            };
            (
                format!("# Diff: {path} — {marker} {name} ({span})\n  {name} ({label})\n"),
                how,
            )
        }
        Function::Ambiguous {
            name: fn_name,
            matches,
        } => {
            let names: Vec<String> = matches
                .iter()
                .map(|&i| overlay.symbol_changes[i].qualified_name())
                .collect();
            (
                format!(
                    "# Diff: {path} — `{fn_name}` is ambiguous: {}. Name one as path:Type::{fn_name}",
                    names.join(", ")
                ),
                "Pass a larger budget.".to_string(),
            )
        }
    };
    sections.extend(conflict_sections(overlay));
    Doc { head, sections }.fit(budget, &how)
}

/// A section for each merge conflict of `file`. The first one's heading also
/// names the file and counts its conflicts.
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
fn conflict_sections(file: &FileOverlay) -> impl Iterator<Item = Section> + '_ {
    let side = |label, text: &str| Part {
        label,
        lines: text.lines().map(|line| format!("    {line}")).collect(),
    };
    file.conflicts.iter().enumerate().map(move |(i, conflict)| {
        let mut heading = String::new();
        if i == 0 {
            let path = shown_path(&file.path);
            let _ = writeln!(heading, "\n# Conflicts: {} in {path}", file.conflicts.len());
        }
        let name = conflict.enclosing_fn.as_deref().unwrap_or("<top level>");
        let _ = writeln!(heading, "\n## {name} (L{})", conflict.line);
        Section {
            heading,
            names: Some(Item::Conflict),
            holds: Item::Line,
            parts: vec![
                side("  OURS:\n", &conflict.ours),
                side("  THEIRS:\n", &conflict.theirs),
            ],
        }
    })
}

/// Format a git log range as a structured summary.
///
/// Layout:
/// ```text
/// # Log: range — N commits, M files; symbols: J changed and K new
///
/// ## abc1234 — "message" (2h ago, @author)
///   path (+A/−B):  [~:sig] name, [+] name
///   path (+A/−B)
/// ```
///
/// Each commit's age counts to `now`, in seconds since the Unix epoch.
fn format_log(summaries: &[CommitSummary], scope: &str, now: i64, budget: Option<u64>) -> String {
    let n_commits = summaries.len();
    let sections = summaries
        .iter()
        .map(|summary| {
            let short_hash = &summary.hash[..summary.hash.len().min(7)];
            let age = summary.timestamp.map_or_else(
                || "date unknown".to_string(),
                |committed| format_age(now - committed),
            );
            Section {
                heading: format!(
                    "\n## {short_hash} — \"{}\" ({age}, @{})\n",
                    summary.message, summary.author
                ),
                names: Some(Item::Commit),
                holds: Item::File,
                parts: vec![Part::plain(summary.overlays.iter().map(log_line).collect())],
            }
        })
        .collect();
    let doc = Doc {
        head: format!(
            "# Log: {scope} — {n_commits} {}, {}\n",
            noun(n_commits, "commit", "commits"),
            tally(summaries.iter().map(|s| s.overlays.as_slice())),
        ),
        sections,
    };
    doc.fit(
        budget,
        "Narrow the range or scope, or pass a larger budget.",
    )
}

/// One file's line under its commit: what happened to it, and each changed
/// symbol by its marker and name, with the other end of a move or a rename.
fn log_line(overlay: &FileOverlay) -> String {
    let markers: Vec<String> = overlay
        .changed_symbols()
        .map(|c| {
            let end = other_end(&c.change).map_or_else(String::new, |end| format!(" ({end})"));
            format!(
                "{} {}{end}",
                format_marker(&c.change, c.match_confidence),
                c.qualified_name()
            )
        })
        .collect();
    let path = shown_path(&overlay.path);
    let file = format!("  {path} ({})", what_happened(overlay));
    if markers.is_empty() {
        file
    } else {
        format!("{file}:  {}", markers.join(", "))
    }
}

/// Build the bracket marker for a symbol change.
/// `Ambiguous` confidence overrides to `[?→]` regardless of change type.
fn format_marker(change: &ChangeType, confidence: MatchConfidence) -> String {
    if confidence == MatchConfidence::Ambiguous {
        return "[?→]".to_string();
    }
    match change {
        ChangeType::Added => "[+]".to_string(),
        ChangeType::Deleted => "[-]".to_string(),
        ChangeType::Edited(Edit::Body) => "[~]".to_string(),
        ChangeType::Edited(Edit::Signature) => "[~:sig]".to_string(),
        ChangeType::Renamed { .. } => "[→]".to_string(),
        ChangeType::Moved { .. } => "[↦]".to_string(),
        ChangeType::Unchanged => "[ ]".to_string(),
    }
}

/// Format one symbol change as a single overview line (used inside file sections).
fn format_symbol_line(change: &SymbolChange) -> String {
    let marker = format_marker(&change.change, change.match_confidence);
    let line_no = change.span().first();

    let mut s = format!("{marker:<8} {}", change.qualified_name());

    // A signature already holds the name, so it follows the name whole.
    if change.change.edit() == Some(Edit::Signature)
        && let (Some(old), Some(new)) = (&change.old_sig, &change.new_sig)
    {
        let _ = write!(s, " — {old} → {new}");
    }

    // Line number at column ~50, at least two spaces after the text.
    let pad = 50usize.saturating_sub(s.chars().count()).max(2);
    let _ = write!(s, "{:>pad$}L{line_no}", "");

    if let Some(note) = row_note(change) {
        let _ = write!(s, "  ({note})");
    }
    s
}

/// What a row says after a symbol's line: where a moved or renamed one was or
/// went, and how long its text is and was. A row shows a changed signature
/// itself.
fn row_note(change: &SymbolChange) -> Option<String> {
    let lines = |span: Option<LineRange>| {
        let n = span?.count();
        Some(format!("{n} {}", noun(n, "line", "lines")))
    };
    let length = match (&change.change, edited_part(change)) {
        (ChangeType::Added, _) => Some(format!("new, {}", lines(change.spans.after())?)),
        (ChangeType::Deleted, _) => Some(format!("deleted, {}", lines(change.spans.before())?)),
        (_, Some(part @ ("body" | "text"))) => {
            let old = change.spans.before()?.count();
            Some(format!("{part}, {old}→{}", lines(change.spans.after())?))
        }
        _ => None,
    };
    match (other_end(&change.change), length) {
        (Some(end), Some(length)) => Some(format!("{end}; {length}")),
        (end, length) => end.or(length),
    }
}

/// What happened to a symbol, as its view says it: `body changed`, or `moved
/// from src/a.rs, signature changed`.
fn change_label(change: &SymbolChange) -> String {
    let edit = edited_part(change).map(|part| format!("{part} changed"));
    let what = match &change.change {
        ChangeType::Added => "added",
        ChangeType::Deleted => "deleted",
        ChangeType::Unchanged => "unchanged",
        ChangeType::Renamed { .. } => "renamed",
        ChangeType::Moved { .. } => "moved",
        ChangeType::Edited(_) => return edit.unwrap_or_default(),
    };
    let mut label = what.to_owned();
    label.extend(other_end(&change.change).map(|end| format!(" {end}")));
    label.extend(edit.map(|edit| format!(", {edit}")));
    label
}

/// Where a moved symbol was or went, or what a renamed one was called.
fn other_end(change: &ChangeType) -> Option<String> {
    match change {
        ChangeType::Moved { other, .. } => Some(match other {
            OtherEnd::From(old) => format!("from {}", shown_path(old)),
            OtherEnd::To(new) => format!("to {}", shown_path(new)),
        }),
        ChangeType::Renamed {
            old_name,
            old_parent,
        } => Some(format!("from {}", qualified(old_parent, old_name))),
        _ => None,
    }
}

/// The part of a symbol that changed. A rename changes the signature, so a
/// renamed symbol whose text is not the same but for the name says only
/// that.
fn edited_part(change: &SymbolChange) -> Option<&'static str> {
    match (&change.change, change.match_confidence) {
        (ChangeType::Renamed { .. }, MatchConfidence::Fuzzy) => Some("text"),
        (other, _) => other.edit().map(|edit| match edit {
            Edit::Signature => "signature",
            Edit::Body => "body",
        }),
    }
}

/// One changed symbol's section, under `name`: its heading, any signature
/// change, and its patch lines.
fn change_section(name: &str, change: &SymbolChange) -> Section {
    let (first, last) = (change.span().first(), change.span().last());
    let marker = format_marker(&change.change, change.match_confidence);
    let label = change_label(change);
    Section {
        heading: format!("\n## {marker} {name} — {label} (L{first}-{last})\n"),
        names: Some(Item::Symbol),
        holds: Item::Line,
        parts: vec![Part::plain(change_lines(change))],
    }
}

/// BEFORE and AFTER lines for a signature change, then the patch lines.
fn change_lines(change: &SymbolChange) -> Vec<String> {
    let signature = [("BEFORE:", &change.old_sig), ("AFTER: ", &change.new_sig)];
    signature
        .into_iter()
        .filter(|_| change.change.edit() == Some(Edit::Signature))
        .filter_map(|(side, sig)| Some(format!("  {side} {}", sig.as_ref()?)))
        .chain(view_lines(&change.lines))
        .collect()
}

/// Diff lines with +/-/space prefixes and their file line numbers: the
/// old file's for a removed line, the new file's otherwise. A gap has no
/// number before it, so it does not read as a line of the file:
/// `... 12 unchanged lines (L320-331)`.
fn view_lines(lines: &[ViewLine]) -> impl Iterator<Item = String> + '_ {
    lines.iter().map(|line| match line {
        ViewLine::Line(line) => {
            let prefix = match line.kind {
                DiffLineKind::Added => '+',
                DiffLineKind::Removed => '-',
                DiffLineKind::Context => ' ',
            };
            format!("  {prefix}{:>4}| {}", line.line, line.content)
        }
        ViewLine::Gap(gap) => format!("  ... {}", gap_words(gap)),
    })
}

/// How many lines a gap leaves out and which: `4 unchanged lines (L7-10)`.
fn gap_words(gap: &Gap) -> String {
    let changed = (
        "changed line in a symbol of its own",
        "changed lines in symbols of their own",
    );
    let what = counted([
        (
            gap.unchanged as usize,
            ("unchanged line", "unchanged lines"),
        ),
        (gap.changed as usize, changed),
    ]);
    match gap.lines {
        Some(lines) => format!("{what} (L{})", span(lines)),
        None => what,
    }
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
        parts: vec![Part::plain(lines)],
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
            let held = names_phrase(names.iter().map(String::as_str));
            let note = skipped_files_note(Skip::TooLarge, files, &held, under)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::change::{Conflict, LineCounts, Versions};
    use crate::diff::parse::DiffLine;
    use std::path::PathBuf;
    use tilth_core::OutlineKind;

    fn make_overlay(path: &str, changes: Vec<SymbolChange>) -> FileOverlay {
        FileOverlay {
            path: PathBuf::from(path),
            old_path: None,
            status: FileStatus::Modified,
            mode: None,
            symbol_changes: changes,
            other_lines: Vec::new(),
            lines: Some(LineCounts {
                added: 2,
                removed: 1,
            }),
            conflicts: Vec::new(),
            is_generated: false,
            is_binary: false,
            read_error: None,
        }
    }

    /// A symbol from line 42 on in both files, to line `old` in the one and
    /// `new` in the other.
    fn spans(old: u32, new: u32) -> Versions<LineRange> {
        let to = |last| LineRange::new(42, last).unwrap();
        Versions::Both(to(old), to(new))
    }

    fn make_change(name: &str, change: ChangeType) -> SymbolChange {
        SymbolChange {
            name: name.to_string(),
            binds: Vec::new(),
            parent: String::new(),
            kind: OutlineKind::Function,
            change,
            match_confidence: MatchConfidence::Exact,
            spans: spans(51, 53),
            old_sig: None,
            new_sig: None,
            lines: Vec::new(),
        }
    }

    fn make_sig_change(name: &str, old: &str, new: &str) -> SymbolChange {
        SymbolChange {
            name: name.to_string(),
            binds: Vec::new(),
            parent: String::new(),
            kind: OutlineKind::Function,
            change: ChangeType::Edited(Edit::Signature),
            match_confidence: MatchConfidence::Exact,
            spans: spans(51, 51),
            old_sig: Some(old.to_string()),
            new_sig: Some(new.to_string()),
            lines: Vec::new(),
        }
    }

    // All 6 change types produce correct markers
    #[test]
    fn test_overview_markers() {
        let changes = vec![
            make_change("fn_added", ChangeType::Added),
            make_change("fn_deleted", ChangeType::Deleted),
            make_change("fn_body", ChangeType::Edited(Edit::Body)),
            make_sig_change("fn_sig", "old", "new"),
            make_change(
                "fn_renamed",
                ChangeType::Renamed {
                    old_name: "old_fn".to_string(),
                    old_parent: String::new(),
                },
            ),
            make_change(
                "fn_moved",
                ChangeType::Moved {
                    other: OtherEnd::From(PathBuf::from("old.rs")),
                    edit: None,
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

    // Ambiguous confidence → [?→]
    #[test]
    fn test_overview_ambiguous_marker() {
        let mut change = make_change("fn_ambig", ChangeType::Added);
        change.match_confidence = MatchConfidence::Ambiguous;
        let overlay = make_overlay("src/lib.rs", vec![change]);
        let out = format_overview(&[overlay], &[], "HEAD", &[], None);
        assert!(out.contains("[?→]"), "expected [?→]:\n{out}");
    }

    // Warnings appended at bottom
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

    // Generated files show one-line summary
    #[test]
    fn test_overview_generated() {
        let mut overlay = make_overlay("package-lock.json", vec![]);
        overlay.is_generated = true;
        let out = format_overview(&[overlay], &[], "HEAD", &[], None);
        let heading = "## package-lock.json (+2/\u{2212}1, generated)\n";
        assert!(out.contains(heading), "{out}");
    }

    // A binary file has no line counts, so it says that it changed
    #[test]
    fn test_overview_binary() {
        let mut overlay = make_overlay("image.png", vec![]);
        overlay.is_binary = true;
        overlay.lines = None;
        let out = format_overview(&[overlay], &[], "HEAD", &[], None);
        assert!(out.contains("## image.png (binary, changed)\n"), "{out}");
    }

    // Small budget truncates with "... truncated"
    #[test]
    fn test_overview_budget() {
        let changes = vec![
            make_change("fn_a", ChangeType::Added),
            make_change("fn_b", ChangeType::Edited(Edit::Body)),
            make_change("fn_c", ChangeType::Deleted),
        ];
        let overlay = make_overlay("src/lib.rs", changes);
        let out = format_overview(&[overlay], &[], "HEAD", &[], Some(5));
        assert!(out.contains("truncated"), "expected truncation:\n{out}");
    }

    // Unchanged symbols NOT shown in overview
    #[test]
    fn test_overview_unchanged_hidden() {
        let changes = vec![
            make_change("fn_changed", ChangeType::Edited(Edit::Body)),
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

    // Multiple files — correct file count, both paths present
    #[test]
    fn test_overview_multiple_files() {
        let overlay_a = make_overlay("src/a.rs", vec![make_change("fn_a", ChangeType::Added)]);
        let overlay_b = make_overlay(
            "src/b.rs",
            vec![make_change("fn_b", ChangeType::Edited(Edit::Body))],
        );
        let out = format_overview(&[overlay_a, overlay_b], &[], "HEAD", &[], None);
        assert!(out.contains("2 files"), "wrong file count:\n{out}");
        assert!(out.contains("src/a.rs"), "missing a.rs:\n{out}");
        assert!(out.contains("src/b.rs"), "missing b.rs:\n{out}");
    }

    // Signature annotation shows old→new for [~:sig]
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
        let function = crate::diff::function(overlay, name);
        format_function_detail(overlay, &function, true, budget)
    }

    fn line(kind: DiffLineKind, line: u32, content: &str) -> ViewLine {
        ViewLine::Line(DiffLine {
            kind,
            line,
            content: content.to_string(),
        })
    }

    // File detail header — symbol count and the patch's +N/-N
    #[test]
    fn test_file_detail_header() {
        let overlay = make_overlay(
            "src/lib.rs",
            vec![make_change("foo", ChangeType::Edited(Edit::Body))],
        );
        let out = format_file_detail(&overlay, &[], None);
        assert!(
            out.starts_with("# Diff: src/lib.rs (+2/\u{2212}1, 1 symbol)\n"),
            "bad header:\n{out}"
        );
    }

    // File detail — +/-/space prefixes with each line's own number
    #[test]
    fn test_file_detail_diff_lines() {
        let mut change = make_change("foo", ChangeType::Edited(Edit::Body));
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

    // File detail — BEFORE/AFTER labels for sig change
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

    // File detail — an unchanged symbol is not shown
    #[test]
    fn test_file_detail_unchanged_hidden() {
        let changes = vec![
            make_change("fn_changed", ChangeType::Edited(Edit::Body)),
            make_change("fn_unchanged", ChangeType::Unchanged),
        ];
        let overlay = make_overlay("src/lib.rs", changes);
        let out = format_file_detail(&overlay, &[], None);
        assert!(out.contains("fn_changed"), "{out}");
        assert!(!out.contains("unchanged"), "{out}");
    }

    // Function detail — correct name and content
    #[test]
    fn test_function_detail_found() {
        let mut change = make_change("my_fn", ChangeType::Edited(Edit::Body));
        change.lines = vec![line(DiffLineKind::Added, 43, "new code")];
        let overlay = make_overlay("src/lib.rs", vec![change]);
        let out = function_detail(&overlay, "my_fn", None);
        assert!(out.contains("my_fn"), "missing fn name:\n{out}");
        assert!(out.contains("new code"), "missing diff content:\n{out}");
        assert!(!out.contains("not found"), "unexpected 'not found':\n{out}");
    }

    // Function detail — a bare name two types share is ambiguous; the
    // qualified name, in either spelling, picks one.
    #[test]
    fn test_function_detail_qualified() {
        let mut a = make_change("run", ChangeType::Edited(Edit::Body));
        a.parent = "A".to_string();
        a.lines = vec![line(DiffLineKind::Added, 3, "in A")];
        let mut b = make_change("run", ChangeType::Edited(Edit::Body));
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
        let mut change = make_change("big", ChangeType::Edited(Edit::Body));
        change.lines = (1..=2000)
            .map(|i| line(DiffLineKind::Added, i, "let value = compute(i);"))
            .collect();
        let overlay = make_overlay("src/lib.rs", vec![change]);
        let out = function_detail(&overlay, "big", Some(500));
        assert!(crate::fit::fits(&out, 500), "{out}");
        assert!(out.contains("  +   1| let value"), "{out}");
        assert!(
            out.ends_with(
                "(budget: 500). Read L42-53 of src/lib.rs with tilth_read, or pass a larger budget."
            ),
            "{out}"
        );
    }

    /// The lines of a symbol that is gone from the file, or of a file that is
    /// not the one on disk, are read nowhere under their numbers.
    #[test]
    fn a_cut_function_names_lines_to_read_only_where_they_are() {
        let lines = Versions::Both(LineRange::one(4), LineRange::one(9));
        let moved = |other: OtherEnd| ChangeType::Moved { other, edit: None };
        let there = PathBuf::from("src/there.rs");
        for (change, spans, on_disk, reads) in [
            (ChangeType::Edited(Edit::Body), lines, true, true),
            (ChangeType::Edited(Edit::Body), lines, false, false),
            (moved(OtherEnd::From(there.clone())), lines, true, true),
            (moved(OtherEnd::To(there)), lines, true, false),
            (
                ChangeType::Deleted,
                Versions::Old(LineRange::one(4)),
                true,
                false,
            ),
        ] {
            let mut change = make_change("big", change);
            change.spans = spans;
            change.lines = (1..=200)
                .map(|i| line(DiffLineKind::Context, i, "let value = compute(i);"))
                .collect();
            let label = format!("{:?}, on disk: {on_disk}", change.change);
            let overlay = make_overlay("src/lib.rs", vec![change]);
            let out = format_function_detail(&overlay, &Function::Found(0), on_disk, Some(200));
            assert_eq!(
                out.contains("Read L9-9 of src/lib.rs"),
                reads,
                "{label}: {out}"
            );
            assert_eq!(out.contains("with tilth_read"), reads, "{label}: {out}");
        }
    }

    #[test]
    fn every_view_of_a_file_heads_its_answer_with_the_same_path() {
        let change = make_change("run", ChangeType::Edited(Edit::Body));
        let overlay = make_overlay("./new/a.rs", vec![change]);
        for view in [
            format_file_detail(&overlay, &[], None),
            function_detail(&overlay, "run", None),
            function_detail(&overlay, "gone", None),
        ] {
            assert!(view.starts_with("# Diff: new/a.rs "), "{view}");
        }
    }

    // Function detail — "not found" message
    #[test]
    fn test_function_detail_not_found() {
        let overlay = make_overlay("src/lib.rs", vec![]);
        let out = function_detail(&overlay, "nonexistent", None);
        assert!(out.contains("not found"), "expected 'not found':\n{out}");
        assert!(out.contains("nonexistent"), "missing fn name:\n{out}");
    }

    // Conflict format — ours/theirs with enclosing function
    #[test]
    fn test_conflict_format() {
        let conflicts = vec![Conflict {
            line: 42,
            ours: "let x = 1;".to_string(),
            theirs: "let x = 2;".to_string(),
            enclosing_fn: Some("compute".to_string()),
        }];
        let mut overlay = make_overlay("src/lib.rs", vec![]);
        overlay.conflicts = conflicts;
        let out = format_file_detail(&overlay, &[], None);
        assert!(
            out.contains("\n# Conflicts: 1 in src/lib.rs\n"),
            "bad header:\n{out}"
        );
        assert!(out.contains("compute"), "missing fn name:\n{out}");
        assert!(out.contains("L42"), "missing line number:\n{out}");
        assert!(out.contains("OURS:"), "missing OURS:\n{out}");
        assert!(out.contains("THEIRS:"), "missing THEIRS:\n{out}");
        assert!(out.contains("let x = 1;"), "missing ours content:\n{out}");
        assert!(out.contains("let x = 2;"), "missing theirs content:\n{out}");
    }

    // Log format — per-commit with function markers
    #[test]
    fn test_log_format() {
        use crate::diff::answer::CommitSummary;
        let overlay = make_overlay("src/lib.rs", vec![make_change("foo", ChangeType::Added)]);
        let summary = CommitSummary {
            hash: "abc1234def".to_string(),
            timestamp: Some(0),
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
    /// it holds.
    type Generated = (Answer, Vec<(Item, Vec<String>)>);

    /// The words `letter` and a number, for each of `numbers`.
    fn words(letter: char, numbers: impl IntoIterator<Item = usize>) -> Vec<String> {
        numbers
            .into_iter()
            .map(|n| format!("{letter}{n}"))
            .collect()
    }

    /// Makes symbols `s0`, `s1` and so on, conflicts `k0`, `k1`, and lines
    /// `l0`, `l1`.
    #[derive(Default)]
    struct Maker {
        symbols: usize,
        conflicts: usize,
        lines: usize,
    }

    impl Maker {
        fn change(&mut self, kind: ChangeType, lines: usize) -> SymbolChange {
            let mut change = make_change(&format!("s{}", self.symbols), kind);
            self.symbols += 1;
            change.lines = self.patch(lines);
            change
        }

        fn conflict(&mut self, ours: usize, theirs: usize) -> Conflict {
            let name = format!("k{}", self.conflicts);
            self.conflicts += 1;
            Conflict {
                line: 1,
                ours: self.text(ours).join("\n"),
                theirs: self.text(theirs).join("\n"),
                enclosing_fn: Some(name),
            }
        }

        fn patch(&mut self, n: usize) -> Vec<ViewLine> {
            let text = self.text(n).into_iter();
            text.map(|text| line(DiffLineKind::Added, 1, &text))
                .collect()
        }

        /// Two lines of three are shorter than the line that would count one.
        fn text(&mut self, n: usize) -> Vec<String> {
            let numbers = self.lines..self.lines + n;
            self.lines += n;
            numbers
                .map(|n| {
                    let rest = if n % 3 == 1 { " = compute(value);" } else { "" };
                    format!("l{n}{rest}")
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

    /// Seven files of no, one and many symbols, three symbols expanded, and
    /// three conflicts in two of the files.
    fn generated_overview() -> Generated {
        let mut make = Maker::default();
        let mut files: Vec<FileOverlay> = [3, 0, 1, 7, 2, 0, 5]
            .into_iter()
            .enumerate()
            .map(|(i, n)| {
                let changes = (0..n).map(|_| make.change(ChangeType::Edited(Edit::Body), 3));
                make_overlay(&format!("f{i}"), changes.collect())
            })
            .collect();
        files[1].is_binary = true;
        files[3].conflicts = vec![make.conflict(1, 9), make.conflict(0, 4)];
        files[6].conflicts = vec![make.conflict(5, 5)];
        let answer = Answer::Overview {
            label: "HEAD".to_string(),
            files,
            warnings: blasts(3),
            expanded: vec![(0, 0), (0, 2), (3, 1)],
        };
        let holds = vec![
            (Item::Warning, words('w', 0..3)),
            (Item::File, words('f', 0..7)),
            (Item::Conflict, words('k', 0..3)),
            (Item::Symbol, words('s', 0..18)),
            // The expanded symbols are s0, s2 and s5; the lines from l54 on
            // are the conflicts'.
            (
                Item::Line,
                words('l', (0..3).chain(6..9).chain(15..18).chain(54..78)),
            ),
        ];
        (answer, holds)
    }

    /// Five symbols, two of them unchanged, lines outside them, and a
    /// conflict.
    fn generated_file() -> Generated {
        let mut make = Maker::default();
        let changes = vec![
            make.change(ChangeType::Unchanged, 0),
            make.change(ChangeType::Edited(Edit::Body), 1),
            make.change(ChangeType::Unchanged, 0),
            make.change(ChangeType::Added, 12),
            make.change(ChangeType::Edited(Edit::Body), 4),
        ];
        let mut file = make_overlay("src/lib.rs", changes);
        file.other_lines = make.patch(5);
        file.conflicts = vec![make.conflict(3, 4)];
        let answer = Answer::File {
            file,
            warnings: blasts(2),
        };
        let holds = vec![
            (Item::Warning, words('w', 0..2)),
            (Item::Conflict, words('k', 0..1)),
            (Item::Symbol, words('s', [1, 3, 4])),
            (Item::Line, words('l', (0..17).chain(22..29))),
            (Item::Outside, words('l', 17..22)),
        ];
        (answer, holds)
    }

    /// One function of a file with a conflict, or a name the file lacks.
    fn generated_function(function: Function) -> Generated {
        let mut make = Maker::default();
        let mut file = make_overlay(
            "src/lib.rs",
            vec![make.change(ChangeType::Edited(Edit::Body), 30)],
        );
        file.conflicts = vec![make.conflict(6, 2)];
        let lines = if matches!(function, Function::Found(_)) {
            0..38
        } else {
            30..38
        };
        let holds = vec![
            (Item::Conflict, words('k', 0..1)),
            (Item::Line, words('l', lines)),
        ];
        let answer = Answer::Function {
            file,
            function,
            on_disk: true,
        };
        (answer, holds)
    }

    /// Five commits of no, one and several files.
    fn generated_log() -> Generated {
        let mut paths = words('f', 0..14).into_iter();
        let commits = [1, 6, 0, 2, 5]
            .into_iter()
            .zip(words('c', 100_000..100_005))
            .map(|(files, hash)| CommitSummary {
                hash,
                timestamp: Some(0),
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
            (Item::Commit, words('c', 100_000..100_005)),
            (Item::File, words('f', 0..14)),
        ];
        (answer, holds)
    }

    fn generated() -> [Generated; 5] {
        [
            generated_overview(),
            generated_file(),
            generated_function(Function::Found(0)),
            generated_function(Function::NotFound("gone".to_string())),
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

    /// How many of `item` are left out, by the words `what` of the last line.
    fn counted_as(what: &str, item: Item) -> usize {
        let (one, many) = item.noun();
        what.split(", ")
            .flat_map(|part| part.split(" and "))
            .filter_map(|part| part.split_once(' '))
            .map(|(n, named)| (n.parse().unwrap(), named))
            .find(|&(n, named)| named == noun(n, one, many))
            .map_or(0, |(n, _)| n)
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

    /// In one file's diff no budget keeps a line outside the symbols while
    /// the change of a symbol lacks one, and none names an unchanged symbol.
    #[test]
    fn a_file_keeps_its_symbols_before_the_lines_outside_them() {
        let (answer, _) = generated_file();
        let whole = print(&answer, None);
        let symbols = [words('s', [1, 3, 4]), words('l', 0..17)].concat();
        let (outside, unchanged) = (words('l', 17..22), words('s', [0, 2]));
        for budget in 1..=estimate_tokens(whole.len() as u64) {
            let out = print(&answer, Some(budget));
            let shows = |word: &String| holds(&out, word);
            assert!(
                symbols.iter().all(shows) || !outside.iter().any(shows),
                "a line outside before a symbol at {budget}:\n{out}"
            );
            assert!(!unchanged.iter().any(shows), "at {budget}:\n{out}");
        }
    }

    #[test]
    fn every_conflict_is_named_before_any_symbol() {
        each_fit(|(_, held), _, budget, out| {
            let shown = |item: Item| {
                let words = held.iter().filter(move |(of, _)| *of == item);
                words.flat_map(|(_, words)| words).map(|w| holds(out, w))
            };
            assert!(
                shown(Item::Conflict).all(|shown| shown) || !shown(Item::Symbol).any(|shown| shown),
                "a symbol before a conflict at {budget}:\n{out}"
            );
        });
    }

    /// The overview's header counts the tokens of everything under it.
    #[test]
    fn the_header_counts_the_whole_answer() {
        let whole = print(&generated_overview().0, None);
        let (open, close) = (whole.find(" (~").unwrap(), whole.find(" tokens)").unwrap());
        let bare = whole.len() - (close + " tokens)".len() - open);
        let said: u64 = whole[open + " (~".len()..close].parse().unwrap();
        assert_eq!(said, estimate_tokens(bare as u64), "{whole}");
    }

    /// A cut answer stops where its next line does not fit: the room it
    /// leaves is less than its longest line and what counts the rest, which
    /// for a conflict is its heading and a count for each side.
    #[test]
    fn a_cut_answer_leaves_no_room_for_its_next_line() {
        each_fit(|_, whole, budget, out| {
            let longest = whole.lines().map(str::len).max().unwrap();
            let count = "\n    ... and 99 more\n";
            let step = if whole.contains("# Conflicts: ") {
                let conflict = "\n# Conflicts: 1 in src/lib.rs\n\n## k0 (L1)\n  OURS:\n  THEIRS:\n";
                conflict.len().max(longest) + 2 * count.len()
            } else {
                longest + count.len()
            };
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
                .split_once("\n... truncated: ")
                .is_some_and(|(head, note)| {
                    whole.starts_with(head)
                        && !head.trim_end().contains("\n\n")
                        && !note.contains('\n')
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
            for (item, all) in held {
                let hidden = all.iter().filter(|word| !holds(text, word)).count();
                assert_eq!(
                    counted_as(what, *item),
                    hidden,
                    "{item:?} at {budget}:\n{out}"
                );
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

    /// The parts of a printed answer: each under its heading or, for a side
    /// of a conflict, its label too; with the lines it shows and the number
    /// of "and N more".
    fn parts(text: &str) -> Vec<(String, usize, usize)> {
        let mut parts: Vec<(String, usize, usize)> = Vec::new();
        for section in text.split("\n\n") {
            let mut lines = section.lines();
            let heading = lines.next().unwrap_or_default();
            parts.push((heading.to_string(), 0, 0));
            for line in lines {
                let more = line.trim_start().strip_prefix("... and ");
                if matches!(line, "  OURS:" | "  THEIRS:") {
                    parts.push((format!("{heading}{line}"), 0, 0));
                } else if let Some(more) = more.and_then(|more| more.strip_suffix(" more")) {
                    parts.last_mut().unwrap().2 = more.parse().unwrap();
                } else {
                    parts.last_mut().unwrap().1 += 1;
                }
            }
        }
        parts
    }

    /// "and N more" counts the lines of its part the text does not show, and
    /// a part with every line has no such count. A conflict shows both its
    /// sides, so one is never read without the other's count.
    #[test]
    fn each_part_counts_the_lines_it_does_not_show() {
        each_fit(|_, whole, budget, out| {
            let (text, whole) = (out.split("\n... truncated: ").next().unwrap(), parts(whole));
            let printed = parts(text);
            let sides = |label: &str| printed.iter().filter(|(p, ..)| p.ends_with(label)).count();
            assert_eq!(sides("  OURS:"), sides("  THEIRS:"), "at {budget}:\n{out}");
            for (part, shown, more) in &printed {
                if part.starts_with("# ") && *more == 0 {
                    // The head, which the left-out line alone may follow.
                    continue;
                }
                let (_, all, _) = whole.iter().find(|(p, ..)| p == part).unwrap();
                assert_eq!(shown + more, *all, "{part:?} at {budget}:\n{out}");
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
        use crate::search::print::tests::{READS, identifiers};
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
