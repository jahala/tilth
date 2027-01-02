//! Writes a search answer as text. It takes only the answer: every read
//! happened in `enrich`, or for callers in `callers::answer`, so printing
//! touches no file. Every count it writes is of what the answer holds.

use std::fmt::Write;
use std::path::Path;

use grep_regex::RegexMatcher;
use tilth_core::LineRange;
use tilth_core::program::callees::{ResolvedCallee, ResolvedCalleeNode};
use tilth_core::program::shown;
use tilth_core::program::siblings::ResolvedSibling;

use super::answer::{
    Body, CallSites, CallerBody, CallerPart, Callers, Entry, Fence, FenceLine, Impact, Layout,
    LeftOut, Locations, OtherReading, Overview, Part, Reading, Rows, Section, Site, Source,
    Uncalled,
};
use super::callers::called_name;
use super::symbol::word_pattern;
use super::{Door, other_owners_note, unsearched_note, window};
use crate::fit;
use crate::format::{
    self, FILES_SHOWN, calls_by_name_note, capped_list, elsewhere_note, lower_bound, noun, rel,
    unread_calls_notes,
};
use crate::types::{Capped, FacetKind, Hit, HitKind, SearchResult, UsagesAre, estimate_tokens};

/// What a search calls its hits, and a caller search its own, singular and
/// plural.
pub(super) const MATCHES: (&str, &str) = ("match", "matches");
pub(super) const CALL_SITES: (&str, &str) = ("call site", "call sites");

/// A facet's heading.
fn facet_name(kind: FacetKind) -> &'static str {
    match kind {
        FacetKind::Definitions => "Definitions",
        FacetKind::Implementations => "Implementations",
        FacetKind::Tests => "Tests",
        FacetKind::UsagesLocal => "Usages — same package",
        FacetKind::UsagesCross => "Usages — other",
    }
}

/// `part`: its header, overview, entries, location list and notes, and what
/// the fit left out. When it found nothing, the note on what was not
/// searched comes first, then the one on another way to read the query.
pub(super) fn part(out: &mut String, part: &Part<'_>) {
    let facts = part.facts;
    let [shown, ..] = part.counts();
    out.push_str(&format::search_header(
        &facts.query,
        &facts.searched,
        shown,
        facts.total_found,
        facts.definitions,
        facts.usages,
        facts.usages_are == UsagesAre::QualifiedName,
    ));
    let unsearched = unsearched_note(facts);
    let found = facts.total_found > 0;
    if !found {
        out.push_str(&unsearched);
    }
    if let Some(other) = part.other_reading {
        other_reading(out, other, &facts.scope);
    }
    if let Some(overview) = &part.overview {
        file_overview(out, overview, &facts.scope);
    }
    match &part.layout {
        Layout::Linear(list) => entries(out, list, facts),
        Layout::Faceted(facets) => {
            for facet in facets.iter().filter(|facet| !facet.entries.is_empty()) {
                let shown = facet.entries.iter().map(Entry::hits).sum();
                let total = facts.facet_totals[facet.kind as usize];
                let title = facet_name(facet.kind);
                let _ = write!(out, "\n\n## {title} ({})", count_label(shown, total));
                entries(out, &facet.entries, facts);
            }
        }
    }
    if let Some(list) = &part.locations {
        out.push('\n');
        locations(out, list, &facts.scope, MATCHES);
    }
    out.push_str(&other_owners_note(facts));
    if found {
        out.push_str(&unsearched);
    }
    if let Some(left) = &part.left_out {
        let _ = write!(out, "\n\n{}", left_out(left, MATCHES));
    }
}

