//! Writes a deps [`Answer`] to its budget, and reads nothing.

use std::collections::{BTreeMap, HashSet};
use std::fmt::{Display, Write as _};
use std::path::Path;

use super::Answer;
use crate::fit::{counted, left_out, longest};
use crate::format::{
    and_more, by_name_note, capped_list, noun, rel, rel_unit, skipped_files_note, times,
};
use crate::scope::Fallback;
use crate::types::Skip;
use tilth_core::program::deps::MAX_EXPORTED_SYMBOLS;
use tilth_core::program::lang::outline_language;
use tilth_core::program::shown;
use tilth_core::{Call, Caller, Dependent, DepsResult, FileType, Link, detect_file_type};

/// Dependents an import or the target's package confirms listed before the
/// rest are counted, unless the caller asks for the full list.
const MAX_DEPENDENTS: usize = 15;

/// Dependents found by name only listed before the rest are counted, unless
/// the caller asks for the full list or the target is not `importable`.
const MAX_BY_NAME: usize = 5;

/// Rows of one dependent's callers listed before the rest are summed up,
/// unless the caller asks for the full list.
const MAX_ROWS: usize = 10;

/// Names used from one local import listed before the rest are counted,
/// unless the caller asks for the full list.
const MAX_SYMBOLS: usize = 25;

/// What ends a line that [`MAX_ROWS`] or [`MAX_SYMBOLS`] cut.
const HOW: &str = "Set full to list them.";

/// Each kind of `Link`, in the order the lines counting unlisted dependents
/// come.
const LINKS: [Link; 3] = [Link::Imports, Link::SamePackage, Link::ByName];

/// The mark on a row that says how it is tied to the target.
const fn mark(link: Link) -> &'static str {
    match link {
        Link::Imports => "imports it",
        Link::SamePackage => "same package",
        Link::ByName => "by name",
    }
}

/// The dependents of this kind, in the line that counts unlisted ones.
const fn unlisted(link: Link) -> &'static str {
    match link {
        Link::Imports => "importing it",
        Link::SamePackage => "in its package",
        Link::ByName => "by name only",
    }
}

/// One thing a budget keeps or leaves out: the next item of its kind, in
/// print order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// A local import's path.
    LocalPath,
    /// The symbols used from a local import that has any.
    LocalSymbols,
    External,
    /// A row under "Used by".
    Dependent,
    /// A row under "Used by (tests)".
    Test,
}

/// The nouns after a count of these steps, for one and for more.
const fn nouns(step: Step) -> (&'static str, &'static str) {
    match step {
        Step::LocalPath => ("local import", "local imports"),
        Step::LocalSymbols => ("symbol list", "symbol lists"),
        Step::External => ("external import", "external imports"),
        Step::Dependent => ("dependent row", "dependent rows"),
        Step::Test => ("test row", "test rows"),
    }
}

/// How many of `steps` are `step`.
fn count(steps: &[Step], step: Step) -> usize {
    steps.iter().filter(|&&s| s == step).count()
}

/// Print `answer` as a compact, readable string of at most `budget` tokens,
/// `fallback` and the closing token count included.
///
/// Each "Used by" section lists the dependents an import or the target's
/// package confirms first, then those found by name only, the rarest name
/// first, and a row says how it is tied to the target. `full` lists every dependent;
/// otherwise the first `MAX_DEPENDENTS` confirmed ones and the first
/// `MAX_BY_NAME` found by name are listed and the rest counted. Where the
/// target is not `importable`, every dependent found by name is listed:
/// nothing tells them from real ones. Unless `full`, a dependent has its
/// first `MAX_ROWS` rows and one that sums up the others, and a local import
/// its first `MAX_SYMBOLS` names.
///
/// An answer over the budget keeps the longest prefix of [`Page::steps`]
/// that fits, and its last line counts the rest. The warning, the header and
/// the notes on what was not searched print whatever the budget.
pub(crate) fn print(answer: &Answer, fallback: Option<&Fallback>, budget: u64) -> String {
    let page = Page::new(answer, fallback, budget);
    let steps = page.steps();
    longest(
        steps.len(),
        budget,
        |n| page.text(&steps[..n], &[]),
        |n| page.text(&steps[..n], &steps[n..]),
    )
}

/// The parts of a printed answer, before a budget chooses among them.
struct Page<'a> {
    result: &'a DepsResult,
    scope: &'a Path,
    /// The scope warning, the header and the by-name note, and when nothing
    /// depends on the target, the note on the files skipped.
    head: String,
    dependents: Vec<Row<'a>>,
    tests: Vec<Row<'a>>,
    /// The other notes on what was not searched.
    notes: String,
    /// The most names a local import's line lists.
    max_symbols: usize,
    budget: u64,
}

