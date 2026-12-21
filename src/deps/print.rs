//! Writes a deps [`Answer`] to its budget, and reads nothing.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use super::Answer;
use crate::format::{and_more, noun, rel, rel_unit};
use crate::scope::Fallback;
use tilth_core::search::callers::Caller;
use tilth_core::search::deps::{Dependent, DepsResult, Link, LocalDep, MAX_EXPORTED_SYMBOLS};

/// Dependents an import or the target's package confirms listed before the
/// rest are counted, unless the caller asks for the full list.
const MAX_DEPENDENTS: usize = 15;

/// Dependents found by name only listed before the rest are counted, unless
/// the caller asks for the full list or no import can name the target.
const MAX_BY_NAME: usize = 5;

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

/// Print `answer` as a compact, readable string.
///
/// Each "Used by" section lists the dependents an import or the target's
/// package confirms first, then those found by name only, and a row says
/// how it is tied to the target. `full` lists every dependent;
/// otherwise the first `MAX_DEPENDENTS` confirmed ones and the first
/// `MAX_BY_NAME` found by name are listed and the rest counted. Where no
/// import can name the target, every dependent found by name is listed:
/// nothing tells them from real ones.
///
/// Budget truncation priority (when `budget` tokens is too tight):
/// 1. Leave out the tests, then the "Used by" rows past the ones that fit,
///    then every "Used by" entry (keep header count)
/// 2. Truncate "Uses (external)" to count only
/// 3. Truncate "Uses (local)" symbol lists to file paths only
/// 4. Never truncate the header, nor the by-name note that explains its count
///
/// `fallback` comes first, as a warning about the call does. The budget
/// holds the whole response, `fallback` and the closing notes included.
/// Whenever dependents are left out, a line says how many, and the last
/// line before the closing notes says what the budget left out.
pub(crate) fn print(answer: &Answer, fallback: Option<&Fallback>, budget: Option<u64>) -> String {
    let Answer { result, scope, .. } = answer;
    let lead = fallback.map(ToString::to_string).unwrap_or_default();
    let budget = budget.map(|b| usize::try_from(b).unwrap_or(usize::MAX));
    let dep_count = result.used_by.len();
    let (confirmed, by_name): (Vec<&Dependent>, Vec<&Dependent>) = result
        .used_by
        .iter()
        .partition(|d| d.link() != Link::ByName);
    let by_name_cap = if result.importable {
        MAX_BY_NAME
    } else {
        usize::MAX
    };
    let cap = |deps: &[&Dependent], max: usize| {
        if answer.full {
            deps.len()
        } else {
            deps.len().min(max)
        }
    };
    let listed: Vec<&Dependent> = confirmed[..cap(&confirmed, MAX_DEPENDENTS)]
        .iter()
        .chain(&by_name[..cap(&by_name, by_name_cap)])
        .copied()
        .collect();
    let section = |is_test: bool| -> Vec<&Dependent> {
        listed
            .iter()
            .filter(|d| d.is_test == is_test)
            .copied()
            .collect()
    };
    let prod_deps = section(false);
    let test_deps = section(true);

    // ── Build sections (full fidelity first) ─────────────────────────────────

    // Header, with the note that explains its by-name count.
    let rel_target = rel(&result.target, scope);
    let mut header = format!(
        "# Deps: {} — {} local, {} external, {} {}",
        rel_target,
        result.uses_local.len(),
        result.uses_external.len(),
        dep_count,
        noun(dep_count, "dependent", "dependents"),
    );
    if !by_name.is_empty() {
        let _ = write!(header, ", {} of them by name only", by_name.len());
        header.push_str(
            "\n> By name: the call is of a name the target defines, but no import of the \
             target binds it or the name it is called through, so it may reach another \
             definition of the name.",
        );
    }

    let uses_local_section = format_uses_local(&result.uses_local, scope, true);
    let uses_external_section = format_uses_external(&result.uses_external);
    let used_by = format_used_by(&prod_deps, scope, "## Used by");
    let used_by_tests = format_used_by(&test_deps, scope, "## Used by (tests)");
    let unsearched = unsearched_note(result);

    // Full output
    let full_output = assemble(&[
        &header,
        &uses_local_section,
        &uses_external_section,
        &used_by.render(used_by.rows.len()),
        &used_by_tests.render(used_by_tests.rows.len()),
        &unlisted_dependents(&result.used_by, &listed),
        &unsearched,
    ]);

    // Kept under any budget: a skipped file may hold dependents nobody checked.
    let held = format!("a name from `{rel_target}`");
    let skipped = crate::search::skipped_files_note(&result.skipped_large, &held, scope)
        .map(|sentence| format!("\n\n> {sentence}"))
        .unwrap_or_default();

    let output = match budget {
        None => full_output,
        Some(b) => {
            // The lead and the closing notes count against the budget. The
            // token count the notes end in is at most the budget, so `b`
            // bounds its digits.
            let closing = skipped.len() + format!("\n\n[~{b} tokens]").len();
            let others = lead.len() + closing;
            if fits_with(&full_output, others, b) {
                full_output
            } else {
                // Apply truncation in priority order
                apply_budget_truncation(
                    &Sections {
                        header: &header,
                        uses_local: &uses_local_section,
                        local_paths: &format_uses_local(&result.uses_local, scope, false),
                        uses_external: &uses_external_section,
                        used_by: &used_by,
                        unlisted: &unlisted_dependents(&result.used_by, &prod_deps),
                        total_dependents: dep_count,
                        tests: test_deps.len(),
                        unsearched: &unsearched,
                    },
                    b,
                    others,
                )
            }
        }
    };
    let output = format!("{lead}{output}{skipped}");

    let token_est = crate::types::estimate_tokens(output.len() as u64);
    format!("{output}\n\n[~{token_est} tokens]")
}

