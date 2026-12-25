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
            "# Deps: {target} — {} local, {} external, {total} {}",
            result.uses_local.len(),
            result.uses_external.len(),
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
                "## Uses (external)",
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
mod tests {
    use super::*;
    use crate::deps::{Request, deps};
    use crate::fit::fits;
    use std::path::PathBuf;
    use tilth_core::{Call, ImportLine, LocalDep, SymbolPath};

    const IMPORT: ImportLine = ImportLine {
        line: 1,
        in_test: false,
    };

    /// The caller of a call in the definition `name`, held by `owner`.
    fn caller(owner: Option<&str>, name: &str) -> Caller {
        Caller::Definition(SymbolPath {
            owner: owner.map(str::to_string),
            name: name.to_string(),
        })
    }

    /// Ties `dependent` and each of its calls to the target as `link` says.
    fn tie(dependent: &mut Dependent, link: Link) {
        dependent.import_lines = if link == Link::Imports {
            vec![IMPORT]
        } else {
            Vec::new()
        };
        dependent.same_package = link == Link::SamePackage;
        for call in &mut dependent.calls {
            call.link = link;
        }
    }

    /// `result` as the answer to a question asked with `full`, its paths
    /// under `/r`.
    fn answered(result: DepsResult, full: bool) -> Answer {
        Answer {
            result,
            scope: PathBuf::from("/r"),
            full,
        }
    }

    /// The deps of the file `path`, its dependents looked for in `scope`.
    fn deps_in(path: &Path, scope: &Path) -> String {
        let request = Request {
            path: path.to_path_buf(),
            scope: scope.to_path_buf(),
            fallback: None,
            full: false,
            budget: None,
        };
        let bloom = tilth_core::BloomFilterCache::new();
        deps(&request, &bloom, tilth_core::WalkConfig::default()).unwrap()
    }

    /// 20 dependents, the last 5 of them tests, as `analyze_deps` orders them.
    fn twenty_dependents() -> DepsResult {
        let used_by = (0..20)
            .map(|i| Dependent {
                path: PathBuf::from(format!("/r/user{i:02}.ts")),
                calls: vec![Call {
                    caller: caller(None, &format!("user{i}")),
                    name: "libFn".to_string(),
                    line: 2,
                    link: Link::Imports,
                    in_test: false,
                }],
                is_test: i >= 15,
                import_lines: vec![IMPORT],
                via: None,
                same_package: false,
                other_definers: 0,
            })
            .collect();
        DepsResult {
            target: PathBuf::from("/r/lib.ts"),
            uses_local: Vec::new(),
            uses_external: Vec::new(),
            used_by,
            skipped_large: Vec::new(),
            exported_count: 1,
            unsearched: Vec::new(),
            importable: true,
        }
    }

    /// A dependent that imports the target without calling it had no line,
    /// and the old note claimed a barrel file for any file with many names.
    #[test]
    fn importers_and_unsearched_names_are_shown() {
        let dependent = |name: &str, via: Option<&str>| Dependent {
            path: PathBuf::from(format!("/r/{name}")),
            calls: Vec::new(),
            is_test: false,
            import_lines: vec![ImportLine { line: 3, ..IMPORT }],
            via: via.map(|v| PathBuf::from(format!("/r/{v}"))),
            same_package: false,
            other_definers: 0,
        };
        let result = DepsResult {
            target: PathBuf::from("/r/lib.py"),
            uses_local: Vec::new(),
            uses_external: Vec::new(),
            used_by: vec![
                dependent("a.py", None),
                dependent("b.py", Some("pkg/__init__.py")),
            ],
            skipped_large: Vec::new(),
            exported_count: 27,
            unsearched: vec!["get_dependant".to_string(), "x_y".to_string()],
            importable: true,
        };
        let out = print(&answered(result, false), None, u64::MAX);
        assert!(
            out.contains("\na.py:3                         imports it\n"),
            "{out}"
        );
        assert!(
            out.contains("\nb.py:3                         imports it through pkg/__init__.py"),
            "{out}"
        );
        assert!(
            out.contains(
                "... truncated: the callers by name of 2 of 27 names left out. \
                 Search with kind callers for get_dependant, x_y. The 25 searched are \
                 the ones other files import by name, then the longest."
            ),
            "{out}"
        );
        assert!(!out.contains("barrel file detected"), "{out}");
        let left_out = DepsResult {
            target: PathBuf::from("/r/Lib.java"),
            exported_count: 26,
            unsearched: vec!["x_y".to_string()],
            importable: false,
            ..twenty_dependents()
        };
        let out = print(&answered(left_out, false), None, u64::MAX);
        assert!(
            out.contains(
                "... truncated: the callers of 1 of 26 names left out. \
                 Search with kind callers for x_y. The 25 searched are \
                 its types and the ones other files import by name, then the longest."
            ),
            "{out}"
        );
    }