impl<'a> Page<'a> {
    fn new(answer: &'a Answer, fallback: Option<&Fallback>, budget: u64) -> Self {
        let Answer {
            result,
            scope,
            full,
        } = answer;
        let (confirmed, by_name): (Vec<&Dependent>, Vec<&Dependent>) = result
            .used_by
            .iter()
            .partition(|d| d.link() != Link::ByName);
        let cap = |max: usize| if *full { usize::MAX } else { max };
        let by_name_cap = if result.importable {
            cap(MAX_BY_NAME)
        } else {
            usize::MAX
        };
        let listed = || {
            let confirmed = confirmed.iter().take(cap(MAX_DEPENDENTS));
            confirmed.chain(by_name.iter().take(by_name_cap)).copied()
        };

        let total = result.used_by.len();
        let target = rel(&result.target, scope);
        let mut head = fallback.map(ToString::to_string).unwrap_or_default();
        let _ = write!(
            head,
            "# Deps: {target} — {} local, {} {}, {total} {}",
            result.uses_local.len(),
            result.uses_external.len(),
            if result.looks_up_imports() {
                "external"
            } else {
                noun(result.uses_external.len(), "import", "imports")
            },
            noun(total, "dependent", "dependents"),
        );
        if !by_name.is_empty() {
            let _ = write!(
                head,
                ", {} of them by name only\n{}",
                by_name.len(),
                by_name_note(
                    "the file uses a name the target defines, but no import of the target \
                     binds it or the name it is reached through"
                )
            );
        }
        let is_code = matches!(
            detect_file_type(&result.target),
            FileType::Code(lang) if outline_language(lang).is_some()
        );
        let held = if is_code {
            "a name from"
        } else {
            "the name of"
        };
        let held = format!("{held} `{target}`");
        let skipped = skipped_files_note(Skip::TooLarge, &result.skipped_large, &held, scope)
            .map(|sentence| format!("> {sentence}"))
            .unwrap_or_default();
        let unsearched = if is_code {
            unsearched_note(result)
        } else if total == 0 {
            imports_only_note(&result.target)
        } else {
            String::new()
        };
        // With no dependent to show, the file that may be one comes first.
        let (head, notes) = if total == 0 {
            (assemble(&[&head, &skipped]), unsearched)
        } else {
            (head, assemble(&[&unsearched, &skipped]))
        };
        Self {
            result,
            scope,
            head,
            dependents: rows(listed(), false, scope, cap(MAX_ROWS)),
            tests: rows(listed(), true, scope, cap(MAX_ROWS)),
            notes,
            max_symbols: cap(MAX_SYMBOLS),
            budget,
        }
    }

    /// Everything a budget can leave out, in the order it is kept. The
    /// imports come first: the file bounds them, where its dependents could
    /// fill any budget.
    fn steps(&self) -> Vec<Step> {
        let local = &self.result.uses_local;
        let with_symbols = local.iter().filter(|dep| !dep.symbols.is_empty()).count();
        [
            (Step::LocalPath, local.len()),
            (Step::LocalSymbols, with_symbols),
            (Step::External, self.result.uses_external.len()),
            (Step::Dependent, self.dependents.len()),
            (Step::Test, self.tests.len()),
        ]
        .into_iter()
        .flat_map(|(step, n)| std::iter::repeat_n(step, n))
        .collect()
    }

    /// The answer with the steps `kept`, its count lines saying that `left`
    /// is left out.
    fn text(&self, kept: &[Step], left: &[Step]) -> String {
        let dependents = &self.dependents[..count(kept, Step::Dependent)];
        let tests = &self.tests[..count(kept, Step::Test)];
        // Where no row shows, the header alone counts the dependents.
        let unlisted = if dependents.is_empty() && tests.is_empty() {
            String::new()
        } else {
            self.unlisted_dependents(left)
        };
        let body = assemble(&[
            &self.head,
            &self.uses_local(
                count(kept, Step::LocalPath),
                count(kept, Step::LocalSymbols),
            ),
            &section(
                if self.result.looks_up_imports() {
                    "## Uses (external)"
                } else {
                    "## Imports (not looked up)"
                },
                &self.result.uses_external[..count(kept, Step::External)],
            ),
            &section("## Used by", dependents.iter().map(|row| &row.text)),
            &section("## Used by (tests)", tests.iter().map(|row| &row.text)),
            &unlisted,
            &self.notes,
            &self.left_out(left),
        ]);
        let tokens = crate::types::estimate_tokens(body.len() as u64);
        format!("{body}\n\n[~{tokens} tokens]")
    }

