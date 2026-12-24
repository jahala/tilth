//! Structural call-site detection: every place a target symbol is called,
//! found with one parallel walk, a bloom and byte pre-filter, and a
//! tree-sitter pass over the files that survive.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use streaming_iterator::StreamingIterator;

use crate::error::TilthError;
use crate::lang::treesitter::{compiled_query, FUNCTION_KINDS};
use crate::lang::{detect_file_type, detect_file_type_with_content, outline_language};
use crate::parsed::Parsed;
use crate::search::scope::Caller;
use crate::search::walk::Walk;
use crate::types::FileType;

/// A single caller match — a call site of a target symbol.
#[derive(Debug)]
#[non_exhaustive]
pub struct CallerMatch {
    /// The file the call is in.
    pub path: PathBuf,
    /// The 1-based line of the called name.
    pub line: u32,
    /// Where the call sits.
    pub caller: Caller,
    /// The line of the call, trimmed.
    pub call_text: String,
    /// The last name the call is written through: `Engine` in
    /// `Engine::run()`, `e` in `e.run()`, `self` in `self.run()`. `None` for
    /// a bare call and for one through an expression (`make().run()`).
    pub qualifier: Option<String>,
    /// The first name the call is written with: `json` in
    /// `json.API.Marshal()`, the called name in a bare call. `None` when an
    /// expression starts it (`make().run()`).
    pub head: Option<String>,
    /// Line range of the calling function (for expand).
    pub caller_range: Option<(u32, u32)>,
    /// Code may call the caller in turn: it is a function or a type, or a
    /// variable that holds the function this call is in. False at the top
    /// level and for a variable whose value makes the call.
    pub caller_is_callable: bool,
    /// The call sits in test code inside a file that need not be a test
    /// file: a Rust `#[test]` function or `#[cfg(test)]` module. Whether the
    /// file is a test file is `is_test_file`'s answer.
    pub in_test: bool,
    /// File content, already read during `find_callers_batch` — avoids re-reading during expand.
    /// Shared across all call sites in the same file via reference counting.
    pub content: Arc<String>,
}

impl CallerMatch {
    /// The owner the call's own syntax names for the definition it calls:
    /// its `qualifier`, or, when that is `self`, `Self`, `this` or `cls`, the
    /// last segment of the owner of its `caller`.
    #[must_use]
    pub fn named_owner(&self) -> Option<&str> {
        super::scope::named_owner(self.qualifier.as_deref(), &self.caller)
    }
}

/// What a caller walk returns.
#[derive(Debug)]
#[non_exhaustive]
pub struct CallerWalk<T> {
    /// What `per_file` made of each file with a call site, in path order.
    pub per_file: Vec<T>,
    /// The code files skipped for size although they name a target, sorted.
    pub skipped_large: Vec<PathBuf>,
    /// The targets the walk found their limit of call sites for (see
    /// [`find_callers_batch`]). It stopped looking for them there, so counts
    /// of their sites drawn from `per_file` are lower bounds. Always empty
    /// without limits.
    pub retired: HashSet<String>,
}

/// Find every call site of any symbol in `targets` in the files `walk`
/// visits, in one parallel walk that runs to the end unless `limits` is
/// set.
///
/// `per_file` receives one file's call sites as (`target_name`, match)
/// pairs in line order, and reduces them to what the caller keeps. It runs
/// once per file that holds at least one call site. Its results come back
/// sorted by file path, so the output does not depend on thread timing. A
/// caller that needs exact totals counts inside `per_file` and keeps only
/// the sites it will show; that is what bounds memory on a large tree.
/// Code files too large to parse are left out; the ones whose text holds a
/// target are listed in `skipped_large`, so a caller can say so.
///
/// `limits` is for callers that must stay fast on any tree and can say a
/// count is a lower bound. It maps a target to the number of call sites
/// after which the walk retires it: it stops looking for that target and
/// goes on for the others, so a busy name does not use up a quiet name's
/// allowance. A target without a limit is never retired. The walk ends
/// once every target is retired, and `retired` names them. Which files the
/// walk reached for a retired target depends on thread timing.
#[expect(
    clippy::implicit_hasher,
    reason = "by design: the std hasher is part of the signature dependents pin; a generic one would change it for every caller"
)]
pub fn find_callers_batch<T, F>(
    targets: &HashSet<String>,
    walk: Walk<'_>,
    bloom: &crate::index::bloom::BloomFilterCache,
    limits: Option<&HashMap<String, usize>>,
    per_file: F,
) -> Result<CallerWalk<T>, TilthError>
where
    T: Send,
    F: Fn(Vec<(String, CallerMatch)>) -> T + Sync,
{
    let none = HashSet::new();
    walk_callers(targets, &none, walk, bloom, limits, |sites, _| {
        per_file(sites)
    })
}

/// [`find_callers_batch`] that also reports, from the same parse, the types
/// that define each of `owner_names` (each a subset of `targets`): `per_file`
/// receives a file's call sites and its (name, owner) pairs, the owners a
/// caller label would name for an owned definition with a body. A plain
/// function adds no owner, and neither does a property, or a member declared
/// without a body (a trait or interface method): a call through it runs an
/// implementor's body, whose type is counted. `per_file` runs for each file
/// with a call site or an owned definition.
///
/// A call site names a method without its type (`x.run()`), so a name that
/// several types define cannot be traced to one of them by name alone; one
/// walk tells both where the name is called and how many types define it.
#[expect(
    clippy::implicit_hasher,
    reason = "by design: the std hasher is part of the signature, as in find_callers_batch"
)]
pub fn find_callers_and_owners<T, F>(
    targets: &HashSet<String>,
    owner_names: &HashSet<String>,
    walk: Walk<'_>,
    bloom: &crate::index::bloom::BloomFilterCache,
    per_file: F,
) -> Result<CallerWalk<T>, TilthError>
where
    T: Send,
    F: Fn(Vec<(String, CallerMatch)>, Vec<(String, String)>) -> T + Sync,
{
    walk_callers(targets, owner_names, walk, bloom, None, per_file)
}

/// The call sites a walk has found of each target, against its limits.
struct Tally<'a> {
    found: HashMap<&'a str, AtomicUsize>,
    limits: Option<&'a HashMap<String, usize>>,
}

impl<'a> Tally<'a> {
    fn new(targets: &'a HashSet<String>, limits: Option<&'a HashMap<String, usize>>) -> Self {
        let found = targets
            .iter()
            .map(|t| (t.as_str(), AtomicUsize::new(0)))
            .collect();
        Self { found, limits }
    }

    fn add(&self, target: &str) {
        if let Some(n) = self.found.get(target) {
            n.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The walk has found `target`'s limit of call sites.
    fn is_retired(&self, target: &str) -> bool {
        let Some(&limit) = self.limits.and_then(|l| l.get(target)) else {
            return false;
        };
        self.found
            .get(target)
            .is_some_and(|n| n.load(Ordering::Relaxed) >= limit)
    }

    /// The targets still looked for. Until one is retired that is all of
    /// them, borrowed, so a walk without limits copies nothing.
    fn live<'t>(&self, targets: &'t HashSet<String>) -> Cow<'t, HashSet<String>> {
        if targets.iter().any(|t| self.is_retired(t)) {
            Cow::Owned(
                targets
                    .iter()
                    .filter(|t| !self.is_retired(t))
                    .cloned()
                    .collect(),
            )
        } else {
            Cow::Borrowed(targets)
        }
    }
}

fn walk_callers<T, F>(
    targets: &HashSet<String>,
    owner_names: &HashSet<String>,
    walk: Walk<'_>,
    bloom: &crate::index::bloom::BloomFilterCache,
    limits: Option<&HashMap<String, usize>>,
    per_file: F,
) -> Result<CallerWalk<T>, TilthError>
where
    T: Send,
    F: Fn(Vec<(String, CallerMatch)>, Vec<(String, String)>) -> T + Sync,
{
    let tally = Tally::new(targets, limits);
    let live = || tally.live(targets);
    let (per_file, skipped_large) = walk_naming(live, walk, bloom, |path, parsed, live| {
        let sites = call_sites(path, live, parsed);
        let owners = owners_in_file(parsed, owner_names);
        for (target, _) in &sites {
            tally.add(target);
        }
        (!sites.is_empty() || !owners.is_empty()).then(|| per_file(sites, owners))
    })?;
    let retired = targets
        .iter()
        .filter(|t| tally.is_retired(t))
        .cloned()
        .collect();
    Ok(CallerWalk {
        per_file,
        skipped_large,
        retired,
    })
}