    /// A test inside an application file is no use by the application, whose
    /// own import then ties no call.
    #[test]
    fn a_file_with_tests_of_its_own_has_rows_for_each() {
        let mut result = twenty_dependents();
        result.used_by.truncate(2);
        let in_test = |link| Call {
            caller: caller(Some("tests"), "t"),
            name: "libFn".to_string(),
            line: 9,
            link,
            in_test: true,
        };
        result.used_by[0].calls.push(in_test(Link::Imports));
        result.used_by[1].calls = vec![in_test(Link::Imports)];
        let out = print(&answered(result, false), None, u64::MAX);
        assert_eq!(
            under(&out, "## Used by"),
            [
                "user00.ts:2                    user0                \u{2192} libFn (imports it)",
                "user01.ts:1                    imports it",
            ]
        );
        assert_eq!(
            under(&out, "## Used by (tests)"),
            [
                "user00.ts:9                    tests.t              \u{2192} libFn (imports it)",
                "user01.ts:9                    tests.t              \u{2192} libFn (imports it)",
            ]
        );
    }

    /// #526: a file whose import of the target accounts for none of its
    /// calls keeps its `imports it` line, and its calls are by name.
    #[test]
    fn an_importer_whose_calls_are_all_by_name_keeps_its_import_line() {
        let mut result = twenty_dependents();
        result.used_by.truncate(1);
        let importer = &mut result.used_by[0];
        importer.import_lines = vec![IMPORT];
        importer.calls[0].link = Link::ByName;
        let out = print(&answered(result, false), None, u64::MAX);
        assert!(
            out.contains(
                "## Used by\n\
                 user00.ts:1                    imports it\n\
                 user00.ts:2                    user0                \u{2192} libFn (by name)"
            ),
            "{out}"
        );
        assert!(out.contains("1 dependent\n\n## Used by"), "{out}");
    }

    /// A file's rows follow its callers in line order, a caller's two kinds
    /// of tie on rows next to each other, and a row names its tie only where
    /// it differs from the row above.
    #[test]
    fn a_files_rows_follow_its_callers_and_name_each_change_of_tie() {
        let mut result = twenty_dependents();
        result.used_by.truncate(1);
        let call = |name_of_caller: &str, name: &str, line, link| Call {
            caller: caller(None, name_of_caller),
            name: name.to_string(),
            line,
            link,
            in_test: false,
        };
        result.used_by[0].calls = vec![
            call("late", "libFn", 9, Link::ByName),
            call("main", "open", 7, Link::ByName),
            call("main", "libFn", 3, Link::Imports),
            call("next", "close", 5, Link::ByName),
        ];
        let out = print(&answered(result, false), None, u64::MAX);
        assert!(
            out.contains(
                "## Used by\n\
                 user00.ts:3                    main                 \u{2192} libFn (imports it)\n\
                 user00.ts:7                    main                 \u{2192} open (by name)\n\
                 user00.ts:5                    next                 \u{2192} close\n\
                 user00.ts:9                    late                 \u{2192} libFn\n"
            ),
            "{out}"
        );
    }

    /// #533: a name stood on its row once for every call of it, and the row
    /// gave the line of none but the first.
    #[test]
    fn a_row_says_each_name_once_with_its_first_line_and_its_count() {
        let mut result = twenty_dependents();
        result.used_by.truncate(1);
        let call = |name: &str, line| Call {
            caller: caller(None, "main"),
            name: name.to_string(),
            line,
            link: Link::Imports,
            in_test: false,
        };
        result.used_by[0].calls = vec![
            call("close", 9),
            call("close", 5),
            call("libFn", 7),
            call("libFn", 8),
            call("libFn", 3),
            call("open", 3),
            call("wait", 4),
        ];
        let out = print(&answered(result, false), None, u64::MAX);
        assert!(
            out.contains(
                "## Used by\n\
                 user00.ts:3                    main                 \u{2192} \
                 libFn ×3, open, wait:4, close:5 ×2 (imports it)\n"
            ),
            "{out}"
        );
    }

    /// A dependent with a caller on each line of `links`, from line 1. The
    /// callers call `libFn`, and the last two `open`.
    fn many_callers(links: &[Link]) -> DepsResult {
        let mut result = twenty_dependents();
        result.used_by.truncate(1);
        let is_last_two = |line: u32| links.len() - (line as usize) < 2;
        let calls = links.iter().zip(1..).map(|(&link, line)| Call {
            caller: caller(None, &format!("f{line:02}")),
            name: String::from(if is_last_two(line) { "open" } else { "libFn" }),
            line,
            link,
            in_test: false,
        });
        result.used_by[0].calls = calls.collect();
        result
    }