/// The line on another way to read the query: that it names no file, or how it
/// was read, how to ask for the other in the words of the caller's door, and
/// what that finds.
fn other_reading(out: &mut String, other: &OtherReading, scope: &Path) {
    let (reading, query, matches, door) = match other {
        OtherReading::File {
            path,
            named,
            similar,
        } => {
            let _ = write!(
                out,
                "\n\n> No file has the path `{path}`, so its text was searched."
            );
            if !named.is_empty() {
                let files = capped_list(named.iter().map(|file| rel(file, scope)), FILES_SHOWN);
                let _ = write!(out, " Files of that name: {files}");
            }
            if let Some(file) = similar {
                let _ = write!(out, " A file has a similar name: {file}");
            }
            return;
        }
        OtherReading::Search {
            reading,
            query,
            matches,
            door,
        } => (reading, query, *matches, door),
    };
    let (read, kind, meant) = match reading {
        Reading::Pattern => ("literal text", "regex", "a pattern"),
        Reading::List => ("one text, comma included", "regex", "a list"),
        Reading::Literal => ("a pattern", "content", "literal text"),
        Reading::Slashes => (
            "a pattern, slashes included",
            "regex",
            "the pattern between them",
        ),
        Reading::AnyCase => ("case-sensitive text", "regex", "text in any case"),
    };
    let mut ask = match door {
        Door::Cli => format!("`--kind {kind}`"),
        Door::Mcp => format!("`kind: \"{kind}\"`"),
    };
    // The command line may hold a pattern between slashes, or its flags.
    if !matches!(reading, Reading::Pattern) {
        let _ = write!(ask, " with query `{query}`");
    }
    let (one, many) = MATCHES;
    let _ = write!(
        out,
        "\n\n> Read as {read}. {ask} reads it as {meant}: {matches} {}.",
        noun(matches, one, many)
    );
}

/// The line that ends an answer, after one that is blank: what it is worth in
/// tokens.
pub(super) fn footer(out: &mut String) {
    out.truncate(out.trim_end_matches('\n').len());
    let tokens = format::rounded(estimate_tokens(out.len() as u64));
    let _ = write!(out, "\n\n({tokens} tokens)");
}

/// A facet heading's count: `3` when it shows all it holds, `10/14` when
/// the cap left some out.
fn count_label(shown: usize, total: usize) -> String {
    if shown >= total {
        format!("{shown}")
    } else {
        format!("{shown}/{total}")
    }
}

/// Where the matches are, under a heading that says how much of that the
/// rows hold: every location, `src/a.rs:12,40-42`, or how many matches each
/// file has, `src/a.rs (37)`, and of either the first rows when some are
/// missing. Rows that only count end in how to get the lines, unless a
/// budget cut them: then the answer's last line says it.
pub(super) fn locations(
    out: &mut String,
    list: &Locations,
    root: &Path,
    (one, many): (&str, &str),
) {
    let kept = list.kept;
    match &list.rows {
        Rows::Lines(files) => {
            let _ = if kept < files.len() {
                write!(
                    out,
                    "\n## Locations in the first {kept} of {} files",
                    files.len()
                )
            } else if files
                .iter()
                .any(|file| file.lines.windows(2).any(|pair| pair[0] == pair[1]))
            {
                write!(out, "\n## Every location (a line with several {many} once)")
            } else {
                write!(out, "\n## Every location")
            };
            for file in &files[..kept] {
                let _ = write!(
                    out,
                    "\n{}:{}",
                    rel(&file.path, root),
                    line_list(&file.lines)
                );
            }
        }
        &Rows::Counts {
            ref first,
            more_files,
            more_matches,
        } => {
            let files = first.len() + more_files;
            let _ = if kept < files {
                write!(
                    out,
                    "\n## First {kept} of {files} files by number of {many}"
                )
            } else {
                write!(out, "\n## Files by number of {many}")
            };
            for (path, count) in &first[..kept] {
                let _ = write!(out, "\n{} ({count})", rel(path, root));
            }
            if kept == files {
                out.push_str("\nNarrow with scope or glob to list their lines.");
            } else if kept == first.len() {
                let what = format!(
                    "{more_files} {} with {more_matches} {}",
                    noun(more_files, "file", "files"),
                    noun(more_matches, one, many)
                );
                let _ = write!(
                    out,
                    "\n{}",
                    fit::left_out(&what, None, "Narrow with scope or glob.")
                );
            }
        }
    }
}

/// The line that ends a part the fit cut: `... truncated: 7 matches, 2
/// expansions and 1 section left out (budget: 1500). Raise budget, or
/// narrow with scope.`, its hits named by `hit`. The advice is short when
/// the line counts location rows too, so that no hit gives way to them.
fn left_out(left: &LeftOut, hit: (&str, &str)) -> String {
    let what = fit::counted([
        (left.hits, hit),
        (left.rows, ("location row", "location rows")),
        (left.bodies, ("expansion", "expansions")),
        (left.sections, ("section", "sections")),
    ]);
    let how = match left.rows {
        0 => "Raise budget, or narrow with scope.",
        _ => "Raise budget.",
    };
    fit::left_out(&what, Some(left.budget), how)
}

