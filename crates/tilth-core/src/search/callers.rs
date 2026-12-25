//! Structural call-site detection: every place a target symbol is called,
//! found with one parallel walk, a bloom and byte pre-filter, and a
//! tree-sitter pass over the files that survive.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ignore::DirEntry;
use tree_sitter::Node;

use super::callee_query::each_callee;
use super::scope::{Caller, call_head, call_qualifier, walk_to_enclosing_definition};
use crate::error::TilthError;
use crate::lang::table::spec;
use crate::lang::treesitter::FUNCTION_KINDS;
use crate::lang::{
    detect_file_type, detect_file_type_with_content, is_test_file, outline_language,
};
use crate::lines::{LineRange, line_of, lines_of};
use crate::parsed::Parsed;
use crate::search::walk::{Walk, read_each, rounds, walker};
use crate::types::{FileType, Lang};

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
    /// The lines of the calling function. `None` at the top level.
    pub caller_range: Option<LineRange>,
    /// Code may call the caller in turn: it is a function or a type, or a
    /// variable that holds the function this call is in. False at the top
    /// level and for a variable whose value makes the call.
    pub caller_is_callable: bool,
    /// The caller is a type or a module.
    pub caller_is_type: bool,
    /// The language of the file.
    pub lang: Lang,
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

    /// Whether the call is made by a test: in test code, or in a file that is
    /// one below `scope`.
    #[must_use]
    pub fn is_of_a_test(&self, scope: &Path) -> bool {
        self.in_test || is_test_file(&self.path, scope)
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
    /// The targets the walk stopped looking for at their limit of call sites
    /// (see [`find_callers_batch`]) with files left to read, so counts of
    /// their sites drawn from `per_file` are lower bounds. Always empty
    /// without limits.
    pub retired: HashSet<String>,
    /// The sides of merge conflicts that `per_file` got no call site of
    /// although they call a target, in path order.
    pub unread_sides: Vec<UnreadSide>,
}

/// A side of a merge conflict that the parse of its file left out although
/// it names what is looked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadSide {
    /// The file it is in.
    pub path: PathBuf,
    /// Its lines.
    pub lines: LineRange,
    /// The name it holds.
    pub name: String,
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
/// once every target is retired, and `retired` names them. It then reads the
/// files in path order, a fixed number at a time, and retires a target only
/// between two such rounds, so what it finds is the same on every run.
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
    let tally = Tally::new(targets, limits);
    let named = walk_until_spent(
        &tally,
        walk,
        |_| {},
        bloom,
        |path, parsed, live| {
            let sites = call_sites(path, live, parsed);
            for (target, _) in &sites {
                tally.add(target);
            }
            let found = (!sites.is_empty()).then(|| per_file(sites));
            FileCalls::new(path, parsed, live, found)
        },
    )?;
    Ok(named.into())
}

/// What a caller walk makes of one file.
pub(super) struct FileCalls<T> {
    /// What `per_file` made of its call sites.
    found: Option<T>,
    unread_sides: Vec<UnreadSide>,
}

impl<T> FileCalls<T> {
    /// `found` in `parsed`, the file at `path`, with the sides of its merge
    /// conflicts that call one of `targets` and were not read. `None` when it
    /// has neither.
    pub(super) fn new(
        path: &Path,
        parsed: &Parsed,
        targets: &HashSet<String>,
        found: Option<T>,
    ) -> Option<Self> {
        let unread_sides = parsed
            .unread_sides()
            .map_or_else(Vec::new, |(other, sides)| {
                let calls = call_sites(path, targets, &other);
                let of_side = |lines: LineRange| {
                    let calls = calls.iter().filter(move |(_, call)| lines.holds(call.line));
                    let names: BTreeSet<&String> = calls.map(|(name, _)| name).collect();
                    names.into_iter().map(move |name| UnreadSide {
                        path: path.to_path_buf(),
                        lines,
                        name: name.clone(),
                    })
                };
                sides.into_iter().flat_map(of_side).collect()
            });
        (found.is_some() || !unread_sides.is_empty()).then_some(Self {
            found,
            unread_sides,
        })
    }
}