    /// #533: the cap counted files, so one file could have any number of
    /// rows.
    #[test]
    fn the_rows_of_one_dependent_past_the_cap_are_summed_up() {
        let answer = |full| answered(many_callers(&[Link::Imports; 16]), full);
        let out = print(&answer(false), None, u64::MAX);
        assert_eq!(listed(&out), MAX_ROWS + 1, "{out}");
        assert!(
            out.contains(
                "\nuser00.ts:10                   f10                  \u{2192} libFn\n\
                 user00.ts:11                   and 6 more           \u{2192} \
                 libFn ×4, open:15 ×2. Set full to list them.\n"
            ),
            "{out}"
        );
        let full = print(&answer(true), None, u64::MAX);
        assert_eq!(listed(&full), 16, "{full}");
        assert!(!full.contains(" more"), "{full}");
        let at_the_cap = answered(many_callers(&[Link::Imports; MAX_ROWS]), false);
        let out = print(&at_the_cap, None, u64::MAX);
        assert_eq!(listed(&out), MAX_ROWS, "{out}");
        assert!(!out.contains(" more"), "{out}");
    }

    /// The rows summed up may be the ones an import confirms.
    #[test]
    fn the_rows_past_the_cap_are_summed_up_by_how_they_are_tied() {
        let mut links = [Link::ByName; 16];
        links[11] = Link::Imports;
        links[13] = Link::Imports;
        let out = print(&answered(many_callers(&links), false), None, u64::MAX);
        assert!(
            out.contains(
                "\nuser00.ts:12                   and 2 more           \u{2192} \
                 libFn ×2 (imports it). Set full to list them.\n\
                 user00.ts:11                   and 4 more           \u{2192} \
                 libFn ×2, open:15 ×2 (by name). Set full to list them.\n"
            ),
            "{out}"
        );
    }

    /// An include takes every name the target uses of a header, which can be
    /// hundreds.
    #[test]
    fn the_names_of_one_local_import_past_the_cap_are_counted() {
        let names = |count: usize, full| {
            let mut result = twenty_dependents();
            result.uses_local = vec![LocalDep {
                unit: tilth_core::Unit::File(PathBuf::from("/r/lib.h")),
                symbols: (0..count).map(|i| format!("NAME_{i:02}")).collect(),
            }];
            let out = print(&answered(result, full), None, u64::MAX);
            under(&out, "## Uses (local)").join("\n")
        };
        let cut = names(MAX_SYMBOLS + 7, false);
        assert!(
            cut.ends_with("NAME_23, NAME_24, and 7 more. Set full to list them."),
            "{cut}"
        );
        assert!(names(MAX_SYMBOLS, false).ends_with("NAME_23, NAME_24"));
        assert!(names(MAX_SYMBOLS + 7, true).ends_with("NAME_30, NAME_31"));
    }

    /// A caller's rows of two kinds of tie on one line follow the order of
    /// `Link`, on every render.
    #[test]
    fn a_callers_rows_on_one_line_render_the_same_every_time() {
        let mut result = twenty_dependents();
        result.used_by.truncate(1);
        let call = |name: &str, link| Call {
            caller: caller(None, "build"),
            name: name.to_string(),
            line: 4,
            link,
            in_test: false,
        };
        result.used_by[0].calls = vec![call("new", Link::ByName), call("libFn", Link::Imports)];
        let answer = answered(result, false);
        let first = print(&answer, None, u64::MAX);
        assert!(
            first.contains(
                "user00.ts:4                    build                \u{2192} libFn (imports it)\n\
                 user00.ts:4                    build                \u{2192} new (by name)"
            ),
            "{first}"
        );
        for _ in 0..50 {
            assert_eq!(print(&answer, None, u64::MAX), first);
        }
    }

    /// Callers whose first calls share a line keep the order of their
    /// printed text: `Zed.run` before `alpha`, as `Z` sorts before `a`.
    #[test]
    fn callers_on_one_first_line_follow_the_order_of_their_text() {
        let mut result = twenty_dependents();
        result.used_by.truncate(1);
        let call = |caller, line| Call {
            caller,
            name: "libFn".to_string(),
            line,
            link: Link::Imports,
            in_test: false,
        };
        result.used_by[0].calls = vec![
            call(caller(None, "alpha"), 4),
            call(caller(Some("Zed"), "run"), 4),
        ];
        let out = print(&answered(result, false), None, u64::MAX);
        assert!(
            out.contains(
                "user00.ts:4                    Zed.run              \u{2192} libFn (imports it)\n\
                 user00.ts:4                    alpha                \u{2192} libFn\n"
            ),
            "{out}"
        );
    }

    /// A dependent found only because it calls a name the target defines,
    /// with no import of the target, may call another definition of that
    /// name: on a short name such as `new`, most of them do. The count says
    /// how many are of that kind, so it does not read as exact.
    #[test]
    fn dependents_matched_by_name_only_are_counted_apart() {
        let mut result = twenty_dependents();
        for d in &mut result.used_by[..12] {
            tie(d, Link::ByName);
        }
        let out = print(&answered(result, false), None, u64::MAX);
        assert!(
            out.contains("20 dependents, 12 of them by name only"),
            "{out}"
        );
        assert!(out.contains("> By name:"), "{out}");
        let all_imported = print(&answered(twenty_dependents(), false), None, u64::MAX);
        assert!(!all_imported.contains("by name only"), "{all_imported}");
        assert!(!all_imported.contains("By name:"), "{all_imported}");
    }