/// The note that names what the call-site search left out, or nothing when
/// it searched every name. Importers are found whatever the cap.
fn unsearched_note(result: &DepsResult) -> String {
    /// Left-out names spelled out before the rest are counted.
    const NAMED: usize = 10;
    let left_out = &result.unsearched;
    if left_out.is_empty() {
        return String::new();
    }
    let mut named = left_out
        .iter()
        .take(NAMED)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(more) = and_more(left_out.len(), NAMED) {
        let _ = write!(named, " {more}");
    }
    format!(
        "> Callers searched for {MAX_EXPORTED_SYMBOLS} of {} names: first the ones other \
         files import by name, then the longest. Not searched: {named}.",
        result.exported_count
    )
}

/// The lines that count the dependents of `all` left out of `listed`, one
/// per kind of `Link` with any left out. Empty when all are listed.
fn unlisted_dependents(all: &[Dependent], listed: &[&Dependent]) -> String {
    LINKS
        .into_iter()
        .filter_map(|link| {
            let total = all.iter().filter(|d| d.link() == link).count();
            let shown = listed.iter().filter(|d| d.link() == link).count();
            and_more(total, shown).map(|more| format!("... {more} {}", unlisted(link)))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Format the "Uses (local)" section.
fn format_uses_local(deps: &[LocalDep], scope: &Path, with_symbols: bool) -> String {
    if deps.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Uses (local)");
    for dep in deps {
        let rel = rel_unit(&dep.unit, scope);
        if with_symbols && !dep.symbols.is_empty() {
            let _ = write!(out, "\n{:<30} {}", rel, dep.symbols.join(", "));
        } else {
            let _ = write!(out, "\n{rel}");
        }
    }
    out
}

/// Format the "Uses (external)" section.
fn format_uses_external(externals: &[String]) -> String {
    if externals.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Uses (external)");
    for ext in externals {
        let _ = write!(out, "\n{ext}");
    }
    out
}

/// A "Used by" section: its heading, then one row per line.
struct UsedBy {
    heading: &'static str,
    rows: Vec<String>,
}

impl UsedBy {
    /// The heading and the first `n` rows, or nothing for a section without
    /// rows.
    fn render(&self, n: usize) -> String {
        if self.rows.is_empty() {
            return String::new();
        }
        let mut out = self.heading.to_owned();
        for row in &self.rows[..n] {
            out.push('\n');
            out.push_str(row);
        }
        out
    }
}

/// Build a "Used by" section from a slice of dependents.
fn format_used_by(deps: &[&Dependent], scope: &Path, heading: &'static str) -> UsedBy {
    let mut out = Vec::new();
    for dep in deps {
        let file = rel(&dep.path, scope);
        // One row per caller and link, at its first line. Rows follow their
        // callers' first lines, then their own lines, then the order of `Link`.
        let mut by_caller: BTreeMap<(&Caller, Link), (u32, Vec<&str>)> = BTreeMap::new();
        for call in &dep.calls {
            let row = by_caller
                .entry((&call.caller, call.link))
                .or_insert((call.line, Vec::new()));
            row.0 = row.0.min(call.line);
            row.1.push(call.name.as_str());
        }
        let mut rows: Vec<(&Caller, u32, Link, Vec<&str>)> = by_caller
            .into_iter()
            .map(|((caller, link), (line, names))| (caller, line, link, names))
            .collect();
        let first_line = |caller: &Caller| {
            let lines = dep.calls.iter().filter(|call| call.caller == *caller);
            lines.map(|call| call.line).min()
        };
        // Callers that start on one line keep the order of their text.
        rows.sort_by_cached_key(|&(caller, line, link, _)| {
            (first_line(caller), caller.to_string(), line, link)
        });
        // A file whose imports of the target tie none of its calls.
        if !dep.calls.iter().any(|call| call.link == Link::Imports) {
            if let Some(line) = dep.import_lines.first() {
                let loc = format!("{file}:{line}");
                match &dep.via {
                    Some(via) => {
                        let via = rel(via, scope);
                        out.push(format!("{loc:<30} imports it through {via}"));
                    }
                    None => {
                        out.push(format!("{loc:<30} imports it"));
                    }
                }
            }
        }
        // A row says how it is tied where that differs from the row above.
        let mut marked = None;
        for (caller, line, link, names) in &rows {
            let loc = format!("{file}:{line}");
            let joined = names.join(", ");
            let mut row = format!("{loc:<30} {caller:<20} \u{2192} {joined}");
            if marked != Some(*link) {
                let _ = write!(row, " ({})", mark(*link));
                marked = Some(*link);
            }
            out.push(row);
        }
    }
    UsedBy { heading, rows: out }
}

/// The parts of a deps answer the budget levels choose among.
struct Sections<'a> {
    header: &'a str,
    uses_local: &'a str,
    /// "Uses (local)" without the symbols.
    local_paths: &'a str,
    uses_external: &'a str,
    /// The production dependents listed in full.
    used_by: &'a UsedBy,
    /// The lines that count the dependents `used_by` leaves out.
    unlisted: &'a str,
    /// Every dependent.
    total_dependents: usize,
    /// The test dependents listed in full.
    tests: usize,
    unsearched: &'a str,
}

/// Apply progressive budget truncation and reassemble the output.
///
/// `budget` is the response's, and `others` the bytes of it that other text
/// takes. Each level ends in the line that says what it left out.
fn apply_budget_truncation(sections: &Sections, budget: usize, others: usize) -> String {
    let Sections {
        header,
        uses_local,
        local_paths,
        uses_external,
        used_by,
        unlisted,
        total_dependents,
        tests,
        unsearched,
    } = *sections;
    let note = |what: &[String]| {
        crate::budget::left_out(
            &what.join(", "),
            budget as u64,
            "Pass a narrower scope or a larger budget.",
        )
    };
    let fitting = |parts: &[&str]| {
        let candidate = assemble(parts);
        fits_with(&candidate, others, budget).then_some(candidate)
    };
    let tests =
        (tests > 0).then(|| format!("{tests} test {}", noun(tests, "dependent", "dependents")));

    // Level 0: no tests
    let level_zero = tests.as_ref().and_then(|tests| {
        fitting(&[
            header,
            uses_local,
            uses_external,
            &used_by.render(used_by.rows.len()),
            unlisted,
            unsearched,
            &note(std::slice::from_ref(tests)),
        ])
    });
    if let Some(out) = level_zero {
        return out;
    }

    // Level 1: the first "Used by" rows that fit, at least one
    let first_rows = |n: usize| {
        let left = used_by.rows.len() - n;
        let mut section = used_by.render(n);
        let _ = write!(
            section,
            "\n... and {left} more {}",
            noun(left, "row", "rows")
        );
        let what: Vec<String> = tests
            .iter()
            .cloned()
            .chain([format!(
                "{left} {} of dependents",
                noun(left, "row", "rows")
            )])
            .collect();
        [section, note(&what)]
    };
    let level_one = |n: usize| {
        let [section, level] = first_rows(n);
        fitting(&[
            header,
            uses_local,
            uses_external,
            &section,
            unlisted,
            unsearched,
            &level,
        ])
    };
    let most = used_by.rows.len().saturating_sub(1);
    let shown = crate::budget::largest_fitting(most, |n| n == 0 || level_one(n).is_some());
    if let Some(out) = shown.filter(|&n| n > 0).and_then(level_one) {
        return out;
    }

    // Levels 2 to 4: no used-by entries, then external as count only, then
    // local as paths only (no symbols)
    let dependents = format!(
        "{total_dependents} {}",
        noun(total_dependents, "dependent", "dependents")
    );
    let external = "the external imports".to_string();
    let symbols = "the symbols of the local imports".to_string();
    let levels = [
        note(std::slice::from_ref(&dependents)),
        note(&[dependents.clone(), external.clone()]),
        note(&[dependents, external, symbols]),
    ];
    let candidates: [Vec<&str>; 3] = [
        vec![header, uses_local, uses_external, unsearched, &levels[0]],
        vec![header, uses_local, unsearched, &levels[1]],
        vec![header, local_paths, &levels[2]],
    ];
    if let Some(out) = candidates.iter().find_map(|parts| fitting(parts)) {
        return out;
    }

    // Level 5: header only. Below its size no budget holds; it still goes
    // out, so the caller learns what was asked for.
    let everything = ["everything but the header".to_string()];
    assemble(&[header, &note(&everything)])
}

/// Whether `text` and `others` bytes of other text fit in `budget` tokens.
fn fits_with(text: &str, others: usize, budget: usize) -> bool {
    crate::types::estimate_tokens((text.len() + others) as u64) <= budget as u64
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
    use crate::deps::{deps, Request};
    use std::path::PathBuf;
    use tilth_core::search::deps::Call;
    use tilth_core::search::scope::SymbolPath;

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
            vec![1]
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
                }],
                is_test: i >= 15,
                import_lines: vec![1],
                via: None,
                same_package: false,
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
            import_lines: vec![3],
            via: via.map(|v| PathBuf::from(format!("/r/{v}"))),
            same_package: false,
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
        let out = print(&answered(result, false), None, None);
        assert!(
            out.contains("\na.py:3                         imports it\n"),
            "{out}"
        );
        assert!(
            out.contains("\nb.py:3                         imports it through pkg/__init__.py"),
            "{out}"
        );
        assert!(
            out.contains("> Callers searched for 25 of 27 names: first the ones other files import by name, then the longest. Not searched: get_dependant, x_y."),
            "{out}"
        );
        assert!(!out.contains("barrel file detected"), "{out}");
    }

    /// #526: a file whose import of the target accounts for none of its
    /// calls keeps its `imports it` line, and its calls are by name.
    #[test]
    fn an_importer_whose_calls_are_all_by_name_keeps_its_import_line() {
        let mut result = twenty_dependents();
        result.used_by.truncate(1);
        let importer = &mut result.used_by[0];
        importer.import_lines = vec![1];
        importer.calls[0].link = Link::ByName;
        let out = print(&answered(result, false), None, None);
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
        };
        result.used_by[0].calls = vec![
            call("late", "libFn", 9, Link::ByName),
            call("main", "open", 7, Link::ByName),
            call("main", "libFn", 3, Link::Imports),
            call("next", "close", 5, Link::ByName),
        ];
        let out = print(&answered(result, false), None, None);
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
        };
        result.used_by[0].calls = vec![call("new", Link::ByName), call("libFn", Link::Imports)];
        let answer = answered(result, false);
        let first = print(&answer, None, None);
        assert!(
            first.contains(
                "user00.ts:4                    build                \u{2192} libFn (imports it)\n\
                 user00.ts:4                    build                \u{2192} new (by name)"
            ),
            "{first}"
        );
        for _ in 0..50 {
            assert_eq!(print(&answer, None, None), first);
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
        };
        result.used_by[0].calls = vec![
            call(caller(None, "alpha"), 4),
            call(caller(Some("Zed"), "run"), 4),
        ];
        let out = print(&answered(result, false), None, None);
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
        let out = print(&answered(result, false), None, None);
        assert!(
            out.contains("20 dependents, 12 of them by name only"),
            "{out}"
        );
        assert!(out.contains("> By name:"), "{out}");
        let all_imported = print(&answered(twenty_dependents(), false), None, None);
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
            ("main.rs", "mod foo;\nmod bar;\n\nfn main() {\n    foo::run_engine();\n    let w = foo::Widget::new();\n    w.render();\n}\n"),
            ("foo.rs", "pub struct Widget;\n\nimpl Widget {\n    pub fn new() -> Self { Widget }\n    pub fn render(&self) {}\n}\n\npub fn run_engine() {}\n"),
            ("bar.rs", "use crate::foo::Widget;\nuse super::foo;\n\npub fn build() -> Widget { foo::run_engine(); Widget::new() }\npub fn rebuild() { foo::run_engine(); }\n"),
            // Sorts first by path, so only the rule puts it last.
            ("a_unrelated.rs", "pub struct Other;\nimpl Other { pub fn new() -> Self { Other } pub fn render(&self) {} }\npub fn go() { let o = Other::new(); o.render(); }\n"),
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
                 src/main.rs:5                  main                 \u{2192} new, run_engine (imports it)\n\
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
        let out = print(&answered(mostly_by_name(), false), None, None);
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

        let full = print(&answered(mostly_by_name(), true), None, None);
        assert_eq!(listed(&full), 10, "{full}");
        assert!(!full.contains("more by name only"), "{full}");
    }

    /// The note explains the header's count of dependents found by name
    /// only: an importer's calls marked by name add no count, and no note.
    #[test]
    fn the_by_name_note_shows_only_under_a_by_name_count() {
        let mut result = twenty_dependents();
        result.used_by.truncate(2);
        result.used_by[0].calls[0].link = Link::ByName;
        let has_note = |answer: &Answer| print(answer, None, None).contains("\n> By name:");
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
        for budget in [None, Some(60), Some(40), Some(1)] {
            let out = print(&answer, None, budget);
            assert!(
                out.starts_with(
                    "# Deps: lib.ts — 0 local, 0 external, 10 dependents, 8 of them by name only\n\
                     > By name: "
                ),
                "{budget:?}: {out}"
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
        let out = print(&answer, None, None);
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
        let out = print(&answer, None, None);
        assert!(out.contains("\n... and 5 more in its package"), "{out}");
        assert!(!out.contains("importing it"), "{out}");
    }

    /// Where no import can name the target (a Go or Java file, a C source
    /// file), every dependent not in its package is found by name, and a
    /// cap would hide real ones with nothing to tell them apart.
    #[test]
    fn dependents_by_name_are_all_listed_when_no_import_can_name_the_target() {
        let mut result = mostly_by_name();
        result.importable = false;
        let out = print(&answered(result, false), None, None);
        assert_eq!(listed(&out), 10, "{out}");
        assert!(!out.contains("more by name only"), "{out}");
        assert!(
            out.contains("10 dependents, 8 of them by name only"),
            "{out}"
        );
    }

    fn listed(out: &str) -> usize {
        out.lines().filter(|l| l.starts_with("user")).count()
    }

    #[test]
    fn default_lists_fifteen_and_counts_the_rest() {
        let out = print(&answered(twenty_dependents(), false), None, None);
        assert!(out.contains("20 dependents"), "{out}");
        assert_eq!(listed(&out), 15, "{out}");
        assert!(out.contains("... and 5 more importing it"), "{out}");
    }

    /// `--full` used to change nothing: the cap sat in the analysis.
    #[test]
    fn full_lists_every_dependent() {
        let out = print(&answered(twenty_dependents(), true), None, None);
        assert_eq!(listed(&out), 20, "{out}");
        assert!(out.contains("## Used by (tests)"), "{out}");
        assert!(!out.contains("more importing it"), "{out}");
    }

    /// Under a budget the tests section went first with nothing said, and
    /// the next level counted the dependents it showed as the ones it hid.
    /// Then every row went at once where the first ones fit (#422).
    #[test]
    fn a_budget_cut_says_how_many_dependents_are_not_listed() {
        let answer = answered(twenty_dependents(), true);
        let full = print(&answer, None, None);
        let full_tokens = crate::types::estimate_tokens(full.len() as u64);

        let no_tests = print(&answer, None, Some(full_tokens - 20));
        assert_eq!(listed(&no_tests), 15, "{no_tests}");
        assert!(
            no_tests.contains("... and 5 more importing it"),
            "{no_tests}"
        );

        let some = print(&answer, None, Some(full_tokens / 2));
        assert!((1..15).contains(&listed(&some)), "{some}");
        let left = 15 - listed(&some);
        assert!(
            some.contains(&format!("\n... and {left} more rows\n"))
                && some.contains(&format!("truncated: 5 test dependents, {left} rows of")),
            "{some}"
        );

        // The budget holds the note and the closing token count too.
        let none = print(&answer, None, Some(60));
        assert_eq!(listed(&none), 0, "{none}");
        assert!(none.contains("truncated: 20 dependents left out"), "{none}");
        assert!(crate::budget::fits(&none, 60), "{none}");
    }

    /// The paths-only level took the first word of each "Uses (local)" line,
    /// so a path with a space was cut at it.
    #[test]
    fn the_paths_only_level_prints_a_local_path_with_a_space_whole() {
        let mut result = twenty_dependents();
        result.uses_local = vec![LocalDep {
            unit: tilth_core::Unit::File(PathBuf::from("/r/lib/my helpers.ts")),
            symbols: (0..8).map(|i| format!("formatCustomerName{i}")).collect(),
        }];
        let answer = answered(result, false);
        let paths_only: Vec<String> = (1..200)
            .map(|budget| print(&answer, None, Some(budget)))
            .filter(|out| out.contains("the symbols of the local imports left out"))
            .collect();
        assert_ne!(paths_only.len(), 0);
        for out in paths_only {
            assert!(
                out.contains("## Uses (local)\nlib/my helpers.ts\n"),
                "{out}"
            );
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
        use crate::search::print::tests::{identifiers, READS};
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