/// What `per_file` gives of each code file `walk` visits whose text holds one
/// of the words `live` gives at that time, in path order, and the files that
/// hold one and are over `MAX_FILE_SIZE`, sorted. A file is parsed once. The
/// walk ends when no word is live.
pub(super) fn walk_naming<'w, T, F>(
    live: impl Fn() -> Cow<'w, HashSet<String>> + Sync,
    walk: Walk<'_>,
    bloom: &crate::index::bloom::BloomFilterCache,
    per_file: F,
) -> Result<(Vec<T>, Vec<PathBuf>), TilthError>
where
    T: Send,
    F: Fn(&Path, &Parsed, &HashSet<String>) -> Option<T> + Sync,
{
    let found: Mutex<Vec<(PathBuf, T)>> = Mutex::new(Vec::new());
    let skipped_large: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    let walker = super::walk::walker(walk)?;

    walker.run(|| {
        let found = &found;
        let skipped_large = &skipped_large;
        let live = &live;
        let per_file = &per_file;

        Box::new(move |entry| {
            let live = live();
            if live.is_empty() {
                return ignore::WalkState::Quit;
            }

            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };

            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return ignore::WalkState::Continue;
            }

            let path = entry.path();

            let words: Vec<&str> = live.iter().map(String::as_str).collect();
            if oversized_code_holding(path, &words) {
                skipped_large
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(path.to_path_buf());
                return ignore::WalkState::Continue;
            }

            // Read + size-gate + bloom prefilter in one shared step.
            let Some((content, _mtime)) = super::bloom_walk::read_with_bloom_check(
                path,
                live.iter(),
                bloom,
                crate::source::MAX_FILE_SIZE,
            ) else {
                return ignore::WalkState::Continue;
            };

            // Fast byte check via memchr::memmem (SIMD) — cheap second pass that
            // eliminates bloom false positives before tree-sitter parses.
            if !live
                .iter()
                .any(|t| memchr::memmem::find(content.as_bytes(), t.as_bytes()).is_some())
            {
                return ignore::WalkState::Continue;
            }

            // Only process files with tree-sitter grammars
            let file_type = detect_file_type_with_content(path, &content);
            let FileType::Code(lang) = file_type else {
                return ignore::WalkState::Continue;
            };

            let Some(parsed) = Parsed::new(content, lang) else {
                return ignore::WalkState::Continue;
            };

            if let Some(kept) = per_file(path, &parsed, &live) {
                found
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((path.to_path_buf(), kept));
            }

            ignore::WalkState::Continue
        })
    });

    let mut found = found
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    found.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut skipped_large = skipped_large
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    skipped_large.sort();
    let per_file = found.into_iter().map(|(_, kept)| kept).collect();
    Ok((per_file, skipped_large))
}