/// The overview of the file the query names: its path, size and outline.
fn file_overview(out: &mut String, overview: &Overview, root: &Path) {
    let _ = write!(
        out,
        "\n\n## File overview: {} ({} {})\n{}",
        rel(&overview.path, root),
        overview.lines,
        format::noun(overview.lines, "line", "lines"),
        overview.outline
    );
}

/// `entries`, each with the lines of its hits and the source under it.
fn entries(out: &mut String, entries: &[Entry<'_>], facts: &SearchResult) {
    for entry in entries {
        match entry {
            Entry::Definition {
                hit,
                range,
                owner,
                section,
                body,
            } => {
                let path = rel(&hit.path, &facts.scope);
                let noun = match hit.kind {
                    HitKind::Impl { .. } => "impl",
                    _ => "definition",
                };
                heading(out, &path, &ends(*range), noun, owner.as_deref());
                let code = match body {
                    Some(Body {
                        code: Source::Here(fence),
                        ..
                    }) => Some(fence),
                    _ => None,
                };
                matched_lines(out, &[hit], code, &facts.hits);
                if let Some(section) = section {
                    section_lines(out, section, &path, &facts.hits);
                }
                if let Some(body) = body {
                    body_lines(out, body, *range, &path, facts);
                }
            }
            Entry::Usages {
                hits,
                scope,
                around,
            } => {
                let path = rel(&hits[0].path, &facts.scope);
                let lines: Vec<u32> = hits.iter().map(|hit| hit.line).collect();
                let (one, many) = match facts.usages_are {
                    UsagesAre::Name | UsagesAre::QualifiedName => ("usage", "usages"),
                    UsagesAre::Text => MATCHES,
                };
                let what = match hits.len() {
                    1 => one.to_owned(),
                    n => format!("{n} {many}"),
                };
                heading(out, &path, &line_list(&lines), &what, scope.as_deref());
                matched_lines(out, hits, around.as_ref(), &facts.hits);
                if let Some(code) = around {
                    out.push('\n');
                    fence(out, code, &path, &facts.hits, None);
                }
            }
            Entry::Test(hit) => {
                let _ = write!(
                    out,
                    "\n  {}:{} — {}",
                    rel(&hit.path, &facts.scope),
                    hit.line,
                    window::line(hit.text.trim(), Some(&facts.hits)).of_line_that_goes_on(hit.cut)
                );
            }
        }
    }
}

/// The `###` line of an entry: its file and `lines`, `what` its hits are,
/// and the scope they are in.
fn heading(out: &mut String, path: &str, lines: &str, what: &str, scope: Option<&str>) {
    let _ = write!(out, "\n\n### {path}:{lines} [{what}");
    if let Some(scope) = scope {
        let _ = write!(out, " in {scope}");
    }
    out.push(']');
}

/// The line of each of `hits`, numbered, but one the entry's `code` shows.
fn matched_lines(out: &mut String, hits: &[&Hit], code: Option<&Fence>, matcher: &RegexMatcher) {
    for hit in hits {
        if code.is_none_or(|code| !code.shows(hit.line)) {
            let line = window::line(&hit.text, Some(matcher)).of_line_that_goes_on(hit.cut);
            let _ = write!(out, "\n-> [{}]   {line}", hit.line);
        }
    }
}

/// The lines of the section a heading opens in the file at `path`.
fn section_lines(out: &mut String, section: &Section, path: &str, hits: &RegexMatcher) {
    let Section { lines, rest } = section;
    out.push('\n');
    for line in lines {
        let _ = writeln!(out, "{}", window::line(line, Some(hits)));
    }
    if let Some(rest) = *rest {
        out.push_str(&fit::lines_left_out(rest, ("line", "lines"), Some(path)));
    }
}

/// The source under the definition on the lines of `range`, or the pointer to
/// where it is shown above, and what the definition uses.
fn body_lines(out: &mut String, body: &Body, range: LineRange, path: &str, facts: &SearchResult) {
    match &body.code {
        Source::Above { .. } => {
            let _ = write!(out, "\n\n{}", shown_above(path, range));
        }
        Source::Here(code) => {
            out.push('\n');
            fence(out, code, path, &facts.hits, None);
        }
    }
    let uses = &body.uses;
    calls(out, &uses.calls, uses.calls_by_name_only, &facts.scope);
    siblings(out, &uses.siblings, path);
}

/// The pointer to the source of `range` in the file at `path`.
fn shown_above(path: &str, range: LineRange) -> String {
    format!("[shown above] {path}:{}", ends(range))
}

/// The first and last of `lines`, as in `7-8`, and as in `7-7` for one line.
fn ends(lines: LineRange) -> String {
    format!("{}-{}", lines.first(), lines.last())
}

/// `code` as a code block labelled `path:start-end`, each line numbered.
/// With `call`, the line it names is marked `>` and the others are indented
/// to match.
fn fence(out: &mut String, code: &Fence, path: &str, hits: &RegexMatcher, call: Option<u32>) {
    let _ = write!(out, "\n```{path}:{}", ends(code.range));
    for line in &code.lines {
        let mark = match (call, line) {
            (None, _) => "",
            (Some(call), FenceLine::Code(n, _)) if *n == call => "> ",
            (Some(_), _) => "  ",
        };
        let _ = match line {
            FenceLine::Code(n, text) => {
                write!(out, "\n{mark}{n:>4} | {}", window::line(text, Some(hits)))
            }
            FenceLine::Gap(skipped) => write!(out, "\n{mark}       ... ({skipped} lines omitted)"),
        };
    }
    out.push_str("\n```");
}

/// The `-- calls --` footer: each callee, and under it the ones it calls.
fn calls(out: &mut String, calls: &Capped<ResolvedCalleeNode>, by_name_only: usize, root: &Path) {
    if calls.rows.is_empty() && by_name_only == 0 {
        return;
    }
    out.push_str("\n\n-- calls --");
    for node in &calls.rows {
        callee(out, "\n  ", &node.callee, root);
        for child in &node.children {
            callee(out, "\n    -> ", child, root);
        }
        if let Some(more) = format::and_more(node.children_found, node.children.len()) {
            let _ = write!(out, "\n    ... {more}");
        }
    }
    if let Some(more) = format::and_more(calls.found, calls.rows.len()) {
        let _ = write!(out, "\n  ... {more}");
    }
    if let Some(more) = format::more_by_name(by_name_only) {
        let _ = write!(out, "\n  {more}");
    }
}

/// One callee row: its name, place and signature.
fn callee(out: &mut String, lead: &str, callee: &ResolvedCallee, root: &Path) {
    let _ = write!(
        out,
        "{lead}{}  {}:{}",
        callee.name,
        rel(&callee.file, root),
        ends(callee.lines)
    );
    if let Some(signature) = &callee.signature {
        let _ = write!(out, "  {signature}");
    }
    if callee.by_name {
        let _ = write!(out, " {}", format::BY_NAME);
    }
}

/// The `-- siblings --` footer: the members of the parent the definition
/// at `path` uses.
fn siblings(out: &mut String, siblings: &Capped<ResolvedSibling>, path: &str) {
    if siblings.rows.is_empty() {
        return;
    }
    out.push_str("\n\n-- siblings --");
    for s in &siblings.rows {
        let _ = write!(
            out,
            "\n  {}  {path}:{}  {}",
            s.name,
            ends(s.lines),
            s.signature,
        );
    }
    if let Some(more) = format::and_more(siblings.found, siblings.rows.len()) {
        let _ = write!(out, "\n  ... {more}");
    }
}

/// Line numbers, comma-separated, a run of three or more as a range and a
/// repeated one once: `[50, 55, 56, 57, 57, 58, 63]` is `50,55-58,63`.
fn line_list(lines: &[u32]) -> String {
    let mut runs: Vec<LineRange> = Vec::new();
    for &line in lines {
        let alone = LineRange::one(line);
        match runs.last_mut() {
            Some(run) if line == run.last() || line == run.last() + 1 => *run = run.joined(alone),
            _ => runs.push(alone),
        }
    }
    let parts: Vec<String> = runs
        .into_iter()
        .map(|run| match run.count() {
            1 => run.first().to_string(),
            2 => format!("{},{}", run.first(), run.last()),
            _ => ends(run),
        })
        .collect();
    parts.join(",")
}

/// A caller search's answer. A lone target ends with the token count when
/// it has call sites; several targets each end with a blank line and share
/// one count.
pub(super) fn callers(answer: &Callers<'_>) -> String {
    let mut out = String::new();
    match &answer.parts[..] {
        [part] => {
            caller_part(&mut out, part, answer);
            if matches!(part, CallerPart::Sites(_)) {
                footer(&mut out);
            }
        }
        parts => {
            for part in parts {
                caller_part(&mut out, part, answer);
                out.push_str(match part {
                    CallerPart::Sites(_) => "\n",
                    CallerPart::NoSites { .. } => "\n\n",
                });
            }
            footer(&mut out);
        }
    }
    out
}

/// One target's part: the message for a target with no call site, or its
/// call sites.
fn caller_part(out: &mut String, part: &CallerPart<'_>, answer: &Callers<'_>) {
    match part {
        CallerPart::NoSites {
            target,
            name,
            elsewhere,
        } => {
            out.push_str(&no_callers_message(target, name, answer));
            if let Some(note) = elsewhere_note(*elsewhere, [called_name(target)]) {
                let _ = write!(out, "\n\n> {note}");
            }
        }
        CallerPart::Sites(part) => sites(out, part, answer),
    }
}

/// A target's call sites under their header, its second hop, and what holds
/// its name and was not read.
pub(super) fn sites(out: &mut String, part: &CallSites<'_>, answer: &Callers<'_>) {
    let CallSites {
        target,
        total,
        by_name,
        elsewhere,
        marker,
        sites,
        locations: list,
        impact,
        skipped,
        left_out: left,
    } = part;
    let hidden = total.saturating_sub(sites.len());
    let searched = shown::path(answer.searched);
    let _ = write!(out, "# Callers of \"{target}\" in {searched} — ");
    if hidden > 0 {
        let _ = write!(out, "{} of ", sites.len());
    }
    let (one, many) = CALL_SITES;
    let _ = writeln!(out, "{total} {}", noun(*total, one, many));
    if *by_name {
        let _ = writeln!(out, "{}", calls_by_name_note(called_name(target)));
    }
    if let Some(note) = elsewhere_note(*elsewhere, [called_name(target)]) {
        let _ = writeln!(out, "> {note}");
    }
    for site in sites {
        call_site(out, site, marker, answer.root);
    }
    if let Some(list) = list {
        locations(out, list, answer.root, CALL_SITES);
        out.push('\n');
    }
    if let Some(impact) = impact {
        second_hop(out, impact, answer.root);
    }
    if let Some(left) = left {
        let _ = writeln!(out, "\n{}", left_out(left, CALL_SITES));
    }
    for sentence in unread_calls_notes(skipped, [called_name(target)], answer.root) {
        let _ = writeln!(out, "\n> {sentence}");
    }
}

/// One call site: where it is, in which function, its line, and when it
/// expands the function's source, the call's line marked, or the pointer to
/// where that is shown above.
fn call_site(out: &mut String, site: &Site, marker: &RegexMatcher, root: &Path) {
    let path = rel(&site.path, root);
    let _ = write!(
        out,
        "\n## {path}:{} [caller: {}]\n-> {}\n",
        site.line,
        site.caller,
        window::line(&site.text, Some(marker))
    );
    match &site.body {
        Some(CallerBody::Source(code)) => {
            fence(out, code, &path, marker, Some(site.line));
            out.push('\n');
        }
        Some(CallerBody::Above(range)) => {
            let _ = writeln!(out, "\n{}", shown_above(&path, *range));
        }
        None => {}
    }
}

/// The `-- impact (2nd hop) --` block: the functions that call the
/// target's callers, the method names it could not attribute, and the
/// functions affected over both hops.
fn second_hop(out: &mut String, impact: &Impact, root: &Path) {
    let is_partial = !impact.skipped.is_empty();
    out.push_str("\n-- impact (2nd hop) --\n");
    let functions = &impact.functions;
    for reached in &functions.rows {
        let _ = writeln!(
            out,
            "  {:<20} {}:{}  -> {}",
            reached.function,
            rel(&reached.path, root),
            reached.line,
            reached.via
        );
    }
    let more = functions.found - functions.rows.len();
    if more > 0 {
        let _ = writeln!(out, "  ... and {} more", lower_bound(more, is_partial));
    }
    for name in &impact.unattributed {
        let _ = writeln!(
            out,
            "  {}: {} {}, not attributed ({} types define it)",
            name.name,
            lower_bound(name.sites, is_partial),
            noun(name.sites, "call site", "call sites"),
            name.types
        );
    }
    let elsewhere = impact.elsewhere.values().sum();
    if let Some(note) = elsewhere_note(elsewhere, impact.elsewhere.keys().map(String::as_str)) {
        let _ = writeln!(out, "  > {note}");
    }
    let names = impact.names.iter().map(String::as_str);
    for note in unread_calls_notes(&impact.skipped, names, root) {
        let _ = writeln!(out, "  > {note}");
    }
    let _ = writeln!(
        out,
        "\n{} {} affected across 2 hops{}.",
        lower_bound(impact.affected, is_partial),
        noun(impact.affected, "function", "functions"),
        if impact.method_calls_by_name {
            " (method calls by name)"
        } else {
            ""
        }
    );
}

/// The answer for a target with no call site. A name in a file that was not
/// searched may be called there, so the message names the file and the
/// search that reads it. One seen elsewhere in scope is likely reached
/// indirectly, so the message lists the ways; one that is not is likely a
/// typo or the wrong scope, and the list would mislead.
fn no_callers_message(target: &str, name: &Uncalled, answer: &Callers<'_>) -> String {
    let scope = shown::path(answer.searched);
    match name {
        Uncalled::Unsearched(skipped) => {
            let name = called_name(target);
            let mut out = format!(
                "# Callers of \"{target}\" in {scope} — no call site found in the files searched\n"
            );
            for sentence in unread_calls_notes(skipped, [name], answer.root) {
                let _ = write!(out, "\n> {sentence}");
            }
            let _ = write!(
                out,
                "\n> A text search reads a file of any size: `tilth_search` with query \"{name}\" \
                 and kind \"content\", or `tilth '/{}/'` on the command line.",
                word_pattern(name)
            );
            return out;
        }
        Uncalled::Absent => {
            return format!(
                "# Callers of \"{target}\" in {scope} — no call sites found\n\n\
                 The name \"{target}\" does not appear anywhere in scope. \
                 Check the spelling, or widen scope if you expected hits outside this directory."
            );
        }
        Uncalled::Seen => {}
    }
    // Only a glob can have left test files out.
    let glob_hint = if answer.glob {
        "\n  • test files (if `glob` excluded them)"
    } else {
        ""
    };
    format!(
        "# Callers of \"{target}\" in {scope} — no direct call sites found\n\n\
         \"{target}\" appears in the codebase but has no syntactic call sites. \
         tilth detects only direct, by-name calls; this symbol may still be reachable via:\n\
         \n  • interface / trait dispatch (Rust `dyn Trait`, Go interface, Java/Kotlin abstract method)\
         \n  • reflection or dynamic dispatch (`getattr`, `Method::invoke`, `eval`)\
         \n  • framework registration (HTTP routes, JSON-RPC, plugin systems, decorators)\
         \n  • function values stored in maps, structs, or passed as callbacks{glob_hint}\n\
         \nVerify with `tilth_search \"{target}\"` to see how it's referenced before assuming dead code."
    )
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]
pub(crate) mod tests {
    use std::collections::HashSet;
    use std::time::SystemTime;

    use tilth_core::program::cache::OutlineCache;
    use tilth_core::program::lang::outline_language;
    use tilth_core::{BloomFilterCache, Lang, Walk, WalkConfig};

    use super::*;
    use crate::search::{content, enrich::Reader};
    use crate::types::FileMatches;

    /// What a printer that reads nothing never names: the file system,
    /// tilth's reads, caches and walk, the caller walks, and the `Path`
    /// methods that touch the disk.
    pub(crate) const READS: [&str; 19] = [
        "fs",
        "source",
        "OutlineCache",
        "BloomFilterCache",
        "walk",
        "Walk",
        "find_callers_batch",
        "find_callers_and_owners",
        "target_seen_in_scope",
        "exists",
        "try_exists",
        "metadata",
        "symlink_metadata",
        "is_file",
        "is_dir",
        "is_symlink",
        "read_dir",
        "read_link",
        "canonicalize",
    ];

    /// Every identifier in the Rust `code`, comments and strings left out,
    /// so a grouped import or a method call names its parts.
    pub(crate) fn identifiers(code: &str) -> HashSet<&str> {
        let rust = outline_language(Lang::Rust).unwrap();
        let tree = tilth_core::program::parser::tree(&rust, code).unwrap();
        let mut names = HashSet::new();
        let mut nodes = vec![tree.root_node()];
        while let Some(node) = nodes.pop() {
            if node.child_count() == 0 && node.kind().ends_with("identifier") {
                names.insert(&code[node.byte_range()]);
            }
            nodes.extend(node.children(&mut node.walk()));
        }
        names
    }

    /// The printer takes only the answer: its code names no read.
    #[test]
    fn the_printer_reads_nothing() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/search/print.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let names = identifiers(&source[..source.find("#[cfg(test)]").unwrap()]);
        let reads: Vec<&str> = READS.into_iter().filter(|r| names.contains(r)).collect();
        assert!(reads.is_empty(), "print.rs names {reads:?}");
    }

    /// A location list's heading says "every location" only over the lines
    /// of every file. A list of counts, and the first rows of either, say
    /// what they are, and a list that counts ends in how to get the lines.
    #[test]
    fn a_location_list_says_what_it_leaves_out() {
        let file = |name: &str, lines: &[u32]| FileMatches {
            path: Path::new("/r").join(name),
            lines: lines.to_vec(),
        };
        let printed = |rows: &Rows, kept| {
            let mut out = String::new();
            let rows = rows.clone();
            locations(
                &mut out,
                &Locations { rows, kept },
                Path::new("/r"),
                MATCHES,
            );
            out
        };
        let lines = Rows::Lines([file("a.rs", &[3, 4, 5, 9]), file("b.rs", &[1])].into());
        assert_eq!(
            printed(&lines, 2),
            "\n## Every location\na.rs:3-5,9\nb.rs:1"
        );
        assert_eq!(
            printed(&lines, 1),
            "\n## Locations in the first 1 of 2 files\na.rs:3-5,9"
        );
        let twice = Rows::Lines([file("a.rs", &[3, 4, 4, 5])].into());
        assert_eq!(
            printed(&twice, 1),
            "\n## Every location (a line with several matches once)\na.rs:3-5"
        );

        let counts = |more_files, more_matches| Rows::Counts {
            first: [("/r/a.rs".into(), 4), ("/r/b.rs".into(), 1)].into(),
            more_files,
            more_matches,
        };
        assert_eq!(
            printed(&counts(0, 0), 2),
            "\n## Files by number of matches\na.rs (4)\nb.rs (1)\n\
             Narrow with scope or glob to list their lines."
        );
        assert_eq!(
            printed(&counts(1, 1), 2),
            "\n## First 2 of 3 files by number of matches\na.rs (4)\nb.rs (1)\n\
             ... truncated: 1 file with 1 match left out. Narrow with scope or glob."
        );
        assert_eq!(
            printed(&counts(7, 8), 1),
            "\n## First 1 of 9 files by number of matches\na.rs (4)"
        );
    }

    /// The line that ends a cut part names each kind it left out, and
    /// only those. One that counts location rows is no longer than it would
    /// be without them.
    #[test]
    fn the_left_out_line_names_what_the_fit_left_out() {
        let line = |hits, rows, bodies, sections| {
            let left = LeftOut {
                hits,
                rows,
                bodies,
                sections,
                budget: 1500,
            };
            left_out(&left, ("match", "matches"))
        };
        assert_eq!(
            line(7, 0, 2, 1),
            "... truncated: 7 matches, 2 expansions and 1 section left out (budget: 1500). \
             Raise budget, or narrow with scope."
        );
        assert_eq!(
            line(1, 0, 0, 0),
            "... truncated: 1 match left out (budget: 1500). Raise budget, or narrow with scope."
        );
        assert_eq!(
            line(0, 0, 1, 2),
            "... truncated: 1 expansion and 2 sections left out (budget: 1500). \
             Raise budget, or narrow with scope."
        );
        assert_eq!(
            line(7, 40, 2, 0),
            "... truncated: 7 matches, 40 location rows and 2 expansions left out (budget: 1500). \
             Raise budget."
        );
        for (hits, bodies) in [(7, 0), (7, 2)] {
            assert!(line(hits, 999, bodies, 0).len() <= line(hits, 0, bodies, 0).len());
        }
    }

    #[test]
    fn count_label_renders_displayed_over_total_only_when_truncated() {
        // No truncation — bare count.
        assert_eq!(count_label(3, 3), "3");
        // Defensive: shown > total (shouldn't happen in practice) — bare count.
        assert_eq!(count_label(4, 3), "4");
        // Truncated — displayed/total form.
        assert_eq!(count_label(10, 14), "10/14");
        // Zero / zero — still bare (no header is emitted at zero anyway).
        assert_eq!(count_label(0, 0), "0");
    }

    /// A section longer than its preview ends with how many lines it left
    /// out and how to see them; one that fits ends with its last line.
    #[test]
    fn a_long_section_ends_with_the_lines_it_left_out() {
        let hits = RegexMatcher::new("Big").unwrap();
        let print = |rest| {
            let section = Section {
                lines: vec!["first".to_string(), "second".to_string()],
                rest,
            };
            let mut out = String::new();
            section_lines(&mut out, &section, "a.md", &hits);
            out
        };
        assert_eq!(
            print(LineRange::new(4, 23)),
            "\nfirst\nsecond\n... truncated: 20 lines left out. \
             Read them with path \"a.md\" and section \"4-23\"."
        );
        assert_eq!(print(None), "\nfirst\nsecond\n");
    }

    #[test]
    fn grouped_usages_print_under_an_h3_heading() {
        let mut out = String::new();
        let lines = line_list(&[2, 3, 4, 9]);
        heading(&mut out, "a.ts", &lines, "4 usages", Some("function host"));
        assert_eq!(out, "\n\n### a.ts:2-4,9 [4 usages in function host]");
    }

    #[test]
    fn lines_out_of_order_are_no_run() {
        assert_eq!(line_list(&[114, 125, 123]), "114,125,123");
        assert_eq!(line_list(&[241, 235]), "241,235");
    }

    /// The message for `target`, whose `name` has no call site.
    fn no_callers(target: &str, name: &Uncalled, glob: bool) -> String {
        let root = Path::new("/repo");
        let answer = Callers {
            searched: root,
            root,
            glob,
            parts: Vec::new(),
        };
        no_callers_message(target, name, &answer)
    }

    #[test]
    fn no_callers_message_for_unseen_symbol_says_typo_or_scope() {
        let msg = no_callers("doesNotExist", &Uncalled::Absent, false);
        assert!(msg.contains("does not appear anywhere in scope"));
        assert!(msg.contains("Check the spelling"));
        // Must NOT include the indirect-dispatch hint — that would mislead.
        assert!(!msg.contains("interface"));
        assert!(!msg.contains("reflection"));
    }

    #[test]
    fn no_callers_message_for_seen_symbol_lists_indirection_modes() {
        let msg = no_callers("Foo", &Uncalled::Seen, false);
        assert!(msg.contains("appears in the codebase"));
        assert!(msg.contains("interface"));
        assert!(msg.contains("reflection"));
        assert!(msg.contains("framework registration"));
        assert!(msg.contains("Verify with `tilth_search"));
        // Must NOT pretend the symbol is missing — different signal than typo case.
        assert!(!msg.contains("does not appear"));
    }

    /// The "test files (if glob excluded them)" hint is only meaningful when
    /// the caller actually used a glob. Without a glob it would mislead an
    /// agent into thinking tilth filtered something it did not.
    #[test]
    fn no_callers_message_omits_glob_hint_when_no_glob() {
        let msg = no_callers("Foo", &Uncalled::Seen, false);
        assert!(
            !msg.contains("test files"),
            "glob-driven hint must not appear when no glob: {msg}"
        );
    }

    #[test]
    fn no_callers_message_includes_glob_hint_when_glob_set() {
        let msg = no_callers("Foo", &Uncalled::Seen, true);
        assert!(
            msg.contains("test files"),
            "glob-driven hint should appear when a glob is set: {msg}"
        );
    }

    /// A hit's line is left out over a fence that holds it, and printed when
    /// the fit leaves the fence out.
    #[test]
    fn a_hits_line_prints_only_without_a_fence_that_holds_it() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.rs");
        std::fs::write(&p, "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n").unwrap();
        let def = |line: u32, weight: u16, name: &str| {
            let kind = HitKind::Definition {
                name: name.to_string(),
                range: LineRange::one(line),
                weight,
            };
            Hit::new(
                &p,
                line,
                &format!("fn {name}()"),
                3,
                SystemTime::now(),
                kind,
            )
        };
        let hits = [def(1, 30, "alpha")];
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let facts = content::search("fn", walk, false, None, false).unwrap();
        let (cache, bloom) = (OutlineCache::new(), BloomFilterCache::new());
        let mut entries = Reader::new(1, &cache, &bloom).entries(&hits.iter().collect::<Vec<_>>());
        let print = |entries: &[Entry<'_>]| {
            let mut out = String::new();
            super::entries(&mut out, entries, &facts);
            out
        };

        let fenced = print(&entries);
        assert!(fenced.contains("   1 | fn alpha() {}"), "{fenced}");
        assert!(!fenced.contains("-> [1]"), "{fenced}");
        let Entry::Definition { body, .. } = &mut entries[0] else {
            panic!("a definition is one entry");
        };
        *body = None;
        assert_eq!(
            print(&entries),
            "\n\n### a.rs:1-1 [definition]\n-> [1]   fn alpha()"
        );
    }
}
