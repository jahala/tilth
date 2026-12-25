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
use super::scope::{Caller, call_head, call_qualifier, named_owner, walk_to_enclosing_definition};
use crate::error::TilthError;
use crate::lang::table::spec;
use crate::lang::treesitter::{FUNCTION_KINDS, nodes};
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
    named_owner: Option<String>,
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
    /// The owner the call's own syntax names for the definition it calls, by
    /// its last name: `Engine` in `Engine::run()`, and in `self.run()` in a
    /// method of `Engine`; `e` in `e.run()`. `None` for a bare call.
    #[must_use]
    pub fn named_owner(&self) -> Option<&str> {
        self.named_owner.as_deref()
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
    bloom: &crate::bloom::BloomFilterCache,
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
    bloom: &crate::bloom::BloomFilterCache,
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
    bloom: &crate::bloom::BloomFilterCache,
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
    bloom: &crate::bloom::BloomFilterCache,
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
    for node in nodes(parsed.root()) {
        if let Some(definition) = super::scope::definition(node, lines, lang)
            && names.contains(definition.name())
            && !definition.is_bodiless()
            && !definition.thing().is_binding()
            && let Some(owner) = super::scope::definition_owner(node, lines, lang)
        {
            owners.push((definition.name().to_owned(), owner));
        }
    }
    owners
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
            named_owner: named_owner(node, path, parsed, &caller),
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
mod call_forms;
#[cfg(test)]
mod tests;