    /// The "Uses (local)" section: the first `paths` imports, the first
    /// `symbols` of those that have symbols with them.
    fn uses_local(&self, paths: usize, mut symbols: usize) -> String {
        section(
            "## Uses (local)",
            self.result.uses_local[..paths].iter().map(|dep| {
                let path = rel_unit(&dep.unit, self.scope);
                if dep.symbols.is_empty() || symbols == 0 {
                    return path;
                }
                symbols -= 1;
                let names = capped_list(dep.symbols.iter(), self.max_symbols);
                let mut line = format!("{path:<30} {names}");
                if dep.symbols.len() > self.max_symbols {
                    let _ = write!(line, ". {HOW}");
                }
                line
            }),
        )
    }

    /// The lines that count the dependents with no row outside `left`, one
    /// per kind of `Link` that has any.
    fn unlisted_dependents(&self, left: &[Step]) -> String {
        let dependents = self.dependents.len() - count(left, Step::Dependent);
        let tests = self.tests.len() - count(left, Step::Test);
        let rows = self.dependents[..dependents]
            .iter()
            .chain(&self.tests[..tests]);
        let listed: HashSet<&Path> = rows.filter_map(|row| row.first_of).collect();
        let lines = LINKS.into_iter().filter_map(|link| {
            let used_by = self.result.used_by.iter();
            let rest: Vec<&Dependent> = used_by
                .filter(|d| d.link() == link && !listed.contains(&*d.path))
                .collect();
            let more = and_more(rest.len(), 0)?;
            let why = match link {
                Link::Imports | Link::SamePackage => String::new(),
                Link::ByName => how_rare(&rest),
            };
            Some(format!("... {more} {}{why}", unlisted(link)))
        });
        lines.collect::<Vec<_>>().join("\n")
    }

    /// The last line, which counts the steps in `left`; empty when there are
    /// none.
    fn left_out(&self, left: &[Step]) -> String {
        if left.is_empty() {
            return String::new();
        }
        let kinds = [
            Step::LocalPath,
            Step::LocalSymbols,
            Step::External,
            Step::Dependent,
            Step::Test,
        ];
        let nouns = |step| match step {
            Step::External if !self.result.looks_up_imports() => ("import", "imports"),
            _ => nouns(step),
        };
        let what = counted(kinds.map(|step| (count(left, step), nouns(step))));
        left_out(
            &what,
            Some(self.budget),
            "Raise budget, or narrow with scope.",
        )
    }
}

/// What the names say of `rest`, dependents by name only with no row: how many
/// of them use one that no other file defines, or, where each uses shared
/// names, how many other files define the rarest.
fn how_rare(rest: &[&Dependent]) -> String {
    let mut counts: Vec<usize> = rest.iter().map(|d| d.other_definers).collect();
    counts.sort_unstable();
    let own = counts.partition_point(|&others| others == 0);
    match counts[..] {
        [_, ..] if own == counts.len() => ", each by a name no other file defines".to_owned(),
        _ if own > 0 => format!(", {own} by a name no other file defines"),
        [fewest, .., most] if fewest < most => {
            format!(", each by a name that {fewest} to {most} other files define too")
        }
        [others, ..] => {
            let define = noun(others, "other file defines", "other files define");
            format!(", each by a name that {others} {define} too")
        }
        [] => String::new(),
    }
}

/// The line that names what the call-site search left out, or nothing when
/// it searched every name. An importer is searched for every name.
fn unsearched_note(result: &DepsResult) -> String {
    /// Left-out names spelled out before the rest are counted.
    const NAMED: usize = 10;
    let unsearched = &result.unsearched;
    if unsearched.is_empty() {
        return String::new();
    }
    let mut named = unsearched
        .iter()
        .take(NAMED)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(more) = and_more(unsearched.len(), NAMED) {
        let _ = write!(named, " {more}");
    }
    let first = if result.searches_types_first() {
        "its types and the ones other files import by name"
    } else {
        "the ones other files import by name"
    };
    let callers = if result.importable {
        "callers by name"
    } else {
        "callers"
    };
    let (count, names) = (unsearched.len(), result.exported_count);
    let what = format!("the {callers} of {count} of {names} names");
    let how = format!(
        "Search with kind callers for {named}. \
         The {MAX_EXPORTED_SYMBOLS} searched are {first}, then the longest."
    );
    left_out(&what, None, &how)
}

/// The note that keeps the zero of a `target` that is not code from reading
/// as "unused".
fn imports_only_note(target: &Path) -> String {
    let name = target.file_name().map_or(target, Path::new);
    format!(
        "> Only imports were searched. Not searched: a path in a string, as in `open(\"{}\")`.",
        shown::path(name)
    )
}

