//! Prints an [`Answer`] as text. It reads nothing.

use std::collections::HashSet;
use std::fmt::Write;
use std::path::Path;

use crate::fit::{counted, left_out};
use crate::format::{elsewhere_note, lower_bound, noun, rel, span, unread_calls_notes};
use crate::types::estimate_tokens;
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
    doc.fit(budget, "Raise budget, or narrow with search or scope.")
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
    let how = format!("Raise budget, or scope to {rel_path}:<symbol> for one symbol.");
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
                "Raise budget.".to_string(),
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
                format!("Raise budget, or read {span} of {path}.")
            } else {
                "Raise budget.".to_string()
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
                "Raise budget.".to_string(),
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
    doc.fit(budget, "Raise budget, or narrow the range or scope.")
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
    let length = match (&change.change, change.change.edit()) {
        (ChangeType::Added, _) => Some(format!("new, {}", lines(change.spans.after())?)),
        (ChangeType::Deleted, _) => Some(format!("deleted, {}", lines(change.spans.before())?)),
        (_, Some(Edit::Body)) => {
            let old = change.spans.before()?.count();
            Some(format!("body, {old}→{}", lines(change.spans.after())?))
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
    let edit = change.change.edit().map(|edit| match edit {
        Edit::Signature => "signature changed",
        Edit::Body => "body changed",
    });
    let what = match &change.change {
        ChangeType::Added => "added",
        ChangeType::Deleted => "deleted",
        ChangeType::Unchanged => "unchanged",
        ChangeType::Renamed { .. } => "renamed",
        ChangeType::Moved { .. } => "moved",
        ChangeType::Edited(_) => return edit.unwrap_or_default().to_owned(),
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
            ..
        } => Some(format!("from {}", qualified(old_parent, old_name))),
        _ => None,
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
    let lines: Vec<String> = warnings.iter().map(warning_line).collect();
    (!lines.is_empty()).then(|| Section {
        heading: "\n".to_string(),
        names: None,
        holds: Item::Warning,
        parts: vec![Part::plain(lines)],
    })
}

/// One warning's line.
fn warning_line(warning: &Warning) -> String {
    let said = match warning {
        Warning::SignatureInMany { name, count } => {
            format!("warning: `{name}` signature changed in {count} locations — check callers")
        }
        Warning::Blast {
            name,
            callers,
            at_least,
            elsewhere,
        } => format!(
            "blast: `{name}` signature changed — {} {} may need updating{}",
            lower_bound(*callers, *at_least),
            noun(*callers, "caller", "callers"),
            elsewhere_note(*elsewhere, [name.as_str()])
                .map_or_else(String::new, |note| format!(". {note}"))
        ),
        Warning::BlastSkipped {
            skipped,
            names,
            under,
        } => {
            let notes = unread_calls_notes(skipped, names.iter().map(String::as_str), under);
            format!("blast: {}", notes.collect::<Vec<_>>().join(". "))
        }
        Warning::BlastNotCounted(wide) => format!(
            "blast: callers not counted: the scope's repository is {wide}, which is searched \
             only when a call starts from it"
        ),
        Warning::UntrackedLeftOut(n) => {
            let what = counted([(*n, ("untracked file", "untracked files"))]);
            return left_out(&what, None, "Narrow with scope.");
        }
    };
    format!("⚠ {said}")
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
mod tests;
