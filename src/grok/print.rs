//! Writes a grok [`Answer`], as far as its budget keeps it, and reads
//! nothing.

use std::collections::BTreeMap;
use std::fmt::{Display, Write as _};
use std::path::Path;

use super::Request;
use super::answer::{Answer, Body};
use super::fit::{self, Step, count};
use crate::fit::DEFAULT_BUDGET;
use crate::fit::{counted, left_out, lines_left_out};
use crate::format::{
    BY_NAME, and_more, calls_by_name_note, elsewhere_note, more_by_name, noun, rel, times,
    unread_calls_notes, unread_definitions_note,
};
use crate::search::window;
use tilth_core::LineRange;

/// Print `answer`, the answer to `request`, as compact markdown, its paths
/// relative to the scope's directory.
///
/// Sections are skipped when empty. Over the budget the answer keeps the
/// longest prefix of its steps that fits (see [`fit::fit`]), and its last
/// line counts the rest and says how to get it. The rest of the text prints
/// whatever the budget: the scope note, the header, the notes, the signature,
/// the doc line, and each section's heading with the line that counts what
/// the section does not show.
pub(crate) fn print(answer: &Answer, request: &Request) -> String {
    let budget = request.budget.unwrap_or(DEFAULT_BUDGET);
    fit::fit(answer, budget, |kept, left| {
        let page = Page {
            answer,
            request,
            kept,
            left,
        };
        page.text(budget)
    })
}

/// An answer with the steps a budget keeps.
struct Page<'a> {
    answer: &'a Answer,
    request: &'a Request,
    kept: &'a [Step],
    /// The steps counted as left out.
    left: &'a [Step],
}