/// The (name, owner) pair of each owned function or type of one of `names`
/// that has a body in a parsed file.
fn owners_in_file(parsed: &Parsed, names: &HashSet<String>) -> Vec<(String, String)> {
    let mut owners = Vec::new();
    let text = parsed.text().as_bytes();
    if !names
        .iter()
        .any(|n| memchr::memmem::find(text, n.as_bytes()).is_some())
    {
        return owners;
    }
    let (lang, lines) = (parsed.lang(), parsed.text().lines().collect::<Vec<_>>());
    let lines = lines.as_slice();
    let mut cursor = parsed.root().walk();
    loop {
        let node = cursor.node();
        if let Some(definition) = super::scope::definition(node, lines, lang) {
            if names.contains(&definition.name)
                && !definition.is_bodiless()
                && !definition.thing().is_binding()
            {
                if let Some(owner) = super::scope::definition_owner(node, lines, lang) {
                    owners.push((definition.name, owner));
                }
            }
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        let mut done = true;
        while cursor.goto_parent() {
            if cursor.goto_next_sibling() {
                done = false;
                break;
            }
        }
        if done {
            return owners;
        }
    }
}

/// Is `path` a code file the walk would parse, over the size cap, whose text
/// mentions one of `words` as a whole identifier? `renew` is no call of
/// `new`. The check streams the file, so any size costs a few chunks.
#[must_use]
pub fn oversized_code_holding(path: &Path, words: &[&str]) -> bool {
    let too_big = std::fs::metadata(path).is_ok_and(|m| m.len() > crate::source::MAX_FILE_SIZE);
    if !too_big {
        return false;
    }
    let FileType::Code(lang) = detect_file_type(path) else {
        return false;
    };
    outline_language(lang).is_some() && crate::source::file_mentions(path, words)
}

/// The call sites of each of `targets` in `parsed`, the file at `path`, each
/// with the name it calls, in line order.
pub(super) fn call_sites(
    path: &Path,
    targets: &HashSet<String>,
    parsed: &Parsed,
) -> Vec<(String, CallerMatch)> {
    let (content, lang) = (parsed.text(), parsed.lang());
    let content_bytes = content.as_bytes();
    let lines: Vec<&str> = content.lines().collect();

    // Get the query string for this language
    let Some(query_str) = super::callee_query::callee_query_str(lang) else {
        return Vec::new();
    };

    // One Arc per file — all call sites share the same allocation.
    let shared_content: Arc<String> = Arc::new(content.to_string());

    let callee_filter = crate::lang::table::spec(lang).callee_filter;
    // Test code in a file that is not a test file.
    let in_source = crate::lang::table::spec(lang).tests.in_source.as_ref();

    let Some(query) =
        outline_language(lang).and_then(|grammar| compiled_query(&grammar, query_str))
    else {
        return Vec::new();
    };
    let Some(callee_idx) = query.capture_index_for_name("callee") else {
        return Vec::new();
    };

    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(query, parsed.root(), content_bytes);
    let mut callers = Vec::new();

    while let Some(m) = matches.next() {
        for cap in m.captures() {
            if cap.index != callee_idx {
                continue;
            }

            // Check if the captured text matches any of our target symbols
            let Ok(text) = cap.node.utf8_text(content_bytes) else {
                continue;
            };

            if !targets.contains(text) {
                continue;
            }

            // Some patterns match more than a call (see `callee_filter`).
            if callee_filter.is_some_and(|keep| !keep(&cap.node, content_bytes)) {
                continue;
            }

            let matched_target = text.to_string();

            // Found a call site! Now walk up to find the calling function
            let line = cap.node.start_position().row as u32 + 1;

            // Get the call text (the whole call expression, not just the
            // callee). When the parent spans lines no single line is the
            // call, so show the callee's own line instead of the bare name.
            // Applies to every language; a macro's token tree makes it the
            // common case for Rust.
            let call_node = cap.node.parent().unwrap_or(cap.node);
            let same_line = call_node.start_position().row == call_node.end_position().row;
            let row = if same_line {
                call_node.start_position().row
            } else {
                cap.node.start_position().row
            };
            let call_text: String = lines
                .get(row)
                .map_or_else(|| matched_target.clone(), |l| l.trim().to_string());

            // Walk up the tree to find the enclosing function
            let (caller, caller_range, caller_is_callable) =
                find_enclosing_function(cap.node, &lines, lang);

            callers.push((
                matched_target,
                CallerMatch {
                    path: path.to_path_buf(),
                    line,
                    caller,
                    call_text,
                    qualifier: super::scope::call_qualifier(cap.node, content),
                    head: super::scope::call_head(cap.node, content),
                    caller_range,
                    caller_is_callable,
                    in_test: in_source.is_some_and(|tests| (tests.holds)(&cap.node, content_bytes)),
                    content: Arc::clone(&shared_content),
                },
            ));
        }
    }

    // Stable, so two calls on one line keep the query's order.
    callers.sort_by_key(|(_, m)| m.line);
    callers
}

/// Walk up the AST from a node to the definition it sits in. Returns the
/// caller, the definition's line range and whether code may call it (see
/// [`CallerMatch::caller_is_callable`]).
fn find_enclosing_function(
    node: tree_sitter::Node,
    lines: &[&str],
    lang: crate::types::Lang,
) -> (Caller, Option<(u32, u32)>, bool) {
    match super::scope::walk_to_enclosing_definition(node, lines, lang) {
        Some((definition, thing, path)) => {
            let range = (
                definition.start_position().row as u32 + 1,
                definition.end_position().row as u32 + 1,
            );
            let holds_function = || {
                std::iter::successors(node.parent(), tree_sitter::Node::parent)
                    .take_while(|around| *around != definition)
                    .any(|around| FUNCTION_KINDS.contains(&around.kind()))
            };
            let is_callable = !thing.is_binding() || holds_function();
            (Caller::Definition(path), Some(range), is_callable)
        }
        None => (Caller::TopLevel, None, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical;
    use crate::search::scope::SymbolPath;
    use crate::search::walk::WalkConfig;
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    fn path(owner: Option<&str>, name: &str) -> SymbolPath {
        SymbolPath {
            owner: owner.map(str::to_string),
            name: name.to_string(),
        }
    }

    /// A call site's caller is data: the definition around it, its owner
    /// and its name apart, or the top level when no definition holds it.
    #[test]
    fn a_call_sites_caller_holds_its_owner_and_name_apart_or_is_the_top_level() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("m.py"),
            "class Service:\n    def run(self):\n        helper()\n\n\
             def main():\n    helper()\n\nhelper()\n",
        )
        .unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = std::iter::once("helper".to_string()).collect();
        let found = find_callers_batch(
            &targets,
            Walk::new(dir.path(), WalkConfig::default()),
            &bloom,
            None,
            |sites| {
                sites
                    .into_iter()
                    .map(|(_, m)| (m.line, m.caller))
                    .collect::<Vec<_>>()
            },
        )
        .unwrap();
        let callers: Vec<(u32, Caller)> = found.per_file.into_iter().flatten().collect();
        assert_eq!(
            callers,
            [
                (3, Caller::Definition(path(Some("Service"), "run"))),
                (6, Caller::Definition(path(None, "main"))),
                (8, Caller::TopLevel),
            ]
        );
    }

    /// A caller prints as the label it stood for as text, and pads like one.
    #[test]
    fn a_caller_prints_as_owner_dot_name_or_top_level_and_pads_like_a_string() {
        let printed = [
            Caller::Definition(path(Some("Engine"), "run")),
            Caller::Definition(path(None, "run")),
            Caller::TopLevel,
        ]
        .map(|c| format!("{c}|{c:<12}|{c:.3}"));
        assert_eq!(
            printed,
            [
                "Engine.run|Engine.run  |Eng",
                "run|run         |run",
                "<top-level>|<top-level> |<to",
            ]
        );
    }

    /// Each name maps to the types whose definitions of it a caller label
    /// would name. A plain function of the same name adds no type, and
    /// neither does a trait method declared without a body.
    #[test]
    fn the_caller_walk_lists_the_types_that_define_a_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("m.rs"),
            "struct A;\nstruct B;\nimpl A { fn new() -> A { A } }\n\
             impl B { fn new() -> B { B } fn only() {} }\nfn new() {}\nfn free() {}\n\
             trait Run { fn only(&self); }\n",
        )
        .unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let names: HashSet<String> = ["new", "only", "free"].map(String::from).into();
        let walk = find_callers_and_owners(
            &names,
            &names,
            Walk::new(dir.path(), WalkConfig::default()),
            &bloom,
            |_, o| o,
        )
        .unwrap();
        let mut owners: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (name, owner) in walk.per_file.into_iter().flatten() {
            owners.entry(name).or_default().insert(owner);
        }
        let of = |n: &str| owners.get(n).map(|o| o.iter().cloned().collect::<Vec<_>>());
        assert_eq!(of("new"), Some(vec!["A".to_string(), "B".to_string()]));
        assert_eq!(of("only"), Some(vec!["B".to_string()]));
        assert_eq!(of("free"), None);
    }

    /// The bloom pre-filter must never hide a file that holds a call site. A
    /// quote inside a triple-quoted string, or an apostrophe in a `#` comment,
    /// once made the scanner read the rest of the file as a string, so the
    /// names after it never reached the filter and their call sites vanished.
    #[test]
    fn call_sites_after_a_triple_quoted_string_or_hash_comment_are_found() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.py"), "def helper_after():\n    pass\n").unwrap();
        std::fs::write(
            dir.path().join("uses_docstring.py"),
            "FIXTURE = \"\"\"\n{\"prompt\": \"count ripgrep's lines\"}\n\"\"\"\n\n\
             def docstring_caller():\n    helper_after()\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("uses_comment.py"),
            "# don't call this twice\ndef comment_caller():\n    helper_after()\n",
        )
        .unwrap();

        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = std::iter::once("helper_after".to_string()).collect();
        let found = find_callers_batch(
            &targets,
            Walk::new(dir.path(), WalkConfig::default()),
            &bloom,
            None,
            |sites| {
                sites
                    .into_iter()
                    .map(|(_, m)| m.caller.to_string())
                    .collect::<Vec<_>>()
            },
        )
        .unwrap();
        let callers: Vec<&str> = found
            .per_file
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();
        assert_eq!(callers, ["comment_caller", "docstring_caller"]);
    }

    /// A literal the pre-filter misread once hid every name after it, so
    /// the call after it was never parsed and the search found no call site
    /// (#467). Each case holds the callee in one file and, in another, one
    /// call after a literal that holds a quote or an apostrophe.
    #[test]
    fn a_call_after_a_raw_string_a_heredoc_or_a_quote_in_text_is_found() {
        let cases = [
            (
                "rs",
                "pub fn fzz() {}\n",
                "fn main() {\n    let s = r#\"a \" b\"#;\n    fzz();\n}\n",
            ),
            (
                "sh",
                "fzz() {\n  echo hi\n}\n",
                "cat <<EOF\ndon't\nEOF\nfzz\n",
            ),
            ("rb", "def fzz\nend\n", "s = <<~EOS\n  don't\nEOS\nfzz()\n"),
            (
                "php",
                "<?php\nfunction fzz() {}\n",
                "<?php\n$s = <<<EOT\ndon't\nEOT;\nfzz();\n",
            ),
            ("swift", "func fzz() {}\n", "let s = #\"a \" b\"#\nfzz()\n"),
            ("rb", "def fzz\nend\n", "c = ?'\nfzz()\n"),
            (
                "ex",
                "defmodule D do\n  def fzz, do: 1\nend\n",
                "c = ?'\nD.fzz()\n",
            ),
            ("rb", "def fzz\nend\n", "puts %w(don't)\nfzz()\n"),
            (
                "jsx",
                "export function fzz() {}\n",
                "const A = () => <p>don't</p>;\nfzz();\n",
            ),
        ];
        let found: Vec<(&str, Vec<u32>)> = cases
            .iter()
            .map(|&(ext, definition, call)| {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join(format!("def.{ext}")), definition).unwrap();
                std::fs::write(dir.path().join(format!("use.{ext}")), call).unwrap();
                let bloom = crate::index::bloom::BloomFilterCache::new();
                let targets: HashSet<String> = std::iter::once("fzz".to_string()).collect();
                let walk = find_callers_batch(
                    &targets,
                    Walk::new(dir.path(), WalkConfig::default()),
                    &bloom,
                    None,
                    |sites| {
                        sites
                            .into_iter()
                            .map(|(_, m)| (m.path.ends_with(format!("use.{ext}")), m.line))
                            .collect::<Vec<_>>()
                    },
                )
                .unwrap();
                let lines = walk
                    .per_file
                    .into_iter()
                    .flatten()
                    .map(|(in_use, line)| if in_use { line } else { 0 })
                    .collect();
                (call, lines)
            })
            .collect();
        let want: Vec<(&str, Vec<u32>)> = cases
            .iter()
            .map(|&(_, _, call)| {
                let line = call.lines().position(|line| line.contains("fzz")).unwrap() + 1;
                (call, vec![u32::try_from(line).unwrap()])
            })
            .collect();
        assert_eq!(found, want);
    }

    /// A name is spelled the way its language spells it: with a non-ASCII
    /// letter, a `$`, a shell function's `-`, or Ruby's and Elixir's
    /// trailing `?` and `!`. The bloom pre-filter once read only ASCII
    /// letters, digits and `_`, so it never held such a name and every file
    /// was skipped before it was parsed (#375).
    #[test]
    fn call_sites_of_names_beyond_ascii_letters_digits_and_underscore_are_found() {
        let ruby = "class Order\n  def persist!\n    self.ok?\n  end\n\n  \
                    def ok?\n    self.count!=0\n  end\nend\n\norder.persist!\n";
        let elixir = "defmodule Shop do\n  def show(id) do\n    Repo.get!(id)\n    \
                      valid?(id)\n  end\nend\n";
        for (file, source, target, want) in [
            ("order.rb", ruby, "persist!", &[(11, "<top-level>")][..]),
            ("order.rb", ruby, "ok?", &[(3, "Order.persist!")]),
            ("order.rb", ruby, "count", &[(7, "Order.ok?")]),
            ("shop.ex", elixir, "get!", &[(3, "Shop.show")]),
            ("shop.ex", elixir, "valid?", &[(4, "Shop.show")]),
            (
                "uni.py",
                "def größe():\n    return 1\n\ndef main():\n    return größe()\n",
                "größe",
                &[(5, "main")],
            ),
            (
                "uni.rs",
                "fn größe() -> u32 { 1 }\nfn main() { größe(); }\n",
                "größe",
                &[(2, "main")],
            ),
            (
                "http.js",
                "function $http() {}\nfunction main() { return $http(); }\n",
                "$http",
                &[(2, "main")],
            ),
            (
                "http.ts",
                "function $http(): void {}\nfunction main() { $http(); }\n",
                "$http",
                &[(2, "main")],
            ),
            (
                "A.scala",
                "object A {\n  def run$(): Int = 1\n  def main(): Int = run$()\n}\n",
                "run$",
                &[(3, "A.main")],
            ),
            (
                "A.java",
                "class A {\n  void run$() {}\n  void main() { run$(); }\n}\n",
                "run$",
                &[(3, "A.main")],
            ),
            (
                "run.sh",
                "my-helper() {\n  echo hi\n}\nmain() {\n  my-helper\n}\n",
                "my-helper",
                &[(5, "main")],
            ),
        ] {
            assert_eq!(
                caller_labels(file, source, target),
                labels(want),
                "{file}: {target}"
            );
        }
    }

    /// `//` and `/*` open comments only in the languages whose grammar says
    /// so. Elsewhere they are code: Python's floor division, Ruby's empty
    /// regex, Elixir's range step, the glob in a shell's `${p%/*}`. The bloom
    /// pre-filter once read them as comments in every language, so it never
    /// held a name called after one, and the walk skipped the file before it
    /// was parsed (#418).
    #[test]
    fn a_call_after_a_slash_that_opens_no_comment_is_a_call_site() {
        let dir = tempfile::tempdir().unwrap();
        for (file, source) in [
            ("a.py", "def fmtx(n):\n    return str(n)\n"),
            ("b.py", "def main(a, b):\n    n = a // b; fmtx(n)\n"),
            ("a.sh", "fmtx() {\n  echo \"$1\"\n}\n"),
            ("b.sh", "main() {\n  d=${p%/*}\n  fmtx 1\n}\n"),
            (
                "b.rb",
                "def main(s)\n  s.split(//).map { |c| fmtx(c) }\nend\n",
            ),
            (
                "b.ex",
                "defmodule B do\n  def main, do: Enum.map(1..9//2, fn x -> A.fmtx(x) end)\nend\n",
            ),
        ] {
            std::fs::write(dir.path().join(file), source).unwrap();
        }
        let root = canonical::path(dir.path()).unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = std::iter::once("fmtx".to_string()).collect();
        let found = find_callers_batch(
            &targets,
            Walk::new(&root, WalkConfig::default()),
            &bloom,
            None,
            |sites| {
                sites
                    .into_iter()
                    .map(|(_, m)| {
                        let file = crate::test_paths::relative(&m.path, &root);
                        (file, m.line, m.caller.to_string())
                    })
                    .collect::<Vec<_>>()
            },
        )
        .unwrap();
        let mut sites: Vec<(String, u32, String)> = found.per_file.into_iter().flatten().collect();
        sites.sort();
        let want = [
            ("b.ex", 2, "B.main"),
            ("b.py", 2, "main"),
            ("b.rb", 2, "main"),
            ("b.sh", 3, "main"),
        ]
        .map(|(file, line, caller)| (file.to_string(), line, caller.to_string()));
        assert_eq!(sites, want);
    }

    /// A regex literal's body is text: a quote or a `/*` in it opens no
    /// string or comment. The bloom pre-filter once read such a quote or
    /// marker as code, so it never held a name called after it, and the
    /// walk skipped the file before it was parsed (#445).
    #[test]
    fn a_call_after_a_regex_literal_is_a_call_site() {
        let dir = tempfile::tempdir().unwrap();
        for (file, source) in [
            ("lib.js", "function fzz(s) { return s; }\n"),
            (
                "a.js",
                "function main(s) {\n  s = s.replace(/\\/*$/, \"\");\n  return fzz(s);\n}\n",
            ),
            (
                "b.js",
                "function other(s) {\n  s = s.replace(/'/g, \"\");\n  return fzz(s);\n}\n",
            ),
            ("c.js", "function plain(s) {\n  return fzz(s);\n}\n"),
            (
                "d.ts",
                "function d(s: string) {\n  const p = s.split(/[//]/); return fzz(p);\n}\n",
            ),
            (
                "e.tsx",
                "function e(s: string) {\n  s = s.replace(/`/g, \"\");\n  return fzz(s);\n}\n",
            ),
            ("lib.rb", "def fzz(s)\n  s\nend\n"),
            ("a.rb", "def m1(s)\n  s = s.gsub(/'/, \"\")\n  fzz(s)\nend\n"),
            ("b.rb", "def m2(s)\n  s = s.gsub(%r{\"}, \"\")\n  fzz(s)\nend\n"),
            (
                "b.ex",
                "defmodule B do\n  def m(s) do\n    s = Regex.replace(~r/'/, s, \"\")\n    A.fzz(s)\n  end\nend\n",
            ),
            (
                "a.swift",
                "func m(_ s: String) -> String {\n  let r = /'/\n  return fzz(s)\n}\n",
            ),
            (
                "b.swift",
                "func m2(_ s: String) -> String {\n  let r = #/'/#\n  return fzz(s)\n}\n",
            ),
            (
                "c.swift",
                "func m3(_ s: String) -> String {\n  let r = /\\/*$/\n  return fzz(s)\n}\n",
            ),
        ] {
            std::fs::write(dir.path().join(file), source).unwrap();
        }
        let root = canonical::path(dir.path()).unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = std::iter::once("fzz".to_string()).collect();
        let found = find_callers_batch(
            &targets,
            Walk::new(&root, WalkConfig::default()),
            &bloom,
            None,
            |sites| {
                sites
                    .into_iter()
                    .map(|(_, m)| {
                        let file = crate::test_paths::relative(&m.path, &root);
                        (file, m.line, m.caller.to_string())
                    })
                    .collect::<Vec<_>>()
            },
        )
        .unwrap();
        let mut sites: Vec<(String, u32, String)> = found.per_file.into_iter().flatten().collect();
        sites.sort();
        let want = [
            ("a.js", 3, "main"),
            ("a.rb", 3, "m1"),
            ("a.swift", 3, "m"),
            ("b.ex", 4, "B.m"),
            ("b.js", 3, "other"),
            ("b.rb", 3, "m2"),
            ("b.swift", 3, "m2"),
            ("c.js", 2, "plain"),
            ("c.swift", 3, "m3"),
            ("d.ts", 2, "d"),
            ("e.tsx", 3, "e"),
        ]
        .map(|(file, line, caller)| (file.to_string(), line, caller.to_string()));
        assert_eq!(sites, want);
    }

    /// A Ruby percent literal and an Elixir sigil are delimited by a byte
    /// of the writer's choice, and their bodies are text: a quote in one
    /// opens no string. The bloom pre-filter once read their bodies as code,
    /// so the quote opened a string that swallowed the names after it, and
    /// the walk skipped the file before it was parsed (#459).
    #[test]
    fn a_call_after_a_percent_literal_or_sigil_is_a_call_site() {
        let dir = tempfile::tempdir().unwrap();
        for (file, source) in [
            ("lib.rb", "def fzz(s)\n  s\nend\n"),
            ("a.rb", "def main(s)\n  w = %w(don't stop)\n  fzz(s)\nend\n"),
            ("b.rb", "def other(s)\n  %w(don't stop)\n  fzz(s)\nend\n"),
            ("lib.ex", "defmodule L do\n  def fzz(s), do: s\nend\n"),
            (
                "a.ex",
                "defmodule A do\n  def main(s) do\n    x = ~s(it's)\n    L.fzz(s)\n  end\nend\n",
            ),
        ] {
            std::fs::write(dir.path().join(file), source).unwrap();
        }
        let root = canonical::path(dir.path()).unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = std::iter::once("fzz".to_string()).collect();
        let found = find_callers_batch(
            &targets,
            Walk::new(&root, WalkConfig::default()),
            &bloom,
            None,
            |sites| {
                sites
                    .into_iter()
                    .map(|(_, m)| {
                        let file = crate::test_paths::relative(&m.path, &root);
                        (file, m.line, m.caller.to_string())
                    })
                    .collect::<Vec<_>>()
            },
        )
        .unwrap();
        let mut sites: Vec<(String, u32, String)> = found.per_file.into_iter().flatten().collect();
        sites.sort();
        let want = [
            ("a.ex", 4, "A.main"),
            ("a.rb", 3, "main"),
            ("b.rb", 3, "other"),
        ]
        .map(|(file, line, caller)| (file.to_string(), line, caller.to_string()));
        assert_eq!(sites, want);
    }

    /// A string may hold code: a JavaScript template's `${…}`, Ruby's
    /// `#{…}`, a Python f-string's `{…}`, a shell's `$(…)`. The bloom
    /// pre-filter once skipped such a string whole, so a file whose only
    /// mention of a name was a call in one was skipped before it was parsed
    /// (#398).
    #[test]
    fn a_call_inside_an_interpolated_string_is_a_call_site() {
        for (file, source, target, want) in [
            (
                "b.js",
                "function main(x) {\n  return `n=${fmtx(x)}`;\n}\n",
                "fmtx",
                &[(2, "main")][..],
            ),
            (
                "b.ts",
                "function main(x: number) {\n  return `a ${`b`} ${ {k: 1}.k } ${fmtx(x)}`;\n}\n",
                "fmtx",
                &[(2, "main")],
            ),
            (
                "b.tsx",
                "function Main(x: number) {\n  return <p>{`n=${fmtx(x)}`}</p>;\n}\n",
                "fmtx",
                &[(2, "Main")],
            ),
            (
                "b.rb",
                "def main(x)\n  \"n=#{fmtx(x)}\"\nend\n",
                "fmtx",
                &[(2, "main")],
            ),
            (
                "b.ex",
                "defmodule B do\n  def main(x) do\n    \"n=#{fmtx(x)}\"\n  end\nend\n",
                "fmtx",
                &[(3, "B.main")],
            ),
            (
                "B.kt",
                "fun main(x: Int): String {\n    return \"n=${fmtx(x)}\"\n}\n",
                "fmtx",
                &[(2, "main")],
            ),
            (
                "B.scala",
                "object B {\n  def main(x: Int): String = s\"n=${fmtx(x)}\"\n}\n",
                "fmtx",
                &[(2, "B.main")],
            ),
            (
                "b.swift",
                "func main(x: Int) -> String {\n    return \"n=\\(fmtx(x))\"\n}\n",
                "fmtx",
                &[(2, "main")],
            ),
            (
                "b.py",
                "def main(x):\n    return f\"n={fmtx(x)}\"\n",
                "fmtx",
                &[(2, "main")],
            ),
            (
                "B.cs",
                "static class B {\n    static string Main(int x) { return $\"n={Fmtx(x)}\"; }\n}\n",
                "Fmtx",
                &[(2, "B.Main")],
            ),
            (
                "b.sh",
                "main() {\n  echo \"n=$(fmtx 1)\"\n}\n",
                "fmtx",
                &[(2, "main")],
            ),
            (
                "b.sh",
                "main() {\n  n=`fmtx 1`\n}\n",
                "fmtx",
                &[(2, "main")],
            ),
            (
                "b.php",
                "<?php\nfunction main($a) {\n  return \"n={$a->fmtx(1)}\";\n}\n",
                "fmtx",
                &[(3, "main")],
            ),
        ] {
            assert_eq!(
                caller_labels(file, source, target),
                labels(want),
                "{file}: {source:?}"
            );
        }
    }

    /// Ruby calls a method without parentheses: `subtotal + tax`,
    /// `compute_tax subtotal`. The grammar reads such a call as a bare
    /// `identifier`, the same node as a local variable, so only Ruby's own
    /// rule tells them apart: a name is a local after something in its scope
    /// binds it (an assignment, a parameter, a pattern), and a method call
    /// everywhere else (#376).
    #[test]
    fn ruby_calls_without_parentheses_are_call_sites() {
        let ruby = "class Order\n  def subtotal\n    10\n  end\n\n  \
                    def total\n    subtotal + tax\n  end\n\n  \
                    def tax\n    compute_tax subtotal\n  end\n\n  \
                    def compute_tax(subtotal)\n    subtotal * 0.2\n  end\n\n  \
                    def late\n    subtotal\n    subtotal = 1\n    subtotal\n  end\n\n  \
                    def each_tax(lines)\n    lines.map { |subtotal| subtotal }\n    \
                    lines.each { tax }\n  end\n\n  \
                    def matched(order)\n    case order\n    in {subtotal:} then subtotal\n    \
                    end\n  end\nend\n";
        for (target, want) in [
            (
                "subtotal",
                &[(7, "Order.total"), (11, "Order.tax"), (19, "Order.late")][..],
            ),
            ("tax", &[(7, "Order.total"), (26, "Order.each_tax")]),
            ("compute_tax", &[(11, "Order.tax")]),
        ] {
            assert_eq!(
                caller_labels("order.rb", ruby, target),
                labels(want),
                "{target}"
            );
        }
    }

    /// Each row is one way C++ writes a call: `(form, target, line, label)`.
    /// A call through a type or namespace (`Ledger::forge()`, at any depth)
    /// and a call to a template (`tally<int>(4)`) name the function as
    /// plainly as a free call does (#439).
    #[test]
    fn cpp_calls_in_every_written_form_are_call_sites() {
        let cpp = "struct Ledger {\n\
                   \x20 static Ledger forge();\n\
                   \x20 int settle() const;\n\
                   \x20 int twice() const;\n\
                   };\n\
                   int tally(int n);\n\
                   int Ledger::twice() const {\n\
                   \x20 int a = this->settle();\n\
                   \x20 return a + settle();\n\
                   }\n\
                   int main() {\n\
                   \x20 Ledger book = Ledger::forge();\n\
                   \x20 Ledger *p = &book;\n\
                   \x20 int n = tally(1);\n\
                   \x20 n += book.settle();\n\
                   \x20 n += p->settle();\n\
                   \x20 n += ::tally(2);\n\
                   \x20 n += acct::books::tally(3);\n\
                   \x20 n += tally<int>(4);\n\
                   \x20 n += book.template settle<int>();\n\
                   \x20 Ledger copy = Ledger::template forge<int>();\n\
                   \x20 return n + Ledger().settle();\n\
                   }\n";
        assert_call_forms(
            "ledger.cpp",
            cpp,
            &[
                ("through this", "settle", 8, "Ledger.twice"),
                ("bare name in a method", "settle", 9, "Ledger.twice"),
                ("through the type", "forge", 12, "main"),
                ("free", "tally", 14, "main"),
                ("through a value", "settle", 15, "main"),
                ("through a pointer", "settle", 16, "main"),
                ("global scope", "tally", 17, "main"),
                ("nested namespace", "tally", 18, "main"),
                ("template", "tally", 19, "main"),
                ("dependent template method", "settle", 20, "main"),
                ("dependent template through the type", "forge", 21, "main"),
                ("constructor", "Ledger", 22, "main"),
                ("through a returned value", "settle", 22, "main"),
            ],
        );
    }

    /// Each row is one way Swift writes a call: `(form, target, line, label)`.
    /// The grammar gives a call a lower precedence than a binary operator, so
    /// `tally(2) + book.settle()` parses as `(tally(2) + book.settle)()`: the
    /// name before the `(` is still what is called, however deep in the
    /// operator expression it sits (#439).
    #[test]
    fn swift_calls_in_every_written_form_are_call_sites() {
        let swift = "struct Ledger {\n\
                     \x20   static func forge() -> Ledger { return Ledger() }\n\
                     \x20   func settle() -> Int { return 0 }\n\
                     \x20   func twice() -> Int {\n\
                     \x20       let a = self.settle()\n\
                     \x20       return a + settle()\n\
                     \x20   }\n\
                     }\n\
                     func tally(_ n: Int) -> Int { return n + 1 }\n\
                     func run() -> Int {\n\
                     \x20   let book = Ledger.forge()\n\
                     \x20   var n = tally(1)\n\
                     \x20   n += book.settle()\n\
                     \x20   n = tally(2) + book.settle()\n\
                     \x20   n = n + 2 * book.settle()\n\
                     \x20   let other: Ledger = .forge()\n\
                     \x20   return n\n\
                     }\n";
        assert_call_forms(
            "Ledger.swift",
            swift,
            &[
                ("constructor", "Ledger", 2, "Ledger.forge"),
                ("through self", "settle", 5, "Ledger.twice"),
                ("bare name after an operator", "settle", 6, "Ledger.twice"),
                ("through the type", "forge", 11, "run"),
                ("free", "tally", 12, "run"),
                ("through a value", "settle", 13, "run"),
                ("free before an operator", "tally", 14, "run"),
                ("through a value after an operator", "settle", 14, "run"),
                ("through a value two operators deep", "settle", 15, "run"),
                ("implicit member", "forge", 16, "run"),
            ],
        );
    }

    /// Each row is one way Rust writes a call: `(form, target, line, label)`.
    /// A turbofish (`fzz::<u8>()`) wraps the called path in a
    /// `generic_function`, and the call names the function as plainly as a
    /// call without type arguments does (#444). A turbofish that is not
    /// called (`let f = fzz::<u8>;`) is a function value, not a call site.
    #[test]
    fn rust_calls_in_every_written_form_are_call_sites() {
        let rust = "pub fn fzz<T>() {}\n\
                    pub struct L;\n\
                    impl L {\n\
                    \x20   pub fn gzz<T>(&self) {}\n\
                    \x20   pub fn make<T>() -> L { L }\n\
                    \x20   fn twice(&self) {\n\
                    \x20       self.gzz::<u8>();\n\
                    \x20       Self::make::<u8>();\n\
                    \x20   }\n\
                    }\n\
                    fn main() {\n\
                    \x20   fzz::<()>();\n\
                    \x20   fzz::<u8>();\n\
                    \x20   let b = L::make::<u8>();\n\
                    \x20   b.gzz::<u8>();\n\
                    \x20   crate::fzz::<u8>();\n\
                    \x20   b.gzz();\n\
                    \x20   L::make();\n\
                    \x20   let f = fzz::<u8>;\n\
                    }\n";
        assert_call_forms(
            "lib.rs",
            rust,
            &[
                ("turbofish through self", "gzz", 7, "L.twice"),
                ("turbofish through Self", "make", 8, "L.twice"),
                ("free, unit type argument", "fzz", 12, "main"),
                ("free turbofish", "fzz", 13, "main"),
                ("turbofish through the type", "make", 14, "main"),
                ("turbofish through a value", "gzz", 15, "main"),
                ("turbofish through a path", "fzz", 16, "main"),
                ("through a value", "gzz", 17, "main"),
                ("through the type", "make", 18, "main"),
            ],
        );
    }

    /// Each row is one way Go writes a call: `(form, target, line, label)`.
    /// One type argument that could be an expression (`fzz[int]`, `fzz[*T]`)
    /// parses as an index; with one argument after it (`fzz[int](1)`) the
    /// whole call parses as a conversion to a generic type. Either way the
    /// call names the function (#444). An index that cannot be a type
    /// (`fns[0]()`) calls an element, not `fns`, and a generic function that
    /// is not called (`f := fzz[int]`) is a value.
    #[test]
    fn go_calls_in_every_written_form_are_call_sites() {
        let go = "package main\n\
                  \n\
                  import \"example.com/pkg\"\n\
                  \n\
                  func fzz[T any](xs ...T) {}\n\
                  \n\
                  func main() {\n\
                  \tfzz(1)\n\
                  \tfzz[int]()\n\
                  \tfzz[int](1)\n\
                  \tfzz[int](1, 2)\n\
                  \tfzz[*int]()\n\
                  \tfzz[pkg.T]()\n\
                  \tpkg.Fzz(1)\n\
                  \tpkg.Fzz[int]()\n\
                  \tpkg.Fzz[int](1)\n\
                  \tfns := []func(){}\n\
                  \tfns[0]()\n\
                  \tf := fzz[int]\n\
                  }\n";
        assert_call_forms(
            "main.go",
            go,
            &[
                ("free", "fzz", 8, "main"),
                ("type argument as an index", "fzz", 9, "main"),
                ("type argument, one argument", "fzz", 10, "main"),
                ("type argument, two arguments", "fzz", 11, "main"),
                ("pointer type argument", "fzz", 12, "main"),
                ("qualified type argument", "fzz", 13, "main"),
                ("through a package", "Fzz", 14, "main"),
                ("type argument through a package", "Fzz", 15, "main"),
                (
                    "type argument through a package, one argument",
                    "Fzz",
                    16,
                    "main",
                ),
            ],
        );
        assert_eq!(caller_labels("main.go", go, "fns"), labels(&[]));
    }

    /// Each row is one way C# writes a call: `(form, target, line, label)`.
    /// Type arguments wrap the name in a `generic_name`, and a
    /// null-conditional call (`book?.Gzz()`) reaches its name through a
    /// `member_binding_expression`; each still names the method (#444). A
    /// method group (`System.Action f = Gzz;`) is a value, not a call site.
    #[test]
    fn csharp_calls_in_every_written_form_are_call_sites() {
        let csharp = "class L {\n\
                      \x20   public L Next;\n\
                      \x20   public void Fzz<T>() {}\n\
                      \x20   public void Gzz() {}\n\
                      \x20   public static void Make<T>() {}\n\
                      \x20   void Run(L book) {\n\
                      \x20       Fzz<int>();\n\
                      \x20       book.Fzz<int>();\n\
                      \x20       book?.Gzz();\n\
                      \x20       book?.Fzz<int>();\n\
                      \x20       book?.Next?.Gzz();\n\
                      \x20       book?.Next.Gzz();\n\
                      \x20       book.Gzz();\n\
                      \x20       Gzz();\n\
                      \x20       L.Make<int>();\n\
                      \x20       L.Make();\n\
                      \x20       System.Action f = Gzz;\n\
                      \x20   }\n\
                      }\n";
        assert_call_forms(
            "L.cs",
            csharp,
            &[
                ("type argument, free", "Fzz", 7, "L.Run"),
                ("type argument through a value", "Fzz", 8, "L.Run"),
                ("null-conditional", "Gzz", 9, "L.Run"),
                ("null-conditional with a type argument", "Fzz", 10, "L.Run"),
                ("null-conditional chain", "Gzz", 11, "L.Run"),
                ("member after a null-conditional", "Gzz", 12, "L.Run"),
                ("through a value", "Gzz", 13, "L.Run"),
                ("free", "Gzz", 14, "L.Run"),
                ("type argument through the type", "Make", 15, "L.Run"),
                ("through the type", "Make", 16, "L.Run"),
            ],
        );
    }

    /// Each row is one way Scala writes a call: `(form, target, line,
    /// label)`. Type arguments (`fzz[Int]()`) wrap the called name in a
    /// `generic_function`, and the call names the function as plainly as one
    /// without them does (#444). A method declared without a parameter list
    /// is called without one (`subtotal + 1`, `order.subtotal`); a local
    /// `val` or a parameter of the same name is read, not called, and so is
    /// the declaration's own name (#406).
    #[test]
    fn scala_calls_in_every_written_form_are_call_sites() {
        let scala = "object M {\n\
                     \x20 def fzz[T](): Int = 1\n\
                     \x20 def run(o: M.type): Int = {\n\
                     \x20   fzz()\n\
                     \x20   fzz[Int]()\n\
                     \x20   o.fzz[Int]()\n\
                     \x20   M.fzz[Int, String]()\n\
                     \x20   o.fzz()\n\
                     \x20 }\n\
                     }\n\
                     class Order(price: Int) {\n\
                     \x20 def subtotal: Int = price\n\
                     \x20 def total: Int = subtotal + 1\n\
                     \x20 def touch(): Unit = {\n\
                     \x20   subtotal\n\
                     \x20 }\n\
                     \x20 def viaThis: Int = this.subtotal\n\
                     \x20 def shadowed: Int = {\n\
                     \x20   val subtotal = 3\n\
                     \x20   subtotal\n\
                     \x20 }\n\
                     \x20 def param(subtotal: Int): Int = subtotal\n\
                     }\n\
                     object Shop {\n\
                     \x20 def run(order: Order): Int = order.subtotal\n\
                     }\n";
        assert_call_forms(
            "M.scala",
            scala,
            &[
                ("free", "fzz", 4, "M.run"),
                ("type argument, free", "fzz", 5, "M.run"),
                ("type argument through a value", "fzz", 6, "M.run"),
                ("type arguments through the object", "fzz", 7, "M.run"),
                ("through a value", "fzz", 8, "M.run"),
                ("bare in an expression", "subtotal", 13, "Order.total"),
                ("bare as a statement", "subtotal", 15, "Order.touch"),
                ("through this", "subtotal", 17, "Order.viaThis"),
                (
                    "without parentheses through a value",
                    "subtotal",
                    25,
                    "Shop.run",
                ),
            ],
        );
        // A selection of a name the file declares as a field reads it.
        let fields = "class Line(val qty: Int) { val price = 1 }
                      object Till { def sum(l: Line): Int = l.qty + l.price }
";
        assert_eq!(caller_labels("Line.scala", fields, "qty"), labels(&[]));
        assert_eq!(caller_labels("Line.scala", fields, "price"), labels(&[]));
    }

    /// Every target's call sites in `source` are exactly its rows' `(line,
    /// label)`s: each form is found, and nothing else is.
    fn assert_call_forms(file: &str, source: &str, rows: &[(&str, &str, u32, &str)]) {
        let mut want: BTreeMap<&str, Vec<(u32, String)>> = BTreeMap::new();
        for &(_, target, line, label) in rows {
            want.entry(target)
                .or_default()
                .push((line, label.to_string()));
        }
        let got: BTreeMap<&str, Vec<(u32, String)>> = want
            .keys()
            .map(|&target| (target, caller_labels(file, source, target)))
            .collect();
        assert_eq!(got, want, "{file}");
    }

    /// Every Elixir definition is a `call` node, and so is the head it opens
    /// with: `def build(attrs)` holds a `build(attrs)` call. A head is where
    /// a function is defined, not where it is called, so only the calls in
    /// bodies, pipes, guards and default arguments are its call sites (#377).
    #[test]
    fn an_elixir_definition_head_is_not_a_call_site() {
        let elixir = "defmodule M do\n\
                      \x20 def run(x) do\n\
                      \x20   x |> pub() |> priv()\n\
                      \x20   mac(x)\n\
                      \x20   macp(x)\n\
                      \x20   guard_p(x) && guardp_p(x)\n\
                      \x20   del(x)\n\
                      \x20   fetch!(x)\n\
                      \x20 end\n\
                      \x20 def pub(x \\\\ default()), do: x\n\
                      \x20 defp priv(x) when is_map(x), do: x\n\
                      \x20 defp priv(x), do: priv(Map.new(x))\n\
                      \x20 defmacro mac(x), do: x\n\
                      \x20 defmacrop macp(x) do\n\
                      \x20   x\n\
                      \x20 end\n\
                      \x20 defguard guard_p(x) when is_integer(x)\n\
                      \x20 defguardp guardp_p(x) when guard_p(x) and x > 0\n\
                      \x20 defdelegate del(x), to: Other\n\
                      \x20 def fetch!(id), do: id\n\
                      end\n";
        for (target, want) in [
            ("pub", &[(3, "M.run")][..]),
            ("priv", &[(3, "M.run"), (12, "M.priv")]),
            ("mac", &[(4, "M.run")]),
            ("macp", &[(5, "M.run")]),
            ("guard_p", &[(6, "M.run"), (18, "M.guardp_p")]),
            ("guardp_p", &[(6, "M.run")]),
            ("del", &[(7, "M.run")]),
            ("fetch!", &[(8, "M.run")]),
            ("default", &[(10, "M.pub")]),
            ("is_map", &[(11, "M.priv")]),
            ("is_integer", &[(17, "M.guard_p")]),
        ] {
            assert_eq!(
                caller_labels("m.ex", elixir, target),
                labels(want),
                "{target}"
            );
        }
    }

    /// Each `(line, label)` of the call sites of `target` in `file`.
    fn caller_labels(file: &str, source: &str, target: &str) -> Vec<(u32, String)> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(file), source).unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = std::iter::once(target.to_string()).collect();
        let found = find_callers_batch(
            &targets,
            Walk::new(dir.path(), WalkConfig::default()),
            &bloom,
            None,
            |sites| {
                sites
                    .into_iter()
                    .map(|(_, m)| (m.line, m.caller.to_string()))
                    .collect::<Vec<_>>()
            },
        )
        .unwrap();
        let mut labels: Vec<(u32, String)> = found.per_file.into_iter().flatten().collect();
        labels.sort();
        labels
    }

    fn labels(pairs: &[(u32, &str)]) -> Vec<(u32, String)> {
        pairs.iter().map(|&(l, s)| (l, s.to_string())).collect()
    }

    /// Each call site of `target` in `source`, by line, with what `read`
    /// takes from it.
    fn sites(
        file: &str,
        source: &str,
        target: &str,
        read: fn(&CallerMatch) -> Option<&str>,
    ) -> Vec<(u32, Option<String>)> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(file), source).unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = std::iter::once(target.to_string()).collect();
        let found = find_callers_batch(
            &targets,
            Walk::new(dir.path(), WalkConfig::default()),
            &bloom,
            None,
            |sites| {
                sites
                    .into_iter()
                    .map(|(_, m)| (m.line, read(&m).map(str::to_string)))
                    .collect::<Vec<_>>()
            },
        )
        .unwrap();
        found.per_file.into_iter().flatten().collect()
    }

    /// A call site names the owner it is written through: a type, a module
    /// or a variable, whatever separator its language uses. Through `self`,
    /// `Self`, `this` or `cls` it names the owner of the function it sits
    /// in. A bare call, or one through an expression, names none.
    #[test]
    fn a_call_site_names_the_owner_it_is_written_through() {
        let e = Some("Engine");
        let v = Some("e");
        for (file, source, target, want) in [
            (
                "m.rs",
                "impl Engine {\n    fn go(&self) {\n        self.run();\n        Self::run();\n    }\n}\n\
                 fn drive(e: Engine) {\n    e.run();\n    Engine::run();\n    crate::m::Engine::run();\n    \
                 run();\n    make().run();\n    self.run();\n}\n",
                "run",
                &[
                    (3, e),
                    (4, e),
                    (8, v),
                    (9, e),
                    (10, e),
                    (11, None),
                    (12, None),
                    (13, None),
                ][..],
            ),
            (
                "m.py",
                "class Engine:\n    def go(self):\n        self.run()\n\n\
                 def drive(e):\n    e.run()\n    Engine.run(e)\n    run()\n",
                "run",
                &[(3, e), (6, v), (7, e), (8, None)],
            ),
            (
                "m.go",
                "package m\n\nfunc drive(e *Engine) {\n\te.Run()\n\tm.Run()\n\tRun()\n}\n",
                "Run",
                &[(4, v), (5, Some("m")), (6, None)],
            ),
            (
                "m.ts",
                "class Engine {\n  go() {\n    this.run();\n  }\n}\n\
                 function drive(e: Engine) {\n  e.run();\n  e?.run();\n  run();\n}\n",
                "run",
                &[(3, e), (7, v), (8, v), (9, None)],
            ),
            (
                "M.java",
                "class M {\n  void drive(Engine e) {\n    e.run();\n    Engine.run();\n    run();\n  }\n}\n",
                "run",
                &[(3, v), (4, e), (5, None)],
            ),
            (
                "m.kt",
                "fun drive(e: Engine) {\n    e.run()\n    run()\n}\n",
                "run",
                &[(2, v), (3, None)],
            ),
            (
                "m.swift",
                "func drive(e: Engine) {\n    e.run()\n    run()\n}\n",
                "run",
                &[(2, v), (3, None)],
            ),
            (
                "M.cs",
                "class M {\n  void Drive(Engine e) {\n    e.Run();\n    Engine.Run();\n  }\n}\n",
                "Run",
                &[(3, v), (4, e)],
            ),
            (
                "m.php",
                "<?php\nfunction drive($e) {\n    $e->run();\n    $e?->run();\n    Engine::run();\n    run();\n}\n",
                "run",
                &[(3, Some("$e")), (4, Some("$e")), (5, e), (6, None)],
            ),
            (
                "m.rb",
                "def drive(e)\n  e.run\n  e&.run\n  Engine::run\nend\n",
                "run",
                &[(2, v), (3, v), (4, e)],
            ),
            (
                "m.ex",
                "defmodule M do\n  def drive(id) do\n    Shop.Repo.get!(id)\n    get!(id)\n  end\nend\n",
                "get!",
                &[(3, Some("Repo")), (4, None)],
            ),
            (
                "m.c",
                "void drive(struct engine *e) {\n    e->run();\n    run();\n}\n",
                "run",
                &[(2, v), (3, None)],
            ),
        ] {
            let want: Vec<(u32, Option<String>)> = want
                .iter()
                .map(|&(line, owner)| (line, owner.map(str::to_string)))
                .collect();
            assert_eq!(
                sites(file, source, target, CallerMatch::named_owner),
                want,
                "{file}"
            );
        }
    }

    /// A call site's head is the first name it is written with, whatever
    /// separators follow it, or the called name when the call is bare. A
    /// call that an expression starts has none.
    #[test]
    fn a_call_sites_head_is_the_first_name_it_is_written_with() {
        fn head(m: &CallerMatch) -> Option<&str> {
            m.head.as_deref()
        }
        for (file, source, target, want) in [
            (
                "m.rs",
                "fn drive(e: Engine) {\n    crate::m::Engine::run();\n    e.run();\n    run();\n    make().run();\n    make().e.run();\n}\n",
                "run",
                &[
                    (2, Some("crate")),
                    (3, Some("e")),
                    (4, Some("run")),
                    (5, None),
                    (6, None),
                ][..],
            ),
            (
                "m.go",
                "package m\n\nfunc drive() {\n\tjson.API.Marshal(1)\n\tjson.Get()[0].Marshal(1)\n}\n",
                "Marshal",
                &[(4, Some("json")), (5, None)],
            ),
            (
                "m.php",
                "<?php\nfunction drive() {\n    $this->engine?->run();\n}\n",
                "run",
                &[(3, Some("$this"))],
            ),
            (
                "m.ex",
                "defmodule M do\n  def drive(id) do\n    Shop.Repo.get!(id)\n  end\nend\n",
                "get!",
                &[(3, Some("Shop"))],
            ),
        ] {
            let want: Vec<(u32, Option<String>)> = want
                .iter()
                .map(|&(line, head)| (line, head.map(str::to_string)))
                .collect();
            assert_eq!(sites(file, source, target, head), want, "{file}");
        }
    }

    /// A call in a local variable's initializer is made by the function that
    /// declares the variable, so it carries that function's name. A
    /// top-level binding has no function around it and keeps its own name.
    #[test]
    fn a_call_in_a_local_initializer_is_labelled_by_its_function() {
        let ts = "function target() { return 1; }\n\
                  function outer() {\n\
                  \x20 const result = target();\n\
                  \x20 let other = target(), more = 2;\n\
                  \x20 var legacy = target();\n\
                  \x20 function nested() { const result = target(); return result; }\n\
                  }\n\
                  class Service {\n\
                  \x20 run() { const result = target(); return result; }\n\
                  }\n\
                  function* generate() { const value = target(); yield value; }\n\
                  const topLevel = target();\n";
        assert_eq!(
            caller_labels("calls.ts", ts, "target"),
            labels(&[
                (3, "outer"),
                (4, "outer"),
                (5, "outer"),
                (6, "nested"),
                (9, "Service.run"),
                (11, "generate"),
                (12, "topLevel"),
            ])
        );

        let rust = "fn rust_target() -> u32 { 1 }\n\
                    fn rust_outer() -> u32 {\n\
                    \x20   const LOCAL: u32 = rust_target();\n\
                    \x20   static S: u32 = rust_target();\n\
                    \x20   LOCAL + S\n\
                    }\n\
                    const TOP: u32 = rust_target();\n";
        assert_eq!(
            caller_labels("lib.rs", rust, "rust_target"),
            labels(&[(3, "rust_outer"), (4, "rust_outer"), (7, "TOP")])
        );

        // A function value is labelled by its own name or the name it is
        // bound to; an anonymous callback belongs to what is around it.
        let js = "res.send = function send(body) {\n\
                    var file = target(body);\n\
                  };\n\
                  app.handle = function (req) {\n\
                    const out = target(req);\n\
                  };\n\
                  function outer() {\n\
                    const cb = () => target();\n\
                    [1].map(function () { const v = target(); });\n\
                  }\n\
                  const api = { load: function () { const v = target(); } };\n\
                  describe('x', () => { const app = target(); });\n";
        assert_eq!(
            caller_labels("lib.js", js, "target"),
            labels(&[
                (2, "send"),
                (5, "handle"),
                (8, "cb"),
                (9, "outer"),
                (11, "load"),
                (12, "<top-level>"),
            ])
        );

        let bash = "target() { echo hi; }\nouter() {\n  value=$(target)\n  echo \"$value\"\n}\n";
        assert_eq!(
            caller_labels("run.sh", bash, "target"),
            labels(&[(3, "outer")])
        );
    }

    /// A method's label names the type it belongs to, however the language
    /// attaches it: a Rust `impl` block, a Go receiver, or a C++ definition
    /// outside its class.
    #[test]
    fn a_method_label_names_its_type() {
        let rust = "struct A;\nimpl A {\n    fn run(&self) { go(); }\n}\n\
                    impl<T> Wrap<T> {\n    fn run(&self) { go(); }\n}\n";
        assert_eq!(
            caller_labels("m.rs", rust, "go"),
            labels(&[(3, "A.run"), (6, "Wrap.run")])
        );

        let go = "package p\n\ntype Context struct{}\n\n\
                  func (c *Context) reset() { work() }\n\n\
                  func (r JSON) Render() error { work(); return nil }\n";
        assert_eq!(
            caller_labels("ctx.go", go, "work"),
            labels(&[(5, "Context.reset"), (7, "JSON.Render")])
        );

        let cpp = "struct B { int run(); };\nint B::run() { return go(); }\n";
        assert_eq!(caller_labels("b.cpp", cpp, "go"), labels(&[(2, "B.run")]));
    }

    /// A file skipped for size is listed only when it names a target as a
    /// whole word: `renew` holds the text `new`, but no call of `new`.
    #[test]
    fn a_big_file_is_listed_only_when_it_names_a_target_as_a_word() {
        let dir = tempfile::tempdir().unwrap();
        let limit = usize::try_from(crate::source::MAX_FILE_SIZE).unwrap();
        let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
        std::fs::write(
            dir.path().join("word.rs"),
            format!("{pad}fn a() {{ new(); }}\n"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("part.rs"),
            format!("{pad}fn b() {{ renew(); }}\n"),
        )
        .unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = std::iter::once("new".to_string()).collect();
        let walk = find_callers_batch(
            &targets,
            Walk::new(dir.path(), WalkConfig::default()),
            &bloom,
            None,
            |s| s.len(),
        )
        .unwrap();
        let names: Vec<_> = walk
            .skipped_large
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["word.rs"]);
    }

    /// A target is retired exactly when the walk found its limit of sites,
    /// so a caller labels a count a lower bound only when it may be one.
    #[test]
    fn a_target_is_retired_when_the_walk_found_its_limit_of_sites() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.rs"),
            "fn a() {\n    go();\n    go();\n}\n",
        )
        .unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = std::iter::once("go".to_string()).collect();
        let walk = |limit: Option<usize>| {
            let limits: Option<HashMap<String, usize>> =
                limit.map(|n| std::iter::once(("go".to_string(), n)).collect());
            find_callers_batch(
                &targets,
                Walk::new(dir.path(), WalkConfig::default()),
                &bloom,
                limits.as_ref(),
                |s| s.len(),
            )
            .unwrap()
        };

        let unbounded = walk(None);
        assert_eq!(unbounded.per_file, [2]);
        assert!(unbounded.retired.is_empty());
        assert!(
            walk(Some(3)).retired.is_empty(),
            "2 sites under a limit of 3"
        );
        assert_eq!(walk(Some(2)).retired, targets, "2 sites reach a limit of 2");
    }

    /// Each target has its own limit: a busy one is retired while the walk
    /// goes on to count every site of a quiet one, and a target with no
    /// limit is never retired (#485).
    #[test]
    fn a_retired_target_leaves_the_walk_going_for_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let busy = "fn c() {\n    busy();\n    busy();\n    busy();\n}\n";
        for i in 0..40 {
            std::fs::write(dir.path().join(format!("c{i:02}.rs")), busy).unwrap();
        }
        std::fs::write(
            dir.path().join("zz.rs"),
            "fn q() {\n    quiet();\n    quiet();\n    free();\n}\n",
        )
        .unwrap();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let targets: HashSet<String> = ["busy", "quiet", "free"]
            .into_iter()
            .map(String::from)
            .collect();
        let limits: HashMap<String, usize> = [("busy".to_string(), 5), ("quiet".to_string(), 5)]
            .into_iter()
            .collect();
        let walked = find_callers_batch(
            &targets,
            Walk::new(dir.path(), WalkConfig::default()),
            &bloom,
            Some(&limits),
            |sites| sites.into_iter().map(|(t, _)| t).collect::<Vec<_>>(),
        )
        .unwrap();

        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for target in walked.per_file.into_iter().flatten() {
            *counts.entry(target).or_default() += 1;
        }
        assert!(counts["busy"] >= 5, "{counts:?}");
        assert_eq!(counts["quiet"], 2, "{counts:?}");
        assert_eq!(counts["free"], 1, "{counts:?}");
        assert_eq!(
            walked.retired,
            std::iter::once("busy".to_string()).collect::<HashSet<_>>()
        );
    }
}