    /// #379: `main.rs` reaches `foo.rs` through `mod foo;` and `bar.rs`
    /// through `use`, while `unrelated.rs` calls its own `new` and `render`.
    /// The rows looked the same, so the real dependents could not be told
    /// from the coincidence. #526: in a file that imports the target, a
    /// call on a value (`w.render()`) is by name, as no import names it.
    #[test]
    fn each_dependent_says_whether_an_import_confirms_it() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let files = [
            (
                "main.rs",
                "mod foo;\nmod bar;\n\nfn main() {\n    foo::run_engine();\n    let w = foo::Widget::new();\n    w.render();\n}\n",
            ),
            (
                "foo.rs",
                "pub struct Widget;\n\nimpl Widget {\n    pub fn new() -> Self { Widget }\n    pub fn render(&self) {}\n}\n\npub fn run_engine() {}\n",
            ),
            (
                "bar.rs",
                "use crate::foo::Widget;\nuse super::foo;\n\npub fn build() -> Widget { foo::run_engine(); Widget::new() }\npub fn rebuild() { foo::run_engine(); }\n",
            ),
            // Sorts first by path, so only the rule puts it last.
            (
                "a_unrelated.rs",
                "pub struct Other;\nimpl Other { pub fn new() -> Self { Other } pub fn render(&self) {} }\npub fn go() { let o = Other::new(); o.render(); }\n",
            ),
        ];
        for (name, text) in files {
            std::fs::write(src.join(name), text).unwrap();
        }
        let out = deps_in(&src.join("foo.rs"), tmp.path());
        assert!(
            out.contains(
                "## Used by\n\
                 src/bar.rs:4                   build                \u{2192} new, run_engine (imports it)\n\
                 src/bar.rs:5                   rebuild              \u{2192} run_engine\n\
                 src/main.rs:5                  main                 \u{2192} run_engine, new:6 (imports it)\n\
                 src/main.rs:7                  main                 \u{2192} render (by name)\n\
                 src/a_unrelated.rs:3           go                   \u{2192} new, render (by name)\n"
            ),
            "{out}"
        );
    }

    /// 2 dependents that import the target, then 8 found by name only.
    fn mostly_by_name() -> DepsResult {
        let mut result = twenty_dependents();
        result.used_by.truncate(10);
        for d in &mut result.used_by[..8] {
            tie(d, Link::ByName);
        }
        result
    }

    /// On tilth's own `src/config.rs`, 42 of 46 rows were coincidental name
    /// matches, and the 15 listed ones hid the 4 an import confirms.
    #[test]
    fn dependents_an_import_confirms_come_first_and_by_name_ones_are_capped() {
        let out = print(&answered(mostly_by_name(), false), None, u64::MAX);
        let rows: Vec<&str> = out.lines().filter(|l| l.starts_with("user")).collect();
        assert_eq!(rows.len(), 7, "{out}");
        assert!(rows[0].starts_with("user08.ts:2") && rows[0].ends_with("(imports it)"));
        assert!(rows[1].starts_with("user09.ts:2") && rows[1].ends_with("(imports it)"));
        for (row, n) in rows[2..].iter().zip(0..) {
            assert!(row.starts_with(&format!("user{n:02}.ts:2")), "{out}");
            assert!(row.ends_with("(by name)"), "{out}");
        }
        assert!(out.contains("\n... and 3 more by name only"), "{out}");
        assert!(!out.contains("importing it"), "{out}");

        let full = print(&answered(mostly_by_name(), true), None, u64::MAX);
        assert_eq!(listed(&full), 10, "{full}");
        assert!(!full.contains("more by name only"), "{full}");
    }

    /// A bare count of the rest did not say whether to ask for them.
    #[test]
    fn the_count_of_the_rest_by_name_says_how_rare_their_names_are() {
        let rest = |others: [usize; 8]| {
            let mut result = mostly_by_name();
            for (dependent, others) in result.used_by.iter_mut().zip(others) {
                dependent.other_definers = others;
            }
            let out = print(&answered(result, false), None, u64::MAX);
            let line = out.lines().find(|line| line.starts_with("... and "));
            line.unwrap().to_owned()
        };
        assert_eq!(
            rest([0, 0, 0, 0, 0, 0, 0, 44]),
            "... and 3 more by name only, 2 by a name no other file defines"
        );
        assert_eq!(
            rest([0; 8]),
            "... and 3 more by name only, each by a name no other file defines"
        );
        assert_eq!(
            rest([0, 0, 0, 0, 0, 1, 1, 1]),
            "... and 3 more by name only, each by a name that 1 other file defines too"
        );
        assert_eq!(
            rest([0, 0, 2, 2, 7, 12, 44, 44]),
            "... and 3 more by name only, each by a name that 12 to 44 other files define too"
        );
    }

    /// The note explains the header's count of dependents found by name
    /// only: an importer's calls marked by name add no count, and no note.
    #[test]
    fn the_by_name_note_shows_only_under_a_by_name_count() {
        let mut result = twenty_dependents();
        result.used_by.truncate(2);
        result.used_by[0].calls[0].link = Link::ByName;
        let has_note = |answer: &Answer| print(answer, None, u64::MAX).contains("\n> By name:");
        let mut answer = answered(result, false);
        assert!(!has_note(&answer));
        tie(&mut answer.result.used_by[1], Link::ByName);
        assert!(has_note(&answer));
    }

    /// The header kept the by-name count under a budget while the note that
    /// explains it was cut first.
    #[test]
    fn the_by_name_note_stays_with_the_header_under_any_budget() {
        let answer = answered(mostly_by_name(), false);
        for budget in [u64::MAX, 60, 40, 1] {
            let out = print(&answer, None, budget);
            assert!(
                out.starts_with(
                    "# Deps: lib.ts — 0 local, 0 external, 10 dependents, 8 of them by name only\n\
                     > By name: "
                ),
                "{budget}: {out}"
            );
        }
    }

    /// #379: Go files of one package call each other with no import, so
    /// each was a dependent by name only and capped with the coincidences,
    /// though a change to the target breaks them.
    #[test]
    fn dependents_in_the_target_package_are_confirmed() {
        let tmp = tempfile::tempdir().unwrap();
        let files = [
            (
                "pkg/target.go",
                "package pkg\n\nfunc Helper() int { return 1 }\n",
            ),
            (
                "pkg/same.go",
                "package pkg\n\nfunc useIt() int { return Helper() }\n",
            ),
            (
                "other/far.go",
                "package other\n\nfunc far() int { return Helper() }\n",
            ),
        ];
        for (rel, text) in files {
            let path = tmp.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let out = deps_in(&tmp.path().join("pkg/target.go"), tmp.path());
        assert!(
            out.contains(
                "## Used by\n\
                 pkg/same.go:3                  useIt                \u{2192} Helper (same package)\n\
                 other/far.go:3                 far                  \u{2192} Helper (by name)\n"
            ),
            "{out}"
        );
        assert!(
            out.contains("2 dependents, 1 of them by name only"),
            "{out}"
        );
    }

    /// Past the cap, the dependents in the target's package are counted
    /// apart from those that import it.
    #[test]
    fn unlisted_dependents_are_counted_by_how_they_reach_the_target() {
        let mut result = twenty_dependents();
        for d in &mut result.used_by[..10] {
            tie(d, Link::SamePackage);
        }
        let mut answer = answered(result, false);
        let out = print(&answer, None, u64::MAX);
        let rows: Vec<&str> = out.lines().filter(|l| l.starts_with("user")).collect();
        assert_eq!(rows.len(), 15, "{out}");
        assert!(rows[0].ends_with("(same package)"), "{out}");
        assert!(rows[14].ends_with("(imports it)"), "{out}");
        assert!(out.contains("\n... and 5 more importing it"), "{out}");
        assert!(!out.contains("in its package"), "{out}");
        assert!(!out.contains("by name"), "{out}");

        for d in &mut answer.result.used_by[10..] {
            tie(d, Link::SamePackage);
        }
        let out = print(&answer, None, u64::MAX);
        assert!(out.contains("\n... and 5 more in its package"), "{out}");
        assert!(!out.contains("importing it"), "{out}");
    }

    /// Where what uses the target does not import it (a Java file, a C source
    /// file), every dependent not in its package is found by name, and a
    /// cap would hide real ones with nothing to tell them apart.
    #[test]
    fn dependents_by_name_are_all_listed_when_the_target_is_not_importable() {
        let mut result = mostly_by_name();
        result.importable = false;
        let out = print(&answered(result, false), None, u64::MAX);
        assert_eq!(listed(&out), 10, "{out}");
        assert!(!out.contains("more by name only"), "{out}");
        assert!(
            out.contains("10 dependents, 8 of them by name only"),
            "{out}"
        );
    }

    /// Without the note, a zero for such a file reads as "unused".
    #[test]
    fn a_file_that_is_not_code_and_has_no_importer_says_what_was_not_searched() {
        let note = "\n\n> Only imports were searched. Not searched: a path in a string, as in \
                    `open(\"data.json\")`.\n";
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (file, text) in [
            ("data.json", "{}"),
            ("used.json", "{}"),
            ("Makefile", "all:\n"),
            ("main.js", "import \"./used.json\";\nfunction main() {}\n"),
        ] {
            std::fs::write(root.join(file), text).unwrap();
        }
        let data = deps_in(&root.join("data.json"), root);
        assert!(data.contains("0 dependents"), "{data}");
        assert!(data.contains(note), "{data}");
        let make = deps_in(&root.join("Makefile"), root);
        assert!(make.contains("`open(\"Makefile\")`"), "{make}");
        for searched in ["used.json", "main.js"] {
            let out = deps_in(&root.join(searched), root);
            assert!(!out.contains("Only imports"), "{out}");
        }
    }

    #[test]
    fn a_skipped_file_holds_the_name_of_a_target_that_is_not_code() {
        let mut result = twenty_dependents();
        result.used_by.clear();
        result.target = PathBuf::from("/r/data.json");
        result.skipped_large = vec![PathBuf::from("/r/big.ts")];
        let out = print(&answered(result, false), None, u64::MAX);
        let said = "\n\n> 1 file over 500 KB contains the name of `data.json` and was not \
                    searched: big.ts\n\n> Only imports were searched.";
        assert!(out.contains(said), "{out}");
    }

    fn listed(out: &str) -> usize {
        out.lines().filter(|l| l.starts_with("user")).count()
    }

    #[test]
    fn default_lists_fifteen_and_counts_the_rest() {
        let out = print(&answered(twenty_dependents(), false), None, u64::MAX);
        assert!(out.contains("20 dependents"), "{out}");
        assert_eq!(listed(&out), 15, "{out}");
        assert!(out.contains("... and 5 more importing it"), "{out}");
    }

    /// `--full` used to change nothing: the cap sat in the analysis.
    #[test]
    fn full_lists_every_dependent() {
        let out = print(&answered(twenty_dependents(), true), None, u64::MAX);
        assert_eq!(listed(&out), 20, "{out}");
        assert!(out.contains("## Used by (tests)"), "{out}");
        assert!(!out.contains("more importing it"), "{out}");
    }

    /// Test rows go first, and the dependents that lose every row are counted
    /// by how they are tied (#422).
    #[test]
    fn a_budget_cut_says_how_many_dependents_are_not_listed() {
        let answer = answered(twenty_dependents(), true);
        let whole = print(&answer, None, u64::MAX);
        let tokens = crate::types::estimate_tokens(whole.len() as u64);

        let some = print(&answer, None, tokens / 2);
        let left = 15 - listed(&some);
        assert!((1..15).contains(&left), "{some}");
        assert!(
            some.contains(&format!("\n... and {} more importing it\n", left + 5)),
            "{some}"
        );
        assert!(
            some.contains(&format!(
                "truncated: {left} dependent rows and 5 test rows left out"
            )),
            "{some}"
        );

        // With no row to add to, the header alone counts the dependents.
        let none = print(&answer, None, 60);
        assert_eq!(listed(&none), 0, "{none}");
        assert!(
            none.contains("20 dependents\n\n... truncated: 15 dependent rows"),
            "{none}"
        );
    }

    /// Without its symbols, a path with a space was cut at the space.
    #[test]
    fn a_local_path_with_a_space_prints_whole_without_its_symbols() {
        let mut result = twenty_dependents();
        result.uses_local = vec![LocalDep {
            unit: tilth_core::Unit::File(PathBuf::from("/r/lib/my helpers.ts")),
            symbols: (0..8).map(|i| format!("formatCustomerName{i}")).collect(),
        }];
        let answer = answered(result, false);
        let paths_only: Vec<String> = (1..200)
            .map(|budget| print(&answer, None, budget))
            .filter(|out| out.contains("truncated: 1 symbol list and"))
            .collect();
        assert_ne!(paths_only.len(), 0);
        for out in paths_only {
            assert!(
                out.contains("## Uses (local)\nlib/my helpers.ts\n"),
                "{out}"
            );
        }
    }

    /// The answer printed to a budget, below the warning of a scope that does
    /// not exist.
    fn printer(answer: &Answer) -> impl Fn(u64) -> String + use<'_> {
        let root = tempfile::tempdir().unwrap();
        let walk = tilth_core::WalkConfig::default();
        let (_, fallback) = crate::scope::mcp(Some("typo"), Some(root.path()), None, walk).unwrap();
        assert!(fallback.is_some());
        move |budget| print(answer, fallback.as_ref(), budget)
    }

    /// Every budget from none to past the whole of a [`crowded`] answer.
    const BUDGETS: std::ops::Range<u64> = 1..2000;

    /// An answer with more of everything than a small budget holds. The
    /// external imports have names of one byte, so a count line shrinks by
    /// more than the last of them adds. One dependent and one test have more
    /// rows than the cap, and one local import more names.
    fn crowded(full: bool) -> Answer {
        let links = [Link::Imports, Link::SamePackage, Link::ByName];
        let mut result = twenty_dependents();
        result.uses_local = (0..7)
            .map(|i| LocalDep {
                unit: tilth_core::Unit::File(PathBuf::from(format!("/r/lib/part{i}.ts"))),
                symbols: (0..if i == 5 { MAX_SYMBOLS + 3 } else { i % 3 })
                    .map(|s| format!("part{i}Fn{s}"))
                    .collect(),
            })
            .collect();
        result.uses_external = ('a'..='k').map(String::from).collect();
        result.used_by = (0..34)
            .map(|i| {
                let mut dependent = Dependent {
                    path: PathBuf::from(format!("/r/user{i:02}.ts")),
                    calls: (0..if i % 22 == 4 { MAX_ROWS + 3 } else { i % 3 + 1 })
                        .map(|c| Call {
                            caller: caller(None, &format!("user{i}Fn{c}")),
                            name: "libFn".to_string(),
                            line: 2 + u32::try_from(c).unwrap(),
                            link: Link::ByName,
                            in_test: false,
                        })
                        .collect(),
                    is_test: i >= 22,
                    import_lines: Vec::new(),
                    via: None,
                    same_package: false,
                    other_definers: i % 4,
                };
                tie(&mut dependent, links[i / 2 % 3]);
                dependent
            })
            .collect();
        result.skipped_large = vec![PathBuf::from("/r/big.ts")];
        result.exported_count = 37;
        result.unsearched = (0..12).map(|i| format!("unsearched{i:02}")).collect();
        answered(result, full)
    }

    /// The lines under `heading` in `out`.
    fn under<'a>(out: &'a str, heading: &str) -> Vec<&'a str> {
        out.split("\n\n")
            .find_map(|block| block.strip_prefix(heading)?.strip_prefix('\n'))
            .map_or(Vec::new(), |lines| lines.lines().collect())
    }

    /// What `out` shows of each kind the budget takes from, in the order the
    /// last line counts them: local paths, their symbols, external imports,
    /// rows of dependents and rows of test dependents.
    fn shown(out: &str) -> [Vec<&str>; 5] {
        let local = under(out, "## Uses (local)");
        let parts = local
            .iter()
            .map(|line| line.split_once(' ').unwrap_or((line, "")));
        let (paths, symbols): (Vec<&str>, Vec<&str>) = parts.unzip();
        [
            paths,
            symbols.into_iter().filter(|s| !s.is_empty()).collect(),
            under(out, "## Uses (external)"),
            under(out, "## Used by"),
            under(out, "## Used by (tests)"),
        ]
    }

    /// What the last line of `out` before its token count says is left out,
    /// in the order of [`shown`], or `None` when that line says nothing is.
    fn said_left_out(out: &str) -> Option<[usize; 5]> {
        let (body, _) = out.rsplit_once("\n\n").unwrap();
        let what = body.lines().last()?.strip_prefix("... truncated: ")?;
        let (what, _) = what.split_once(" left out (budget: ")?;
        let mut counts = [0; 5];
        for item in what.split(", ").flat_map(|part| part.split(" and ")) {
            let (count, noun) = item.split_once(' ').unwrap();
            let kind = match noun {
                "local import" | "local imports" => 0,
                "symbol list" | "symbol lists" => 1,
                "external import" | "external imports" => 2,
                "dependent row" | "dependent rows" => 3,
                "test row" | "test rows" => 4,
                _ => panic!("{noun:?} in {out}"),
            };
            counts[kind] = count.parse().unwrap();
        }
        Some(counts)
    }

    /// The dependents tied by `link` that `out` shows a row of, and those it
    /// counts as unlisted.
    fn listed_and_counted(out: &str, answer: &Answer, link: Link) -> (usize, usize) {
        let rows = [under(out, "## Used by"), under(out, "## Used by (tests)")].concat();
        let is_listed = |dependent: &&Dependent| {
            let file = format!("{}:", rel(&dependent.path, &answer.scope));
            rows.iter().any(|row| row.starts_with(&file))
        };
        let tied = answer.result.used_by.iter().filter(|d| d.link() == link);
        let counted = out.lines().find_map(|line| {
            let (count, how) = line.strip_prefix("... and ")?.split_once(" more ")?;
            let is_of_link = how.split(", ").next() == Some(unlisted(link));
            is_of_link.then(|| count.parse().unwrap())
        });
        (tied.filter(is_listed).count(), counted.unwrap_or(0))
    }

    /// The header counts every dependent, so an answer without this note
    /// read as complete.
    #[test]
    fn the_notes_on_what_was_not_searched_print_at_every_budget() {
        let answer = crowded(true);
        let fitted = printer(&answer);
        for budget in BUDGETS {
            let out = fitted(budget);
            assert!(
                out.contains("\n... truncated: the callers by name of 12 of 37 names left out. "),
                "{out}"
            );
            assert!(out.contains("was not searched: big.ts"), "{out}");
        }
    }

    #[test]
    fn a_skipped_file_leads_when_no_dependent_was_found() {
        let mut answer = crowded(true);
        answer.result.used_by.clear();
        for budget in BUDGETS {
            let out = printer(&answer)(budget);
            // The first block is the scope warning.
            let mut blocks = out.split("\n\n").skip(1);
            let head = blocks.next().unwrap();
            assert!(head.ends_with("0 dependents"), "{out}");
            let note = blocks.next().unwrap();
            assert!(note.ends_with("was not searched: big.ts"), "{out}");
            assert_eq!(out.matches("was not searched").count(), 1, "{out}");
        }
    }

    #[test]
    fn test_rows_are_left_out_one_by_one() {
        let answer = crowded(true);
        let fitted = printer(&answer);
        let all = shown(&fitted(u64::MAX))[4].len();
        let some = BUDGETS.map(|budget| shown(&fitted(budget))[4].len());
        let counts: std::collections::BTreeSet<usize> =
            some.filter(|&n| 0 < n && n < all).collect();
        assert!(counts.len() > all / 2, "of {all} rows: {counts:?}");
    }

    /// Of each kind of tie, a dependent is listed or counted, never both, and
    /// where no row shows the header alone counts them.
    #[test]
    fn a_dependent_is_listed_or_counted_once() {
        for answer in [crowded(false), crowded(true)] {
            let fitted = printer(&answer);
            for budget in BUDGETS.chain([u64::MAX]) {
                let out = fitted(budget);
                let rows = shown(&out)[3].len() + shown(&out)[4].len();
                for link in LINKS {
                    let (listed, counted) = listed_and_counted(&out, &answer, link);
                    let tied = answer.result.used_by.iter().filter(|d| d.link() == link);
                    let total = if rows == 0 { 0 } else { tied.count() };
                    assert_eq!(listed + counted, total, "{link:?} at {budget}: {out}");
                }
            }
        }
    }

    /// With its count lines a longer prefix can print shorter, as the last
    /// external import adds two bytes and ends a count of eighteen. The
    /// answer is the longest prefix that fits all the same, and the measure
    /// its search takes, without those lines, never shrinks.
    #[test]
    fn a_fitted_answer_is_the_longest_prefix_that_fits() {
        for answer in [crowded(false), crowded(true)] {
            let page = Page::new(&answer, None, 300);
            let steps = page.steps();
            let bare = |n: usize| page.text(&steps[..n], &[]).len();
            let cut = |n: usize| page.text(&steps[..n], &steps[n..]);
            let all = 1..=steps.len();
            assert!(all.clone().all(|n| bare(n - 1) <= bare(n)));
            assert!(
                all.clone().any(|n| cut(n).len() < cut(n - 1).len()),
                "the data no longer tests this"
            );
            // Budgets of three digits, as the last line prints its own.
            for budget in 100..1000 {
                let longest = (0..=steps.len()).rev().map(cut);
                let longest = longest.into_iter().find(|text| fits(text, budget));
                let want = longest.unwrap_or_else(|| cut(0));
                let got = print(&answer, None, budget);
                assert_eq!(
                    got,
                    want.replace("budget: 300", &format!("budget: {budget}"))
                );
            }
        }
    }

    /// At every budget the answer fits or is its floor, shows all a smaller
    /// budget showed, and its last line counts exactly what it lacks.
    #[test]
    fn a_fitted_answer_holds_its_budget_and_counts_what_it_lacks() {
        for answer in [crowded(false), crowded(true)] {
            let fitted = printer(&answer);
            let whole = fitted(u64::MAX);
            let floor = fitted(0);
            assert_eq!(said_left_out(&whole), None);
            assert!(fits(&whole, BUDGETS.end - 1));
            let before_budget = |out: &str| out.split(" (budget: ").next().map(str::to_owned);
            let mut before = shown(&floor).map(|lines| lines.len());
            assert_eq!(before, [0; 5], "{floor}");
            for budget in BUDGETS {
                let out = fitted(budget);
                let now = shown(&out);
                if fits(&whole, budget) {
                    assert_eq!(out, whole);
                } else {
                    assert!(
                        fits(&out, budget) || before_budget(&out) == before_budget(&floor),
                        "at {budget}: {out}"
                    );
                    let lacks: Vec<usize> = shown(&whole)
                        .iter()
                        .zip(&now)
                        .map(|(all, some)| all.len() - some.len())
                        .collect();
                    assert_eq!(said_left_out(&out).unwrap().to_vec(), lacks, "{out}");
                }
                for ((all, some), least) in shown(&whole).iter().zip(&now).zip(before) {
                    assert!(some.len() >= least, "at {budget}: {out}");
                    assert_eq!(all[..some.len()], some[..], "at {budget}");
                }
                before = now.map(|lines| lines.len());
            }
        }
    }

    /// The printer takes only the answer: its code names no read, nor the
    /// resolution of a path.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: the test reads the source it checks"
    )]
    fn the_printer_reads_nothing() {
        use crate::search::print::tests::{READS, identifiers};
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/deps/print.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let names = identifiers(&source[..source.find("#[cfg(test)]").unwrap()]);
        let reads: Vec<&str> = READS
            .into_iter()
            .chain(["canonical"])
            .filter(|r| names.contains(r))
            .collect();
        assert!(reads.is_empty(), "print.rs names {reads:?}");
    }
}