/// A section's heading, then one item per line, or nothing for a section
/// without items.
fn section(heading: &str, items: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let mut out = String::new();
    for item in items {
        if out.is_empty() {
            out.push_str(heading);
        }
        out.push('\n');
        out.push_str(item.as_ref());
    }
    out
}

/// One line of a "Used by" section.
struct Row<'a> {
    text: String,
    /// The path of the row's dependent, on its first row.
    first_of: Option<&'a Path>,
}

/// The rows of `deps`, in their order, for what is in test code or for the
/// rest, as `in_tests` says. Of one file the first `cap` callers have a row,
/// and the others one for each kind of `Link` that ties them.
fn rows<'a>(
    deps: impl Iterator<Item = &'a Dependent>,
    in_tests: bool,
    scope: &Path,
    cap: usize,
) -> Vec<Row<'a>> {
    let mut out = Vec::new();
    for dep in deps {
        let mut first_of = Some(&*dep.path);
        let mut push = |text| {
            out.push(Row {
                text,
                first_of: first_of.take(),
            });
        };
        let file = rel(&dep.path, scope);
        let is_here = |in_test| (dep.is_test || in_test) == in_tests;
        let calls = || dep.calls.iter().filter(|call| is_here(call.in_test));
        let mut imports = dep.import_lines.iter();
        // One row per caller and link, at its first line. Rows follow their
        // callers' first lines, then their own lines, then the order of `Link`.
        let mut by_caller: BTreeMap<(&Caller, Link), (u32, Vec<&Call>)> = BTreeMap::new();
        for call in calls() {
            let row = by_caller
                .entry((&call.caller, call.link))
                .or_insert((call.line, Vec::new()));
            row.0 = row.0.min(call.line);
            row.1.push(call);
        }
        let mut rows: Vec<(&Caller, u32, Link, Vec<&Call>)> = by_caller
            .into_iter()
            .map(|((caller, link), (line, calls))| (caller, line, link, calls))
            .collect();
        let first_line = |caller: &Caller| {
            let lines = calls().filter(|call| call.caller == *caller);
            lines.map(|call| call.line).min()
        };
        // Callers that start on one line keep the order of their text.
        rows.sort_by_cached_key(|&(caller, line, link, _)| {
            (first_line(caller), caller.to_string(), line, link)
        });
        // A file whose imports of the target tie none of its calls.
        if !calls().any(|call| call.link == Link::Imports)
            && let Some(import) = imports.find(|import| is_here(import.in_test))
        {
            let loc = format!("{file}:{}", import.line);
            match &dep.via {
                Some(via) => {
                    let via = rel(via, scope);
                    push(format!("{loc:<30} imports it through {via}"));
                }
                None => {
                    push(format!("{loc:<30} imports it"));
                }
            }
        }
        // A row says how it is tied where that differs from the row above.
        let mut marked = None;
        let mut row = |who: &dyn Display, line, link, names: &str| {
            let loc = format!("{file}:{line}");
            let mut row = format!("{loc:<30} {who:<20} \u{2192} {names}");
            if marked.replace(link) != Some(link) {
                let _ = write!(row, " ({})", mark(link));
            }
            row
        };
        let unlisted = rows.split_off(cap.min(rows.len()));
        for (caller, line, link, calls) in rows {
            push(row(caller, line, link, &names(line, calls)));
        }
        for link in LINKS {
            let rows = || unlisted.iter().filter(|(_, _, of, _)| *of == link);
            let first = rows().map(|&(_, line, ..)| line).min();
            if let (Some(line), Some(more)) = (first, and_more(rows().count(), 0)) {
                let calls = rows().flat_map(|(.., calls)| calls).copied();
                let row = row(&more, line, link, &names(line, calls));
                push(format!("{row}. {HOW}"));
            }
        }
    }
    out
}

/// Each name that `calls` are of, once and in line order, for a row at
/// `line`: with the line of its first call where that is another, and how
/// many calls it has where they are more than one, as in `open, close:41 ×3`.
fn names<'a>(line: u32, calls: impl IntoIterator<Item = &'a Call>) -> String {
    let mut names: BTreeMap<&str, (u32, usize)> = BTreeMap::new();
    for call in calls {
        let (first, calls) = names.entry(&call.name).or_insert((call.line, 0));
        *first = call.line.min(*first);
        *calls += 1;
    }
    let mut names: Vec<(&str, (u32, usize))> = names.into_iter().collect();
    names.sort_by_key(|&(_, (first, _))| first);
    let names = names.into_iter().map(|(name, (first, calls))| {
        let mut said = name.to_string();
        if first != line {
            let _ = write!(said, ":{first}");
        }
        said + &times(calls)
    });
    names.collect::<Vec<_>>().join(", ")
}

/// Join non-empty parts with double newlines.
fn assemble(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|s| !s.trim().is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests;