impl<T> From<Named<FileCalls<T>>> for CallerWalk<T> {
    fn from(named: Named<FileCalls<T>>) -> Self {
        let Named {
            files,
            skipped_large,
            retired,
        } = named;
        let (mut per_file, mut unread_sides) = (Vec::new(), Vec::new());
        for file in files {
            per_file.extend(file.found);
            unread_sides.extend(file.unread_sides);
        }
        Self {
            per_file,
            skipped_large,
            retired,
            unread_sides,
        }
    }
}

/// The call sites a walk has found of each target, against its limits.
pub(super) struct Tally<'a> {
    targets: &'a HashSet<String>,
    found: HashMap<&'a str, AtomicUsize>,
    limits: Option<&'a HashMap<String, usize>>,
}

impl<'a> Tally<'a> {
    pub(super) fn new(
        targets: &'a HashSet<String>,
        limits: Option<&'a HashMap<String, usize>>,
    ) -> Self {
        let found = targets
            .iter()
            .map(|t| (t.as_str(), AtomicUsize::new(0)))
            .collect();
        Self {
            targets,
            found,
            limits,
        }
    }

    pub(super) fn add(&self, target: &str) {
        if let Some(n) = self.found.get(target) {
            n.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The walk has found `target`'s limit of call sites.
    fn is_spent(&self, target: &str) -> bool {
        let limit = self.limits.and_then(|limits| limits.get(target));
        limit.is_some_and(|&limit| self.found[target].load(Ordering::Relaxed) >= limit)
    }
}

/// What a walk found in the files that name one of its targets.
pub(super) struct Named<T> {
    /// What was made of each, in path order.
    pub(super) files: Vec<T>,
    /// Those over `MAX_FILE_SIZE`, which it did not read, sorted.
    pub(super) skipped_large: Vec<PathBuf>,
    /// The targets it stopped looking for with files left.
    pub(super) retired: HashSet<String>,
}

/// What `per_file` gives of each code file `walk` visits whose text holds one
/// of the words `words_in` gives for it, in path order, and the files that hold
/// one and are over `MAX_FILE_SIZE`, sorted. A file is parsed once. `visit` is
/// given every file the walk comes by.
pub(super) fn walk_naming<'w, T, F>(
    words_in: impl Fn(&Path) -> &'w HashSet<String> + Sync,
    walk: Walk<'_>,
    visit: impl Fn(&Path) + Sync,
    bloom: &crate::index::bloom::BloomFilterCache,
    per_file: F,
) -> Result<(Vec<T>, Vec<PathBuf>), TilthError>
where
    T: Send,
    F: Fn(&Path, &Parsed, &HashSet<String>) -> Option<T> + Sync,
{
    let files = walker(walk)?.collect(|| {
        |path: &Path| {
            visit(path);
            ControlFlow::Continue(read_naming(path, words_in(path), bloom, &per_file))
        }
    });
    Ok(split_scans(files))
}

/// What [`walk_naming`] finds for the targets of `tally`, each looked for until
/// it has its limit of call sites.
pub(super) fn walk_until_spent<T, F>(
    tally: &Tally,
    walk: Walk<'_>,
    visit: impl Fn(&Path) + Sync,
    bloom: &crate::index::bloom::BloomFilterCache,
    per_file: F,
) -> Result<Named<T>, TilthError>
where
    T: Send,
    F: Fn(&Path, &Parsed, &HashSet<String>) -> Option<T> + Sync,
{
    if tally.limits.is_none() {
        let (files, skipped_large) = walk_naming(|_| tally.targets, walk, visit, bloom, per_file)?;
        return Ok(Named {
            files,
            skipped_large,
            retired: HashSet::new(),
        });
    }
    let read = |path: &Path, live: &HashSet<String>| {
        visit(path);
        read_naming(path, live, bloom, &per_file)
    };
    let mut live = Cow::Borrowed(tally.targets);
    let mut files = Vec::new();
    for round in rounds(walk)? {
        if live.iter().any(|target| tally.is_spent(target)) {
            live.to_mut().retain(|target| !tally.is_spent(target));
        }
        if live.is_empty() {
            break;
        }
        files.extend(read_each(&round, walk.config, |path| read(path, &live)));
    }
    let (files, skipped_large) = split_scans(files);
    Ok(Named {
        files,
        skipped_large,
        retired: tally.targets.difference(&live).cloned().collect(),
    })
}

/// What a walk that reads the code files with a word in them makes of one.
pub(super) enum Scan<T> {
    Read(T),
    /// Over `MAX_FILE_SIZE`, so not read, and a word is in its text.
    TooLarge,
}

/// What was read of `files`, and the paths of those too large to read, both
/// in the order given.
pub(super) fn split_scans<T>(files: Vec<(DirEntry, Scan<T>)>) -> (Vec<T>, Vec<PathBuf>) {
    let (mut read, mut too_large) = (Vec::new(), Vec::new());
    for (file, scan) in files {
        match scan {
            Scan::Read(found) => read.push(found),
            Scan::TooLarge => too_large.push(file.into_path()),
        }
    }
    (read, too_large)
}

/// What `per_file` gives of the file at `path`, when it is code whose text
/// holds one of `words`.
fn read_naming<T>(
    path: &Path,
    words: &HashSet<String>,
    bloom: &crate::index::bloom::BloomFilterCache,
    per_file: impl Fn(&Path, &Parsed, &HashSet<String>) -> Option<T>,
) -> Option<Scan<T>> {
    let any_of: Vec<&str> = words.iter().map(String::as_str).collect();
    if oversized_code_holding(path, &any_of) {
        return Some(Scan::TooLarge);
    }

    // Read + size-gate + bloom prefilter in one shared step.
    let content =
        super::bloom_walk::read_with_bloom_check(path, words, bloom, crate::source::MAX_FILE_SIZE)?;

    // Fast byte check via memchr::memmem (SIMD) — cheap second pass that
    // eliminates bloom false positives before tree-sitter parses.
    if !words
        .iter()
        .any(|word| memchr::memmem::find(content.as_bytes(), word.as_bytes()).is_some())
    {
        return None;
    }

    // Only process files with tree-sitter grammars
    let FileType::Code(lang) = detect_file_type_with_content(path, &content) else {
        return None;
    };
    let parsed = Parsed::new(content, lang)?;
    per_file(path, &parsed, words).map(Scan::Read)
}

/// The (name, owner) pair of each owned function or type of one of `names`
/// that has a body in a parsed file.
pub(super) fn owners_in_file(parsed: &Parsed, names: &HashSet<String>) -> Vec<(String, String)> {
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
        if let Some(definition) = super::scope::definition(node, lines, lang)
            && names.contains(definition.name())
            && !definition.is_bodiless()
            && !definition.thing().is_binding()
            && let Some(owner) = super::scope::definition_owner(node, lines, lang)
        {
            owners.push((definition.name().to_owned(), owner));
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
    let sites = call_sites_at(path, targets, parsed).into_iter();
    sites.map(|(_, name, site)| (name, site)).collect()
}

/// [`call_sites`], each with the node of the name it calls.
pub(super) fn call_sites_at<'t>(
    path: &Path,
    targets: &HashSet<String>,
    parsed: &'t Parsed,
) -> Vec<(Node<'t>, String, CallerMatch)> {
    let (text, lang) = (parsed.text(), parsed.lang());
    let lines: Vec<&str> = text.lines().collect();
    let content = Arc::new(text.to_owned());
    let in_source = spec(lang).tests.in_source.as_ref();
    let mut sites = Vec::new();
    each_callee(parsed, None, |node, name| {
        if !targets.contains(name) || !spec(lang).is_call(&node, text) {
            return;
        }
        // A call over several lines shows the one its name is on. A macro's
        // tokens make it the common case for Rust.
        let call = node.parent().unwrap_or(node);
        let is_one_line = call.start_position().row == call.end_position().row;
        let shown = if is_one_line { call } else { node };
        let line = lines.get(shown.start_position().row);
        let around = walk_to_enclosing_definition(node, &lines, lang);
        let (caller, caller_range, caller_is_callable, caller_is_type) = match around {
            Some((definition, thing, path)) => (
                Caller::Definition(path),
                Some(lines_of(definition)),
                !thing.is_binding() || is_in_function_of(definition, node),
                thing.holds_members(),
            ),
            None => (Caller::TopLevel, None, false, false),
        };
        let site = CallerMatch {
            path: path.to_path_buf(),
            line: line_of(node),
            caller,
            call_text: line.map_or(name, |line| line.trim()).to_owned(),
            qualifier: call_qualifier(node, text),
            head: call_head(node, text),
            caller_range,
            caller_is_callable,
            caller_is_type,
            lang,
            in_test: in_source.is_some_and(|tests| (tests.holds)(&node, text.as_bytes())),
            content: Arc::clone(&content),
        };
        sites.push((node, name.to_owned(), site));
    });
    // Stable, so two calls on one line keep the query's order.
    sites.sort_by_key(|(.., site)| site.line);
    sites
}

/// Whether a function in `definition` holds `node`.
fn is_in_function_of(definition: Node, node: Node) -> bool {
    std::iter::successors(node.parent(), Node::parent)
        .take_while(|around| *around != definition)
        .any(|around| FUNCTION_KINDS.contains(&around.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical;
    use crate::conflict::UNREAD_THEIRS_FIXTURE;
    use crate::search::scope::SymbolPath;
    use crate::search::walk::{ROUND, WalkConfig};
    use std::collections::{BTreeMap, HashMap};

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
            (
                "a.rb",
                "def m1(s)\n  s = s.gsub(/'/, \"\")\n  fzz(s)\nend\n",
            ),
            (
                "b.rb",
                "def m2(s)\n  s = s.gsub(%r{\"}, \"\")\n  fzz(s)\nend\n",
            ),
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

    /// Type arguments after the called name, and a cast of the object the code
    /// is in, hide nothing of what the call is written through.
    #[test]
    fn a_call_site_names_its_owner_past_type_arguments_and_casts() {
        let own = Some("Engine");
        for (file, source, want) in [
            (
                "M.cs",
                "class Engine {\n void Go(B b) {\n  b.Run<int>();\n  N.Run<int>();\n  Run<int>();\n  ((IFile)this).Run();\n  ((IFile)b).Run();\n }\n}\n",
                &[Some("b"), Some("N"), None, own, None][..],
            ),
            (
                "m.cpp",
                "struct Engine {\n void go(B b) {\n  b.Run<int>();\n  N::Run<int>();\n  Run<int>();\n  ((Base*)this)->Run();\n }\n};\n",
                &[Some("b"), Some("N"), None, own],
            ),
            (
                "m.ts",
                "class Engine {\n go(b: B) {\n  b.Run<number>();\n  Run<number>();\n  (this as Base).Run();\n  (b as Base).Run();\n }\n}\n",
                &[Some("b"), None, own, None],
            ),
            (
                "M.java",
                "class Engine {\n void go(B b) {\n  ((Base) this).Run();\n  ((Base) b).Run();\n }\n}\n",
                &[own, None],
            ),
            (
                "m.kt",
                "class Engine {\n fun go(b: B) {\n  b.Run<Int>()\n  Run<Int>()\n  (this as Base).Run()\n }\n}\n",
                &[Some("b"), None, own],
            ),
            (
                "m.swift",
                "class Engine {\n func go(b: B) {\n  (self as Base).Run()\n  (b as Base).Run()\n }\n}\n",
                &[own, None],
            ),
            (
                "m.rs",
                "impl Engine {\n fn go(&self, b: B) {\n  b.Run::<u8>();\n  N::Run::<u8>();\n  Run::<u8>();\n }\n}\n",
                &[Some("b"), Some("N"), None],
            ),
        ] {
            let found = sites(file, source, "Run", CallerMatch::named_owner);
            let owners: Vec<Option<&str>> = found.iter().map(|(_, o)| o.as_deref()).collect();
            assert_eq!(owners, want, "{file}");
        }
    }

    /// Elixir's directives and definitions parse as calls. Only through a
    /// module does one of their names call a function.
    #[test]
    fn an_elixir_keyword_is_no_call_site() {
        let source =
            "defmodule A do\n  use GenServer\n  import B\n  def go(x), do: Repo.import(x)\nend\n";
        assert_eq!(caller_labels("a.ex", source, "use"), []);
        assert_eq!(caller_labels("a.ex", source, "def"), []);
        assert_eq!(
            caller_labels("a.ex", source, "import"),
            labels(&[(4, "A.go")])
        );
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
                (2, "res.send"),
                (5, "app.handle"),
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

    /// What `find_callers_batch` returns of the calls of `go` in `files` files
    /// with two each.
    fn walk_of_go(files: usize, limit: Option<usize>, threads: usize) -> CallerWalk<PathBuf> {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..files {
            let file = dir.path().join(format!("{n:03}.rs"));
            std::fs::write(file, "fn a() {\n    go();\n    go();\n}\n").unwrap();
        }
        let config = WalkConfig {
            threads: std::num::NonZeroUsize::new(threads),
            ..WalkConfig::default()
        };
        let limits = limit.map(|limit| HashMap::from([("go".to_owned(), limit)]));
        find_callers_batch(
            &HashSet::from(["go".to_owned()]),
            Walk::new(dir.path(), config),
            &crate::index::bloom::BloomFilterCache::new(),
            limits.as_ref(),
            |sites| sites[0].1.path.strip_prefix(dir.path()).unwrap().to_owned(),
        )
        .unwrap()
    }

    /// A target is retired exactly when the walk found its limit of sites
    /// with files left to read, so a caller labels a count a lower bound only
    /// when it may be one.
    #[test]
    fn a_target_is_retired_when_the_walk_stops_looking_for_it() {
        let retired = |files, limit| !walk_of_go(files, limit, 2).retired.is_empty();
        assert!(!retired(ROUND + 1, None));
        assert!(!retired(ROUND + 1, Some(2 * ROUND + 1)), "under the limit");
        assert!(retired(ROUND + 1, Some(2 * ROUND)));
        assert!(!retired(ROUND, Some(1)), "every file was read");
    }

    /// A walk that stops early has read the same files on every run: which
    /// ones once hung on what each thread had come by.
    #[test]
    fn a_walk_that_stops_early_reads_the_same_files_on_any_threads() {
        let read = |threads| walk_of_go(3 * ROUND, Some(2 * ROUND + 1), threads).per_file;
        let first: Vec<PathBuf> = (0..2 * ROUND)
            .map(|n| format!("{n:03}.rs").into())
            .collect();
        assert_eq!(read(1), first);
        assert_eq!(read(6), first);
    }

    /// The side of a merge conflict that the parse left out is named with the
    /// targets called there, also when no other line calls one.
    #[test]
    fn a_call_on_the_unread_side_of_a_conflict_is_named() {
        let text = UNREAD_THEIRS_FIXTURE.replace("    shared();\n>>>", "    theirs_only();\n>>>");
        for (target, sites) in [("shared", 1), ("theirs_only", 0)] {
            let text = if sites == 0 {
                &text
            } else {
                UNREAD_THEIRS_FIXTURE
            };
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.rs");
            std::fs::write(&path, text).unwrap();
            let walked = find_callers_batch(
                &HashSet::from([target.to_owned()]),
                Walk::new(dir.path(), WalkConfig::default()),
                &crate::index::bloom::BloomFilterCache::new(),
                None,
                |sites| sites.len(),
            )
            .unwrap();
            assert_eq!(walked.per_file.iter().sum::<usize>(), sites, "{target}");
            let unread = UnreadSide {
                path,
                lines: LineRange::new(7, 8).unwrap(),
                name: target.to_owned(),
            };
            assert_eq!(walked.unread_sides, [unread]);
        }
    }

    /// Each target has its own limit: a busy one is retired while the walk
    /// goes on to count every site of a quiet one, and a target with no
    /// limit is never retired (#485).
    #[test]
    fn a_retired_target_leaves_the_walk_going_for_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let busy = "fn c() {\n    busy();\n    busy();\n    busy();\n}\n";
        for i in 0..=ROUND {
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