impl Page<'_> {
    fn text(&self, budget: u64) -> String {
        let mut out = String::new();
        if let Some(fallback) = &self.request.fallback {
            let _ = write!(out, "{fallback}");
        }
        // The walk looked for the target's bare name, whatever qualified it.
        let name = [self.answer.target.name.as_str()];
        let mut skipped = String::new();
        for note in unread_calls_notes(&self.answer.skipped, name, self.scope()) {
            let _ = write!(skipped, "\n> {note}\n");
        }
        // With no caller to show, what may hold one comes first.
        let (first, last) =
            if self.answer.callers.rows.is_empty() && self.answer.tests.rows.is_empty() {
                (skipped, String::new())
            } else {
                (String::new(), skipped)
            };
        self.definition(&mut out, &first);
        self.callees(&mut out);
        self.callers(&mut out);
        self.siblings(&mut out);
        self.tests(&mut out);
        out.push_str(&last);
        if !self.left.is_empty() {
            let _ = write!(out, "\n{}", self.left_out(budget));
        }
        out
    }

    fn scope(&self) -> &Path {
        self.request.scope.dir()
    }

    /// How many of `step` print, as the counts say, and how many there are.
    fn shown_of(&self, step: Step) -> (usize, usize) {
        let held = self.answer.held(step);
        let shown = held - count(self.left, step);
        (shown, held + self.answer.capped(step))
    }

    /// The header, the `skipped` notes, the notes on ambiguity and on
    /// unread sides of merge conflicts, the signature, the first line of the
    /// doc and the bodies.
    fn definition(&self, out: &mut String, skipped: &str) {
        let target = &self.answer.target;
        let path = rel(&target.path, self.scope());
        let _ = writeln!(
            out,
            "# grok: {} [{path}:{}]",
            self.answer.label,
            target.lines.first()
        );
        out.push_str(skipped);
        let others = target.other_def_count;
        if others > 0 {
            let _ = writeln!(
                out,
                "\n> ambiguous: {others} other {} this name; \
                 set the target to `path:line` or `Type.name` for one of them",
                noun(others, "definition matches", "definitions match"),
            );
        }
        if let Some(note) = unread_definitions_note(&target.unread_sides, self.scope()) {
            let _ = writeln!(out, "\n> {note}");
        }
        if let Some(signature) = &target.signature {
            let _ = writeln!(out, "\n## signature\n{signature}");
        }
        let doc = target.doc.as_ref().and_then(|doc| doc.lines().next());
        if let Some(doc) = doc.map(str::trim).filter(|doc| !doc.is_empty()) {
            let _ = writeln!(out, "\n## doc\n{}", window::line(doc, None));
        }
        if !self.answer.body.lines.is_empty() {
            out.push_str("\n## body\n");
            self.body(out, &self.answer.body, Step::BodyLine, &path);
        }
        if let Some((callee, body)) = &self.answer.delegate_body {
            let path = rel(&callee.file, self.scope());
            let _ = writeln!(out, "\n## delegate body — {path}:{}", callee.lines.first());
            self.body(out, body, Step::DelegateLine, &path);
        }
    }

    /// The first and last lines of `body` that are kept, with a line between
    /// them on the others, which stand in the file at `path`. A body line
    /// holds no hit, so one longer than the line width shows its start.
    fn body(&self, out: &mut String, body: &Body, line: Step, path: &str) {
        let (head, tail) = body.ends(count(self.kept, line));
        let (shown, total) = self.shown_of(line);
        for text in head {
            let _ = writeln!(out, "{}", window::line(text, None));
        }
        let from = body.first + head.len() as u32;
        if let Some(rest) = LineRange::new(from, from + (total - shown) as u32 - 1) {
            let gap = lines_left_out(rest, ("line", "lines"), Some(path));
            let _ = writeln!(out, "{gap}");
        }
        for text in tail {
            let _ = writeln!(out, "{}", window::line(text, None));
        }
    }

    fn callees(&self, out: &mut String) {
        let answer = self.answer;
        if answer.held(Step::Callee) + answer.callees_by_name_only == 0 {
            return;
        }
        let _ = writeln!(
            out,
            "\n## callees ({} internal, {} extern)",
            answer.callees_internal.found, answer.callees_external.found
        );
        let shown = count(self.kept, Step::Callee);
        let internal = shown.min(answer.callees_internal.rows.len());
        self.by_file(
            out,
            answer.callees_internal.rows[..internal]
                .iter()
                .map(|callee| {
                    let mut row = format!(
                        "{:<20} [{}-{}]   {}",
                        callee.name,
                        callee.lines.first(),
                        callee.lines.last(),
                        callee.signature.as_deref().unwrap_or("")
                    );
                    if callee.by_name {
                        let _ = write!(row, " {BY_NAME}");
                    }
                    (callee.file.as_path(), callee.lines.first(), row)
                }),
        );
        for name in &answer.callees_external.rows[..shown - internal] {
            let _ = writeln!(out, "{name:<20} extern");
        }
        self.and_more(out, Step::Callee);
        if let Some(more) = more_by_name(answer.callees_by_name_only) {
            let _ = writeln!(out, "{more}");
        }
        for file in &answer.callees_maybe_in {
            let _ = writeln!(
                out,
                "callees may be defined in {} (over {}, not parsed)",
                rel(file, self.scope()),
                tilth_core::program::source::max_file_size_label()
            );
        }
    }

    fn callers(&self, out: &mut String) {
        let answer = self.answer;
        let elsewhere = elsewhere_note(answer.calls_elsewhere, [answer.target.name.as_str()]);
        let uncalled = uncalled_note(answer.named_on, &answer.target.name);
        if answer.callers.rows.is_empty() && elsewhere.is_none() && uncalled.is_none() {
            return;
        }
        self.counted_heading(out, Step::Caller, answer.callers_matched_by_name);
        for note in elsewhere.into_iter().chain(uncalled) {
            let _ = writeln!(out, "> {note}");
        }
        let kept = &answer.callers.rows[..count(self.kept, Step::Caller)];
        self.by_file(
            out,
            kept.iter().map(|m| {
                let row = format!("[{}]   in {}()", m.line, m.caller);
                (m.path.as_path(), m.line, row)
            }),
        );
        self.and_more(out, Step::Caller);
    }

    fn siblings(&self, out: &mut String) {
        let answer = self.answer;
        if answer.siblings.rows.is_empty() {
            return;
        }
        let path = rel(&answer.target.path, self.scope());
        let _ = writeln!(out, "\n## siblings ({path})");
        for sibling in &answer.siblings.rows[..count(self.kept, Step::Sibling)] {
            let _ = writeln!(
                out,
                "{:<24} [{}-{}]   {}",
                sibling.name,
                sibling.lines.first(),
                sibling.lines.last(),
                sibling.label
            );
        }
        self.and_more(out, Step::Sibling);
    }

    fn tests(&self, out: &mut String) {
        let answer = self.answer;
        if answer.tests.rows.is_empty() {
            return;
        }
        self.counted_heading(out, Step::Test, answer.tests_matched_by_name);
        for test in &answer.tests.rows[..count(self.kept, Step::Test)] {
            let path = rel(&test.path, self.scope());
            let calls = times(test.calls);
            let _ = writeln!(out, "{:<35} {path}:{}{calls}", test.name, test.line);
        }
        self.and_more(out, Step::Test);
    }

    /// A section's heading, with how many of `step` print and how many there
    /// are, and the note on how they were matched when it was by name.
    fn counted_heading(&self, out: &mut String, step: Step, matched_by_name: bool) {
        let (_, name) = step.nouns();
        let count = match self.shown_of(step) {
            (shown, total) if shown == total => total.to_string(),
            (shown, total) => format!("{shown} of {total}"),
        };
        let _ = writeln!(out, "\n## {name} ({count})");
        if matched_by_name {
            let _ = writeln!(out, "{}", calls_by_name_note(&self.answer.target.name));
        }
    }

    /// `rows`, each a file, a line in it and a text, under one line per file,
    /// in the order of the files and lines.
    fn by_file<'r>(
        &self,
        out: &mut String,
        rows: impl Iterator<Item = (&'r Path, u32, impl Display)>,
    ) {
        let mut files: BTreeMap<&Path, Vec<(u32, _)>> = BTreeMap::new();
        for (file, line, row) in rows {
            files.entry(file).or_default().push((line, row));
        }
        for (file, mut rows) in files {
            rows.sort_by_key(|&(line, _)| line);
            let _ = writeln!(out, "  {}", rel(file, self.scope()));
            for (_, row) in rows {
                let _ = writeln!(out, "    {row}");
            }
        }
    }

    /// The line that counts the rows of a section that do not print.
    fn and_more(&self, out: &mut String, step: Step) {
        let (shown, total) = self.shown_of(step);
        if let Some(more) = and_more(total, shown) {
            let _ = writeln!(out, "... {more}");
        }
    }

    /// The last line: what the budget left out, which a larger one shows, and
    /// what the caps did, which `full` raises.
    fn left_out(&self, budget: u64) -> String {
        let left = |step| count(self.left, step);
        let target = &self.answer.target;
        let mut how = String::from("Raise budget");
        if left(Step::BodyLine) > 0 {
            let path = rel(&target.path, self.scope());
            let _ = write!(
                how,
                ", or read L{}-{} of {path}",
                target.lines.first(),
                target.lines.last()
            );
        }
        how.push('.');
        let capped = kinds(|step| self.answer.capped(step));
        if !self.request.full && !capped.is_empty() {
            let _ = write!(
                how,
                " Set full to raise the caps, which left out {capped} more."
            );
        }
        left_out(&kinds(left), Some(budget), &how)
    }
}

/// The sentence for a target `name` that nothing calls and that `lines` lines
/// use.
fn uncalled_note(lines: usize, name: &str) -> Option<String> {
    (lines > 0).then(|| {
        format!(
            "No call found. {lines} other {} `{name}`, as a value, a type or in text. \
             Search for the name to see where.",
            noun(lines, "line names", "lines name")
        )
    })
}

/// What `count` counts of each kind of step, in words: `2 body lines and 1
/// caller`.
fn kinds(count: impl Fn(Step) -> usize) -> String {
    counted(Step::ALL.map(|step| (count(step), step.nouns())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tilth_core::LineRange;

    use crate::grok::answer::SiblingEntry;
    use crate::grok::fit::{
        steps,
        tests::{answer, bare, request, with_more},
    };

    /// A body line longer than the line width shows its start and its
    /// length; a short one shows whole.
    #[test]
    fn a_long_body_line_shows_its_start() {
        let long = format!("let s = \"{}\";", "x".repeat(1000));
        let mut answer = bare();
        answer.body = Body::slice(
            &format!("fn f() {{\n{long}\n}}"),
            LineRange::new(1, 3).unwrap(),
            60,
        );
        let out = print(&answer, &request(u64::MAX));
        let start = &long[..window::LINE_WIDTH];
        let body = format!("\n## body\nfn f() {{\n{start}… [1011 chars]\n}}\n");
        assert!(out.ends_with(&body), "{out}");
    }

    #[test]
    fn print_marks_an_ambiguous_target() {
        let mut answer = bare();
        answer.target.other_def_count = 3;
        let out = print(&answer, &request(u64::MAX));
        assert!(out.contains("ambiguous: 3 other definitions match"));
    }

    #[test]
    fn print_counts_the_siblings_the_caps_left_out() {
        let mut answer = bare();
        let peer = SiblingEntry {
            name: "peer".into(),
            lines: LineRange::new(5, 8).unwrap(),
            label: "fn".into(),
        };
        answer.siblings = with_more([peer], 16);
        let out = print(&answer, &request(u64::MAX));
        assert!(out.contains("... and 16 more"));
    }

    #[test]
    fn a_skipped_file_leads_when_no_caller_or_test_was_found() {
        let note = "> 1 file over 500 KB contains `f` and was not searched: huge.rs\n";
        let mut alone = bare();
        alone.skipped.too_large = vec!["/r/huge.rs".into()];
        let out = print(&alone, &request(1));
        assert!(
            out.starts_with(&format!("# grok: f [a.rs:1]\n\n{note}")),
            "{out}"
        );
        assert_eq!(out.matches(note).count(), 1, "{out}");
        let out = print(&answer(0), &request(u64::MAX));
        assert!(out.ends_with(&format!("\n{note}")), "{out}");
        assert_eq!(out.matches(note).count(), 1, "{out}");
    }

    /// A longer prefix can print shorter, since it takes from the counts of
    /// what is left out. The fit measures without those, where it never
    /// does, and still keeps the longest prefix that fits.
    #[test]
    fn the_longest_prefix_that_fits_is_kept_though_a_longer_one_prints_shorter() {
        let answer = answer(0);
        let steps = steps(&answer);
        let len = |kept, left| {
            let page = Page {
                answer: &answer,
                request: &request(100),
                kept,
                left,
            };
            page.text(100).len()
        };
        let printed: Vec<usize> = (0..=steps.len())
            .map(|n| len(&steps[..n], &steps[n..]))
            .collect();
        let measured: Vec<usize> = (0..=steps.len()).map(|n| len(&steps[..n], &[])).collect();
        assert!(!printed.is_sorted(), "{printed:?}");
        assert!(measured.is_sorted(), "{measured:?}");
        // Every budget of three digits prints a last line of one length.
        for budget in 100..1000 {
            let fits = |&&len: &&usize| len <= crate::fit::bytes(budget);
            let longest = printed.iter().rev().find(fits).unwrap_or(&printed[0]);
            let out = print(&answer, &request(budget));
            assert_eq!(out.len(), *longest, "{budget}: {out}");
        }
    }

    /// The printer and the fit take only the answer: their code names no
    /// read.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the source it checks"
    )]
    fn the_printer_reads_nothing() {
        use crate::search::print::tests::{READS, identifiers};
        for file in ["print.rs", "fit.rs"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/grok")
                .join(file);
            let source = std::fs::read_to_string(path).unwrap();
            let names = identifiers(&source[..source.find("#[cfg(test)]").unwrap()]);
            // `tilth_core::program::source` holds the size limit the callees
            // note names beside its reads, so the reads are named one by one.
            let reads: Vec<&str> = READS
                .into_iter()
                .filter(|r| *r != "source")
                .chain(["read", "read_source", "read_to_string", "OpenFile"])
                .filter(|r| names.contains(r))
                .collect();
            assert!(reads.is_empty(), "{file} names {reads:?}");
        }
    }
}
