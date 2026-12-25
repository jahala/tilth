//! Grok: one answer for a symbol in place of the search, expand, callers and
//! read calls an agent would make. Both doors build a [`Request`];
//! `answer` resolves the target and gathers its callees, callers, siblings
//! and tests into an `Answer`, doing every read; `print` writes it and
//! reads nothing.

mod fit;
pub(crate) mod print;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use tilth_core::program::callees::{ResolvedCallee, resolve_callees};
use tilth_core::program::callers::{Lead, Sought, find_callers};
use tilth_core::program::lang::outline_language;
use tilth_core::program::scope::{Holder, decorated_definition_line};
use tilth_core::program::spec::OutlineWords;
use tilth_core::program::table::spec;
use tilth_core::program::{canonical, scope, shown};
use tilth_core::{
    BloomFilterCache, Caller, CallerMatch, FileType, Lang, LineRange, OutlineEntry, OutlineKind,
    Parsed, SymbolPath, UnreadSide, Walk, WalkConfig, detect_file_type, outline_entries,
};

use crate::config::Config;
use crate::error::{Error, QueryFault, path_error};
use crate::scope::{Fallback, Scope};
use crate::types::{Capped, FileMatches, Skipped};

/// One question to [`grok`], as both doors ask it.
#[derive(Debug)]
pub struct Request {
    /// A bare name (`parse_unified_diff`), a qualified one (`Type::method`)
    /// or a `path:line` (`src/diff/parse.rs:7`), the path relative to the
    /// scope's directory.
    pub target: String,
    /// Where the target is resolved and its callers and tests are found.
    pub scope: Scope,
    /// Set when an MCP call's `scope` did not exist and `scope` is its
    /// `root` instead; the answer opens with it.
    pub fallback: Option<Fallback>,
    /// Widen every section's caps.
    pub full: bool,
    /// Tokens the whole response may take; `None` is the default, 24,000.
    pub budget: Option<u64>,
}

/// Answer `request` and print the answer.
pub fn grok(
    request: &Request,
    bloom: &BloomFilterCache,
    walk: WalkConfig,
    config: &Config,
) -> Result<String, Error> {
    answer(request, bloom, walk, config).map(|answer| print::print(&answer, request))
}

/// Answer `request`. Every read happens here, none in the printer.
pub(crate) fn answer(
    request: &Request,
    bloom: &BloomFilterCache,
    walk: WalkConfig,
    config: &Config,
) -> Result<Answer, Error> {
    let caps = if request.full {
        GrokCaps::full()
    } else {
        GrokCaps::default()
    };
    gather(
        &request.target,
        request.scope.walk_all(walk),
        bloom,
        caps,
        config,
    )
}

/// What grok resolved the user's target string to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedTarget {
    pub name: String,
    pub path: PathBuf,
    pub lines: LineRange,
    pub kind: OutlineKind,
    pub signature: Option<String>,
    pub doc: Option<String>,
    /// Count of *other* matching definitions when resolving by name.
    /// 0 means unambiguous; >0 means the formatter should warn the agent.
    pub other_def_count: usize,
    /// The sides of merge conflicts that a parse left out and that define
    /// what the user asked for.
    pub unread_sides: Vec<UnreadSide>,
}

/// A target and the file it stands in, read and parsed once for the whole
/// grok.
#[derive(Debug)]
struct Resolved {
    target: ResolvedTarget,
    content: String,
    /// `None` when the file gives no tree.
    parsed: Option<Parsed>,
}

/// Parsed form of the target spec passed to grok.
#[derive(Debug, PartialEq, Eq)]
enum TargetSpec {
    Symbol(String),
    PathLine { path: PathBuf, line: u32 },
}

/// Parse a target spec string. `foo` → `Symbol`, `src/foo.rs:7` → `PathLine`.
///
/// Disambiguates `path:line` from `Box::new` by requiring:
///   1. The right side after the last `:` is purely digits, and
///   2. The left side contains `/` or `.` (path indicators).
///
/// `Type::method` survives because `::method` won't parse as a digit.
fn parse_target_spec(s: &str) -> TargetSpec {
    if let Some(idx) = s.rfind(':') {
        let (left, right) = s.split_at(idx);
        let right = &right[1..];
        if !right.is_empty()
            && right.bytes().all(|b| b.is_ascii_digit())
            && (left.contains('/') || left.contains('.'))
            && let Ok(line) = right.parse::<u32>()
        {
            return TargetSpec::PathLine {
                path: PathBuf::from(left),
                line,
            };
        }
    }
    TargetSpec::Symbol(s.to_string())
}

/// Resolve a target spec.
fn resolve(spec: &str, walk: Walk<'_>, config: &Config) -> Result<Resolved, Error> {
    match parse_target_spec(spec) {
        TargetSpec::Symbol(name) => resolve_by_name(&name, walk, config),
        TargetSpec::PathLine { path, line } => {
            let path = if path.is_absolute() {
                path
            } else {
                walk.scope.join(path)
            };
            resolve_by_path_line(&path, line, config.full_size_cap)
        }
    }
}

/// Resolve a symbol target to its top-ranked definition. A qualified target
/// (`Type::method`, `Type.method`) resolves among the definitions its owner
/// holds. When the owner holds none, the error lists the definitions of the
/// name there are, so the next call can name one, and the files that hold
/// the name and were not searched.
fn resolve_by_name(name: &str, walk: Walk<'_>, config: &Config) -> Result<Resolved, Error> {
    // Only the top-ranked definition is used, so the short match list is
    // enough; the count of the others comes from the exact total. Grok's own
    // caps come from `GrokCaps`.
    let result = crate::search::symbol::search(name, walk, None, false)?;
    let Some(top) = result.matches.iter().find(|m| m.is_definition()) else {
        let suggestion = (!result.other_owners.is_empty())
            .then(|| crate::search::owner_candidates(name, &result.other_owners, walk.scope));
        return Err(if result.skipped.is_empty() {
            Error::NotFound {
                path: PathBuf::from(name),
                suggestion,
            }
        } else {
            Error::NotSearched {
                query: name.to_owned(),
                skipped: Box::new(result.skipped),
                scope: walk.scope.to_path_buf(),
                suggestion,
            }
        });
    };
    let other_def_count = result.candidates.saturating_sub(1);
    let range = top.range().ok_or_else(|| Error::NoGrammar {
        path: top.path.clone(),
    })?;
    let def_name = top.name().unwrap_or(name).to_string();
    let mut resolved = enrich_from_outline(
        top.path.clone(),
        range,
        def_name,
        name,
        other_def_count,
        config.full_size_cap,
    )?;
    resolved.target.unread_sides = result.skipped.unread_sides;
    Ok(resolved)
}

fn resolve_by_path_line(path: &Path, line: u32, size_cap: u64) -> Result<Resolved, Error> {
    let (content, lang) = read_code_file(path, size_cap)?;
    if outline_language(lang).is_none() {
        return Err(Error::NoGrammar {
            path: path.to_path_buf(),
        });
    }
    let parsed = Parsed::new(content.clone(), lang);
    let unread = parsed
        .as_ref()
        .and_then(|parsed| unread_side_at(path, parsed, line));
    let entries = parsed.as_ref().map_or_else(Vec::new, outline_entries);
    // A decorator or attribute line belongs to the definition it decorates,
    // though that definition's outline entry may start below it.
    let line = parsed
        .as_ref()
        .and_then(|parsed| decorated_definition_line(parsed, line))
        .unwrap_or(line);
    let Some(entry) = find_entry_at_line(&entries, line) else {
        return Err(Error::NoDefinitionAt {
            path: path.to_path_buf(),
            line,
            unread,
        });
    };
    let mut target = target_from_entry(entry, &entry.name, path.to_path_buf(), 0);
    target.unread_sides.extend(unread);
    Ok(Resolved {
        target,
        content,
        parsed,
    })
}

/// The side of a merge conflict that `parsed`, the text of `path`, left out
/// and on which the definition around `line` starts.
fn unread_side_at(path: &Path, parsed: &Parsed, line: u32) -> Option<UnreadSide> {
    let (other, mut sides) = parsed.unread_sides()?;
    let line = decorated_definition_line(&other, line).unwrap_or(line);
    let entries = outline_entries(&other);
    let entry = find_entry_at_line(&entries, line)?;
    let at = sides.iter().position(|side| side.holds(entry.start_line))?;
    Some(UnreadSide {
        path: path.to_path_buf(),
        lines: sides.swap_remove(at),
        name: entry.name.clone(),
    })
}

/// Read `path` and detect its language. Errors if the file isn't a code file —
/// grok requires source-level analysis, not a markdown / config / data file —
/// or is over `cap` bytes.
fn read_code_file(path: &Path, cap: u64) -> Result<(String, Lang), Error> {
    // Stat before judging the extension: a missing path must report
    // file-not-found, not "not a code file", whatever its suffix.
    let meta = fs::metadata(path).map_err(|e| path_error(path, e))?;
    let FileType::Code(lang) = detect_file_type(path) else {
        return Err(Error::InvalidQuery {
            query: shown::path(path).to_string(),
            reason: QueryFault::NotCode,
        });
    };
    // The binary rule of `into_text` below looks only at the first 512B, so a clean head
    // followed by megabytes of garbage would still reach the lossy decode and
    // the outline parser. Refuse on size first, before reading any bytes.
    if meta.len() > cap {
        return Err(Error::InvalidQuery {
            query: shown::path(path).to_string(),
            reason: QueryFault::TooLarge {
                bytes: meta.len(),
                cap,
            },
        });
    }
    let bytes = tilth_core::program::source::read(path).map_err(|e| path_error(path, e))?;
    let Some(mut content) = tilth_core::program::source::into_text(bytes) else {
        return Err(Error::InvalidQuery {
            query: shown::path(path).to_string(),
            reason: QueryFault::Binary,
        });
    };
    let bom = content.len() - tilth_core::program::source::strip_bom(&content).len();
    content.drain(..bom);
    let lang = tilth_core::program::lang::refine_lang(lang, path, &content);
    Ok((content, lang))
}

/// Read the file at `path`, find the outline entry named `name` that starts
/// where the definition's `range` does (or else any entry starting there),
/// and make it the target. A definition the outline lists no entry
/// for (a field, a constant bound by assignment) keeps its own range.
/// `query` is what the user asked for, which a refusal names.
fn enrich_from_outline(
    path: PathBuf,
    range: LineRange,
    name: String,
    query: &str,
    other_def_count: usize,
    size_cap: u64,
) -> Result<Resolved, Error> {
    // On the symbol route the user asked for `query`, not the path the search
    // resolved it to — a refusal must name their query, not our detour.
    let (content, lang) = read_code_file(&path, size_cap).map_err(|e| match e {
        Error::InvalidQuery { reason, .. } => Error::InvalidQuery {
            query: query.to_string(),
            reason,
        },
        other => other,
    })?;
    let parsed = Parsed::new(content.clone(), lang);
    let entries = parsed.as_ref().map_or_else(Vec::new, outline_entries);
    // A definition's range opens with the decorators beside it, but its
    // outline entry starts on its own first line, below them.
    let start_line = parsed
        .as_ref()
        .and_then(|parsed| decorated_definition_line(parsed, range.first()))
        .unwrap_or_else(|| range.first());
    // A one-line class and its first method start on the same line; the
    // name tells them apart.
    let entry = find_named_at(&entries, start_line, &name)
        .or_else(|| find_by_start_line(&entries, start_line));
    let target = match entry {
        Some(e) => target_from_entry(e, &name, path, other_def_count),
        None => ResolvedTarget {
            name,
            path,
            lines: LineRange::one(start_line).joined(LineRange::one(range.last())),
            kind: OutlineKind::Function,
            signature: None,
            doc: None,
            other_def_count,
            unread_sides: Vec::new(),
        },
    };
    Ok(Resolved {
        target,
        content,
        parsed,
    })
}

/// The target that `entry` is, by `name` where that is one of several names
/// the entry binds, and else by the first of them.
fn target_from_entry(
    entry: &OutlineEntry,
    name: &str,
    path: PathBuf,
    other_def_count: usize,
) -> ResolvedTarget {
    let name = if entry.defines(name) {
        name
    } else {
        entry.names().next().unwrap_or(name)
    };
    ResolvedTarget {
        name: name.to_owned(),
        path,
        lines: entry.lines(),
        kind: entry.kind,
        signature: entry.signature.clone(),
        doc: entry.doc.clone(),
        other_def_count,
        unread_sides: Vec::new(),
    }
}

/// Walk the outline tree and return the deepest entry whose range contains `line`.
fn find_entry_at_line(entries: &[OutlineEntry], line: u32) -> Option<&OutlineEntry> {
    let mut best: Option<&OutlineEntry> = None;
    for e in entries {
        if e.lines().holds(line) {
            if let Some(deeper) = find_entry_at_line(&e.children, line) {
                return Some(deeper);
            }
            best = Some(e);
        }
    }
    best
}

/// Walk the outline tree and return the deepest entry named `name` whose
/// `start_line == line`.
fn find_named_at<'a>(
    entries: &'a [OutlineEntry],
    line: u32,
    name: &str,
) -> Option<&'a OutlineEntry> {
    entries.iter().find_map(|e| {
        find_named_at(&e.children, line, name)
            .or_else(|| (e.start_line == line && e.defines(name)).then_some(e))
    })
}

/// Walk the outline tree and return the first entry whose `start_line == line`.
fn find_by_start_line(entries: &[OutlineEntry], line: u32) -> Option<&OutlineEntry> {
    for e in entries {
        if e.start_line == line {
            return Some(e);
        }
        if let Some(child) = find_by_start_line(&e.children, line) {
            return Some(child);
        }
    }
    None
}

/// Maximum body line count for the wrapper to qualify for thin-wrapper
/// auto-expansion. Bodies at or below this count are considered delegating
/// wrappers rather than substantive implementations.
const WRAPPER_MAX_BODY_LINES: u32 = 10;

/// Read a thin-wrapper's single delegate callee for inline expansion.
///
/// Reuses the already-loaded `target_content` when the callee lives in the
/// target's own file. For a cross-file callee it reads the file, but only when
/// it is at or below `cap` bytes — a delegating wrapper should point at an
/// ordinary function, not pull a huge or generated file into the bundle. Returns
/// `None` on an oversized, missing, or unreadable file (expansion is silently
/// skipped). `cap` is a parameter so the bound is exercisable in tests.
fn read_delegate_content(
    callee_file: &Path,
    target_path: &Path,
    target_content: &str,
    cap: u64,
) -> Option<String> {
    if callee_file == target_path {
        Some(target_content.to_string())
    } else if std::fs::metadata(callee_file).is_ok_and(|m| m.len() <= cap) {
        tilth_core::program::source::read_source(callee_file)
            .ok()
            .flatten()
    } else {
        None
    }
}

/// The most rows an answer holds of each section, and lines of each body.
/// The defaults are strict: the point is to save context.
#[derive(Debug, Clone, Copy)]
struct GrokCaps {
    callees: usize,
    callers: usize,
    siblings: usize,
    tests: usize,
    /// A longer body is elided in the middle; 0 leaves it out.
    body_lines: usize,
}

impl Default for GrokCaps {
    fn default() -> Self {
        Self {
            callees: 5,
            callers: 5,
            siblings: 8,
            tests: 8,
            body_lines: 60,
        }
    }
}

impl GrokCaps {
    /// `--full` caps — wider, but still bounded.
    #[must_use]
    fn full() -> Self {
        Self {
            callees: 30,
            callers: 50,
            siblings: 30,
            tests: 30,
            body_lines: 200,
        }
    }
}

/// A sibling definition (peer method on the same parent, or peer top-level def
/// in the same file). Signature only — never the body.
#[derive(Debug, Clone)]
pub(crate) struct SiblingEntry {
    pub name: String,
    pub lines: LineRange,
    /// Its signature, or else the word its language has for its kind.
    pub label: String,
}

/// A test that calls the target: the definition its calls are in.
#[derive(Debug, Clone)]
pub(crate) struct TestMatch {
    pub path: PathBuf,
    pub name: Caller,
    /// The line of its first call.
    pub line: u32,
    pub calls: usize,
}

/// A definition's source as a cap on its lines holds it: the first two
/// thirds and the last third of the cap, or every line when they are no more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Body {
    /// The number of its first line in the file.
    first: u32,
    lines: Vec<String>,
    /// How many of `lines` stand before the ones the cap left out.
    head: usize,
    /// How many lines the cap left out.
    left_out: usize,
}

impl Body {
    /// The lines of `range` in `content`, at most `cap` of them.
    fn slice(content: &str, range: LineRange, cap: usize) -> Self {
        let text: Vec<&str> = content.lines().collect();
        let all = range.of(&text);
        let (head, tail) = if all.len() <= cap {
            (all.len(), 0)
        } else {
            let head = cap * 2 / 3;
            (head, cap - head)
        };
        let ends = all[..head].iter().chain(&all[all.len() - tail..]);
        Self {
            first: range.first(),
            head,
            left_out: all.len() - head - tail,
            lines: ends.map(ToString::to_string).collect(),
        }
    }

    /// The first and the last lines that print when `n` of the lines held
    /// do: two thirds of them and one third.
    fn ends(&self, n: usize) -> (&[String], &[String]) {
        let head = (2 * n).div_ceil(3).min(self.head);
        let tail = n - head;
        (&self.lines[..head], &self.lines[self.lines.len() - tail..])
    }
}

/// The assembled grok bundle.
#[derive(Debug)]
pub(crate) struct Answer {
    pub target: ResolvedTarget,
    /// The target's name, with the type or module that holds it.
    pub label: SymbolPath,
    /// The target's own source.
    pub body: Body,
    pub callees_internal: Capped<ResolvedCallee>,
    pub callees_external: Capped<String>,
    /// How many of the called names only have definitions that the calls
    /// seldom mean.
    pub callees_by_name_only: usize,
    /// Imported code files over the size limit that hold an extern
    /// callee's name. Callee resolution does not parse them, so an extern
    /// callee may be defined there.
    pub callees_maybe_in: Vec<PathBuf>,
    pub callers: Capped<CallerMatch>,
    /// The callers were matched by the target's name, and the syntax of
    /// some of them does not name the target's holder (`o.run()` for
    /// `Engine::run`, `errors.New()` for a top-level `New` of package `m`),
    /// so they may call another definition of the name (see
    /// `scope::Holder::matched_by_name`).
    pub callers_matched_by_name: bool,
    pub siblings: Capped<SiblingEntry>,
    pub tests: Capped<TestMatch>,
    /// The tests were matched by the target's name in the same way as its
    /// callers (see `callers_matched_by_name`).
    pub tests_matched_by_name: bool,
    /// How many more calls of the target's name the imports of their files
    /// lead to another definition of it.
    pub calls_elsewhere: usize,
    /// How many lines use the target's name, when nothing calls it.
    pub named_on: usize,
    /// When the target is a thin wrapper (small body delegating to exactly one
    /// internal callee with no external callees), this holds that callee and
    /// its body. `None` otherwise.
    pub delegate_body: Option<(ResolvedCallee, Body)>,
    /// What the caller walk did not read although it names the target.
    pub skipped: Skipped,
}

/// Resolve the spec, then gather the structural neighborhood within `caps`.
///
/// Performs a single read and parse of the target file (via [`resolve`]),
/// reused for both outline + callee extraction. The
/// callers walk and the callees walk happen against the live filesystem —
/// they each carry their own TOCTOU window, but stitching them into one
/// bundle is bounded by the call duration and acceptable for an interactive
/// code-intelligence tool.
///
/// `walk` bounds both: a symbol target resolves among the files it visits,
/// and its callers and tests are found there. A `path:line` target is
/// relative to `walk.scope`.
fn gather(
    target_spec: &str,
    walk: Walk<'_>,
    bloom: &BloomFilterCache,
    caps: GrokCaps,
    config: &Config,
) -> Result<Answer, Error> {
    let Resolved {
        target,
        content,
        parsed,
    } = resolve(target_spec, walk, config)?;
    // The target's path may differ from canonical form (symlinks, `../`
    // segments), and the walks give canonical paths, by which a recursive call
    // is told and left out. Without one, it shows like any other.
    let canonical_target = canonical::path(&target.path).unwrap_or_else(|_| target.path.clone());

    let callees = parsed.as_ref().map_or_else(Callees::default, |parsed| {
        callees_of(&target, &canonical_target, parsed, bloom)
    });
    let holder = parsed.as_ref().and_then(|parsed| {
        scope::definition_holder_at(parsed, &target.path, target.lines.first(), &target.name)
    });
    let (calls, skipped) = find_calls(
        &target,
        &canonical_target,
        parsed.as_ref(),
        holder.as_ref(),
        walk,
        bloom,
        caps.callers,
    )?;
    let named_on = if calls.is_empty() {
        lines_naming(&target, &canonical_target, walk)?
    } else {
        0
    };
    let siblings = parsed.as_ref().map_or_else(Capped::default, |parsed| {
        collect_siblings(
            &outline_entries(parsed),
            &target,
            &spec(parsed.lang()).words,
            caps.siblings,
        )
    });

    let delegate_body = delegate_body(&target, &content, &callees, caps.body_lines);
    let body = Body::slice(&content, target.lines, caps.body_lines);
    let owner = match holder {
        Some(Holder::Owner(owner)) => Some(owner),
        _ => None,
    };
    let label = SymbolPath {
        owner,
        name: target.name.clone(),
    };
    let Calls {
        callers,
        tests,
        elsewhere,
    } = calls;

    Ok(Answer {
        target,
        label,
        body,
        callees_internal: Capped::first(callees.internal, caps.callees),
        callees_external: Capped::first(callees.external, caps.callees),
        callees_by_name_only: callees.by_name_only,
        callees_maybe_in: callees.maybe_in,
        callers_matched_by_name: callers.matched_by_name,
        callers: callers.listed(),
        siblings,
        tests_matched_by_name: tests.matched_by_name,
        tests: tests.listed(caps.tests),
        calls_elsewhere: elsewhere,
        named_on,
        delegate_body,
        skipped,
    })
}

/// What a target calls, all of it.
#[derive(Default)]
struct Callees {
    internal: Vec<ResolvedCallee>,
    /// The names that resolved to no definition.
    external: Vec<String>,
    /// See [`Answer::callees_by_name_only`].
    by_name_only: usize,
    /// See [`Answer::callees_maybe_in`].
    maybe_in: Vec<PathBuf>,
}

/// What the target in `parsed`, its file, calls, without its calls of itself.
fn callees_of(
    target: &ResolvedTarget,
    canonical_target: &Path,
    parsed: &Parsed,
    bloom: &BloomFilterCache,
) -> Callees {
    let found = resolve_callees(&target.path, parsed, target.lines, bloom);
    let mut internal = found.resolved;
    internal.retain(|callee| !is_self_definition(callee, canonical_target, target));
    Callees {
        internal,
        maybe_in: oversized_imports_holding(&target.path, parsed, &found.unresolved),
        external: found.unresolved,
        by_name_only: found.by_name_only,
    }
}

/// The callee a thin wrapper hands its work to, with its body: the only thing
/// the target calls, when the target is at most [`WRAPPER_MAX_BODY_LINES`]
/// long. `content` is the target's file, `callees` all that it calls.
fn delegate_body(
    target: &ResolvedTarget,
    content: &str,
    callees: &Callees,
    body_lines: usize,
) -> Option<(ResolvedCallee, Body)> {
    let [callee] = callees.internal.as_slice() else {
        return None;
    };
    let has_others = !callees.external.is_empty() || callees.by_name_only > 0;
    if target.lines.count() > WRAPPER_MAX_BODY_LINES || has_others {
        return None;
    }
    let content = read_delegate_content(
        &callee.file,
        &target.path,
        content,
        tilth_core::program::source::MAX_FILE_SIZE,
    )?;
    let body = Body::slice(&content, callee.lines, body_lines);
    Some((callee.clone(), body))
}

/// What calls a target.
#[derive(Default)]
struct Calls {
    callers: CallSites,
    tests: TestCalls,
    /// How many more their imports lead elsewhere.
    elsewhere: usize,
}

impl Calls {
    fn is_empty(&self) -> bool {
        self.callers.total + self.elsewhere == 0 && self.tests.by_test.is_empty()
    }

    /// Take in what else calls it, and keep `cap` call sites of the callers.
    fn merge(&mut self, other: Self, cap: usize) {
        self.callers.merge(other.callers, cap);
        self.tests.merge(other.tests);
        self.elsewhere += other.elsewhere;
    }
}

/// Find what calls the target, in one walk, and what that did not read
/// ([`Answer::skipped`]). Its callers and tests are found
/// by its bare name; its definition's `holder` tells which of them may call
/// another definition of the name, however the target was spelled. Keeps `cap`
/// call sites of the callers.
fn find_calls(
    target: &ResolvedTarget,
    canonical_target: &Path,
    parsed: Option<&Parsed>,
    holder: Option<&Holder>,
    walk: Walk<'_>,
    bloom: &BloomFilterCache,
    cap: usize,
) -> Result<(Calls, Skipped), Error> {
    let sought = Sought {
        names: &HashSet::from([target.name.clone()]),
        known: &HashSet::new(),
        owners_of: &HashSet::new(),
        limits: None,
        defined_in: &HashMap::from([(
            target.name.clone(),
            HashSet::from([canonical_target.to_path_buf()]),
        )]),
        before: parsed.map(|parsed| (canonical_target, parsed)),
    };
    let found: Mutex<HashMap<Lead, Calls>> = Mutex::new(HashMap::new());
    let (walked, leads) = find_callers(sought, walk, bloom, |sites, _| {
        let mut by_lead: HashMap<Lead, Calls> = HashMap::new();
        for (_, lead, site) in sites {
            if is_recursive_call_site(&site, canonical_target, target) {
                continue;
            }
            let file = by_lead.entry(lead).or_default();
            let by_name = holder.is_some_and(|h| h.matched_by_name(site.named_owner()));
            if site.is_of_a_test(walk.scope) {
                file.tests.add(site, by_name);
            } else {
                file.callers.add(site, by_name, cap);
            }
        }
        let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
        for (lead, file) in by_lead {
            found.entry(lead).or_default().merge(file, cap);
        }
    })?;
    let mut calls = Calls::default();
    for (lead, found) in found.into_inner().unwrap_or_else(PoisonError::into_inner) {
        if leads.lead_away(&target.name, &lead) {
            calls.elsewhere += found.callers.total + found.tests.total();
        } else {
            calls.merge(found, cap);
        }
    }
    let skipped = Skipped::by_calls(walked.skipped_large, walked.unread_sides);
    Ok((calls, skipped))
}

/// Call sites counted in full, with only the first ones kept, up to a cap:
/// each holds its file's text. They are spread across files: every file's
/// first call site, by path, before any file's second, so a few shown name as
/// many places as they can.
#[derive(Default)]
struct CallSites {
    total: usize,
    /// Some site's syntax does not name the target's holder.
    matched_by_name: bool,
    /// Each with its rank among the sites of its file. (rank, path, line) is a
    /// total order, so the ones kept do not depend on the order files arrive.
    kept: Vec<(usize, CallerMatch)>,
}

impl CallSites {
    /// Count `site`, the next by line in its file.
    fn add(&mut self, site: CallerMatch, matched_by_name: bool, cap: usize) {
        self.matched_by_name |= matched_by_name;
        if self.kept.len() < cap {
            self.kept.push((self.total, site));
        }
        self.total += 1;
    }

    /// Take in other sites, none of a file and lead it holds.
    fn merge(&mut self, file: Self, cap: usize) {
        self.total += file.total;
        self.matched_by_name |= file.matched_by_name;
        self.kept.extend(file.kept);
        self.kept.sort_by(|(rank_a, a), (rank_b, b)| {
            (rank_a, &a.path, a.line).cmp(&(rank_b, &b.path, b.line))
        });
        self.kept.truncate(cap);
    }

    /// The sites kept, and how many there are.
    fn listed(self) -> Capped<CallerMatch> {
        Capped {
            rows: self.kept.into_iter().map(|(_, site)| site).collect(),
            found: self.total,
        }
    }
}

/// The tests that call a target.
#[derive(Default)]
struct TestCalls {
    /// Some call's syntax does not name the target's holder.
    matched_by_name: bool,
    /// The line of the first call of each, by its file and name, and how many
    /// it makes.
    by_test: HashMap<(PathBuf, Caller), (u32, usize)>,
}

impl TestCalls {
    fn add(&mut self, site: CallerMatch, matched_by_name: bool) {
        self.matched_by_name |= matched_by_name;
        self.count((site.path, site.caller), site.line, 1);
    }

    fn count(&mut self, test: (PathBuf, Caller), line: u32, calls: usize) {
        let (first, total) = self.by_test.entry(test).or_insert((line, 0));
        *first = line.min(*first);
        *total += calls;
    }

    fn merge(&mut self, other: Self) {
        self.matched_by_name |= other.matched_by_name;
        for (test, (line, calls)) in other.by_test {
            self.count(test, line, calls);
        }
    }

    /// How many calls they make.
    fn total(&self) -> usize {
        self.by_test.values().map(|(_, calls)| calls).sum()
    }

    /// The first `cap` tests, and how many there are: every file's first test,
    /// by path, before any file's second, as [`CallSites`] spreads its sites.
    fn listed(self, cap: usize) -> Capped<TestMatch> {
        let tests = self.by_test.into_iter();
        let mut tests: Vec<TestMatch> = tests
            .map(|((path, name), (line, calls))| TestMatch {
                path,
                name,
                line,
                calls,
            })
            .collect();
        tests.sort_unstable_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
        let mut ranked: Vec<(usize, TestMatch)> = Vec::with_capacity(tests.len());
        for test in tests {
            let before = ranked.last().filter(|(_, last)| last.path == test.path);
            ranked.push((before.map_or(0, |(rank, _)| rank + 1), test));
        }
        ranked.sort_by_key(|(rank, _)| *rank);
        Capped::first(ranked.into_iter().map(|(_, test)| test).collect(), cap)
    }
}

/// The code files `parsed`, the text of `path`, imports that are over the
/// size limit and hold one of `names` as a word, each read once. Callee
/// resolution skips such files, so a callee they define resolves nowhere
/// and shows as extern.
fn oversized_imports_holding(path: &Path, parsed: &Parsed, names: &[String]) -> Vec<PathBuf> {
    if names.is_empty() {
        return Vec::new();
    }
    let words: Vec<&str> = names.iter().map(String::as_str).collect();
    tilth_core::resolve_related_files(path, parsed)
        .into_iter()
        .filter(|p| tilth_core::program::callers::oversized_code_holding(p, &words))
        .collect()
}

/// Is `callee` the target's own definition? (Recursive call resolved back to
/// the def we just looked up.) Same file + same start line uniquely identifies
/// the definition — function names alone aren't enough for languages that
/// allow overloading.
fn is_self_definition(
    callee: &ResolvedCallee,
    canonical_target: &Path,
    target: &ResolvedTarget,
) -> bool {
    callee.file == canonical_target && callee.lines.first() == target.lines.first()
}

/// Whether `line` of the file at `path` is one of the target's.
fn is_in(target: &ResolvedTarget, canonical_target: &Path, path: &Path, line: u32) -> bool {
    // The walker's paths keep the scope's spelling, which is the target's
    // own path when the scope sits behind a symlink.
    (path == canonical_target || path == target.path) && target.lines.holds(line)
}

/// How many lines hold the target's name, but for definitions of it and what
/// the target says of itself.
fn lines_naming(
    target: &ResolvedTarget,
    canonical_target: &Path,
    walk: Walk<'_>,
) -> Result<usize, Error> {
    let found = crate::search::symbol::search(&target.name, walk, None, false)?;
    let lines_in = |file: &FileMatches| {
        let lines = file.lines.iter();
        let own = lines.filter(|&&line| is_in(target, canonical_target, &file.path, line));
        own.count()
    };
    // One of them is its definition's.
    let own = found.places.iter().map(lines_in).sum::<usize>();
    Ok(found.usages.saturating_sub(own.saturating_sub(1)))
}

/// Is this caller match a recursive call from inside the target's own body?
/// Both the call site and the enclosing function must match the target.
fn is_recursive_call_site(
    m: &CallerMatch,
    canonical_target: &Path,
    target: &ResolvedTarget,
) -> bool {
    // Edge case: a legitimately distinct same-named call site nested inside the
    // target body (e.g. a recursive closure with the same name) would also be
    // filtered here. Acceptable tradeoff — true self-recursion is the common case.
    is_in(target, canonical_target, &m.path, m.line)
        && matches!(&m.caller, Caller::Definition(path) if path.name == target.name)
}

/// Collect siblings of the target: peer methods if the target is a method,
/// otherwise peer top-level definitions in the same file.
///
/// Skips imports/exports (noise) and the target itself. Functions and methods
/// come first, and an `impl`, which defines no name, last. The `cap` keeps
/// those that stand nearest to the target, listed as they stand in the file.
fn collect_siblings(
    entries: &[OutlineEntry],
    target: &ResolvedTarget,
    words: &OutlineWords,
    cap: usize,
) -> Capped<SiblingEntry> {
    let parent = entries.iter().find(|e| {
        e.children
            .iter()
            .any(|c| c.start_line == target.lines.first() && c.defines(&target.name))
    });

    let candidates = parent.map_or(entries, |p| p.children.as_slice());

    let mut siblings: Vec<&OutlineEntry> = candidates
        .iter()
        .filter(|e| !matches!(e.kind, OutlineKind::Import | OutlineKind::Export))
        .filter(|e| !(e.start_line == target.lines.first() && e.defines(&target.name)))
        .collect();
    let found = siblings.len();
    let by_kind = |e: &OutlineEntry| (e.kind != OutlineKind::Function, e.kind == OutlineKind::Impl);
    let at = target.lines.first();
    siblings.sort_by_key(|e| (by_kind(e), e.start_line.abs_diff(at)));
    siblings.truncate(cap);
    siblings.sort_by_key(|e| (by_kind(e), e.start_line));

    let label = |e: &OutlineEntry| {
        e.signature
            .clone()
            .unwrap_or_else(|| words.of(e.kind).into())
    };
    let rows = siblings.into_iter().map(|e| SiblingEntry {
        name: e.name.clone(),
        lines: e.lines(),
        label: label(e),
    });
    Capped {
        rows: rows.collect(),
        found,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{calls_by_name_note, elsewhere_note};
    use std::fmt::Write as _;
    use std::io::Write;
    use tilth_core::WalkConfig;
    use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;

    /// `answer`, found in `dir`, printed whole.
    fn whole(answer: &Answer, dir: &Path) -> String {
        let request = Request {
            scope: Scope::Dir(dir.to_path_buf()),
            ..fit::tests::request(u64::MAX)
        };
        print::print(answer, &request)
    }

    /// The outline's entry of an empty function, made into this one.
    fn make_entry(kind: OutlineKind, name: &str, start: u32, end: u32) -> OutlineEntry {
        let parsed = Parsed::new("fn f() {}\n".to_string(), Lang::Rust).unwrap();
        let mut entry = outline_entries(&parsed).remove(0);
        entry.kind = kind;
        entry.name = name.to_string();
        entry.start_line = start;
        entry.end_line = end;
        entry.signature = None;
        entry
    }

    // -- parse_target_spec -----------------------------------------------

    #[test]
    fn parse_spec_bare_symbol() {
        assert_eq!(
            parse_target_spec("parse_unified_diff"),
            TargetSpec::Symbol("parse_unified_diff".to_string())
        );
    }

    #[test]
    fn parse_spec_path_line() {
        assert_eq!(
            parse_target_spec("src/diff/parse.rs:7"),
            TargetSpec::PathLine {
                path: PathBuf::from("src/diff/parse.rs"),
                line: 7,
            }
        );
    }

    #[test]
    fn parse_spec_type_path_is_symbol() {
        // `Box::new` must not parse as path:line — the right side isn't numeric.
        assert_eq!(
            parse_target_spec("Box::new"),
            TargetSpec::Symbol("Box::new".to_string())
        );
    }

    #[test]
    fn parse_spec_numeric_suffix_without_path_separator_is_symbol() {
        // `Foo:42` with no slash or dot in the left side is treated as a symbol —
        // it's almost certainly a method call or unusual name, not a path.
        assert_eq!(
            parse_target_spec("Foo:42"),
            TargetSpec::Symbol("Foo:42".to_string())
        );
    }

    #[test]
    fn parse_spec_trailing_colon_no_digits_is_symbol() {
        assert_eq!(
            parse_target_spec("foo:"),
            TargetSpec::Symbol("foo:".to_string())
        );
    }

    #[test]
    fn parse_spec_dotted_path_line() {
        // No directory but contains `.` — still a path:line.
        assert_eq!(
            parse_target_spec("parse.rs:99"),
            TargetSpec::PathLine {
                path: PathBuf::from("parse.rs"),
                line: 99,
            }
        );
    }

    // -- qualified names ---------------------------------------------------

    fn grok_target(dir: &Path, spec: &str) -> Result<ResolvedTarget, Error> {
        let bloom = BloomFilterCache::default();
        gather(
            spec,
            Walk::new(dir, WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .map(|r| r.target)
    }

    /// Each resolve path hands the grok the `Parsed` it made, so one grok
    /// parses its target's file once. The walks that parse every file that
    /// names the target, for its callers and for a name's definition, each
    /// parse it once more (#487).
    #[test]
    fn a_grok_parses_its_target_file_once_beside_the_walks() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = "// a grok parses this once\npub fn helper() -> u32 { 1 }\npub fn start() -> u32 {\n    helper()\n}\n";
        write_fixture(tmp.path(), "engine.rs", engine);
        write_fixture(tmp.path(), "main.rs", "fn main() {\n    start();\n}\n");
        for (spec, walks) in [("start", 2), ("engine.rs:4", 1)] {
            let before = tilth_core::program::parses::of(engine);
            assert_eq!(grok_target(tmp.path(), spec).unwrap().name, "start");
            assert_eq!(
                tilth_core::program::parses::of(engine) - before,
                1 + walks,
                "{spec}"
            );
        }
    }

    #[test]
    fn grok_of_a_type_answers_with_the_type_and_not_its_constructor() {
        for (class_in, class, constructor_in, constructor) in [
            ("Bank.java", "class Bank {\n  Bank() {}\n}\n", "a.java", ""),
            ("Bank.cs", "class Bank {\n  Bank() {}\n}\n", "a.cs", ""),
            // A file at the top of the scope ranks above one deep in it.
            (
                "include/org/shop/money/v1/bank.hpp",
                "class Bank {\n  Bank();\n  Bank(int size) {}\n};\n",
                "bank.cpp",
                "Bank::Bank() {}\n",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            write_fixture(tmp.path(), class_in, class);
            write_fixture(tmp.path(), constructor_in, constructor);
            let target = grok_target(tmp.path(), "Bank").unwrap();
            assert_eq!(target.kind, OutlineKind::Class, "{class_in}");
        }
    }

    /// An operator, a destructor and an indexer have names no word search
    /// matches.
    #[test]
    fn grok_finds_a_member_named_by_a_keyword_or_a_sign() {
        let tmp = tempfile::tempdir().unwrap();
        let source = "class Money {\n  ~Money() {}\n  public static Money operator +(Money a, Money b) => a;\n  public static implicit operator int(Money m) => 1;\n  public int this[int at] => 1;\n}\n";
        write_fixture(tmp.path(), "Money.cs", source);
        for (name, line) in [
            ("~Money", 2),
            ("operator +", 3),
            ("operator int", 4),
            ("this", 5),
        ] {
            let target = grok_target(tmp.path(), name).unwrap();
            assert_eq!((target.name.as_str(), target.lines.first()), (name, line));
        }
    }

    /// A name declared beside others, or in a pattern, is the target, and the
    /// declaration it shares with them is no sibling of it.
    #[test]
    fn grok_answers_with_the_name_asked_for_among_several() {
        let tmp = tempfile::tempdir().unwrap();
        let source = "let a = 1, b = 2;\nconst {\n  left,\n  at: right,\n} = pair;\n";
        write_fixture(tmp.path(), "a.js", source);
        for (asked, name, line, sibling) in [
            ("b", "b", 1, "{ left, at: right }"),
            ("right", "right", 2, "a, b"),
            ("a.js:2", "left", 2, "a, b"),
        ] {
            let target = grok_target(tmp.path(), asked).unwrap();
            assert_eq!((target.name.as_str(), target.lines.first()), (name, line));
            let parsed = Parsed::new(source.to_string(), Lang::JavaScript).unwrap();
            let entries = outline_entries(&parsed);
            let siblings =
                collect_siblings(&entries, &target, &spec(Lang::JavaScript).words, 8).rows;
            let names: Vec<&str> = siblings.iter().map(|s| s.name.as_str()).collect();
            assert_eq!(names, [sibling], "{asked}");
        }
    }

    /// A type and its constructors share a name and are one answer. Another
    /// type of the name is a rival, and so are constructors to each other.
    #[test]
    fn a_constructor_does_not_make_its_type_ambiguous() {
        for (file, class, constructors) in [
            (
                "a.java",
                "class Bank {\n  Bank() {}\n  Bank(int size) {}\n}\n",
                "Bank.Bank",
            ),
            (
                "a.cs",
                "class Bank {\n  Bank() {}\n  Bank(int size) {}\n}\n",
                "Bank.Bank",
            ),
            (
                "a.cpp",
                "class Bank {\n  Bank() {}\n  Bank(int size) {}\n};\n",
                "Bank::Bank",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            write_fixture(tmp.path(), file, class);
            let others = |target| grok_target(tmp.path(), target).unwrap().other_def_count;
            assert_eq!(others("Bank"), 0, "{file}");
            assert_eq!(others(constructors), 1, "{file}");
            write_fixture(tmp.path(), &format!("other/{file}"), class);
            assert_eq!(others("Bank"), 1, "{file}");
        }
    }

    /// A qualified target resolves to the definition its owner holds, with
    /// either separator, and not to another owner's definition of the name.
    #[test]
    fn grok_resolves_a_qualified_name_by_its_owner() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "m.rs",
            "pub struct A;\npub struct B;\nimpl A {\n    pub fn run(&self) {}\n}\nimpl B {\n    pub fn run(&self) {}\n}\n",
        );
        write_fixture(
            tmp.path(),
            "q.ts",
            "class Target { foo() { return 1; } }\nclass Other { foo() { return 2; } }\n",
        );
        write_fixture(
            tmp.path(),
            "store.py",
            "class Store:\n    def get(self, key):\n        return key\n\nclass Cache:\n    def get(self, key):\n        return 1\n",
        );
        write_fixture(
            tmp.path(),
            "render.go",
            "package render\n\nfunc (r JSON) Render() error { return nil }\n\nfunc (r XML) Render() error { return nil }\n",
        );
        write_fixture(
            tmp.path(),
            "response.js",
            "req.get = function () {};\nres.get = res.header = function () {};\nView.prototype.draw = () => {};\n",
        );
        for (spec, file, line, name) in [
            ("B::run", "m.rs", 7, "run"),
            ("B.run", "m.rs", 7, "run"),
            ("A::run", "m.rs", 4, "run"),
            ("Other.foo", "q.ts", 2, "foo"),
            ("Target.foo", "q.ts", 1, "foo"),
            ("Cache.get", "store.py", 6, "get"),
            ("XML.Render", "render.go", 5, "Render"),
            ("res.get", "response.js", 2, "get"),
            ("res.header", "response.js", 2, "header"),
            ("View.draw", "response.js", 3, "draw"),
        ] {
            let target = grok_target(tmp.path(), spec).unwrap();
            assert_eq!(
                (
                    target.path.file_name().unwrap().to_str().unwrap(),
                    target.lines.first(),
                    target.name.as_str()
                ),
                (file, line, name),
                "{spec}"
            );
            assert_eq!(target.other_def_count, 0, "{spec} has one definition");
        }
    }

    /// A qualifier naming a package, a module or `Self`/`self`/`this` finds
    /// the definition by its name, as grok's bare-name retry did before
    /// #296, and an Elixir dotted module is found by its full name.
    #[test]
    fn grok_resolves_names_qualified_by_a_module_or_self() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "gin.go",
            "package gin\n\nfunc New() int {\n\treturn 1\n}\n",
        );
        write_fixture(
            tmp.path(),
            "runner.rs",
            "pub struct Runner;\nimpl Runner {\n    pub fn new() -> Self {\n        Runner\n    }\n    pub fn run(&self) {}\n}\n",
        );
        write_fixture(tmp.path(), "symbol.rs", "pub fn search() {}\n");
        write_fixture(
            tmp.path(),
            "accounts.ex",
            "defmodule MyApp.Accounts do\n  def get_user(id), do: id\nend\n",
        );
        for (spec, file, line) in [
            ("gin.New", "gin.go", 3),
            ("Self::new", "runner.rs", 3),
            ("self.run", "runner.rs", 6),
            ("crate::search::symbol::search", "symbol.rs", 1),
            ("MyApp.Accounts", "accounts.ex", 1),
            ("MyApp.Accounts.get_user", "accounts.ex", 2),
        ] {
            let target = grok_target(tmp.path(), spec).unwrap_or_else(|e| panic!("{spec}: {e}"));
            assert_eq!(
                (
                    target.path.file_name().unwrap().to_str().unwrap(),
                    target.lines.first()
                ),
                (file, line),
                "{spec}"
            );
        }
    }

    /// grok lists the callers of a name spelled with a trailing `!` or a
    /// non-ASCII letter, which the callers pre-filter once dropped (#375).
    #[test]
    fn grok_lists_the_callers_of_a_bang_or_non_ascii_name() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "order.rb",
            "class Order\n  def persist!\n    true\n  end\nend\n\norder.persist!\n",
        );
        write_fixture(
            tmp.path(),
            "uni.py",
            "def größe():\n    return 1\n\ndef main():\n    return größe()\n",
        );
        for (spec, line) in [("persist!", 7), ("größe", 5)] {
            let bloom = BloomFilterCache::default();
            let result = gather(
                spec,
                Walk::new(tmp.path(), WalkConfig::default()),
                &bloom,
                GrokCaps::default(),
                &Config::default(),
            )
            .unwrap_or_else(|e| panic!("{spec}: {e}"));
            let lines: Vec<u32> = result.callers.rows.iter().map(|m| m.line).collect();
            assert_eq!(lines, [line], "{spec}");
        }
    }

    /// A qualified target whose owner holds no definition of the name is not
    /// found, and the error names the definitions there are.
    #[test]
    fn grok_names_the_owners_when_the_qualifier_matches_none() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "m.rs",
            "pub struct A;\nimpl A {\n    pub fn run(&self) {}\n}\npub fn run() {}\n",
        );
        match grok_target(tmp.path(), "Gamma::run").unwrap_err() {
            Error::NotFound { path, suggestion } => {
                assert_eq!(path, PathBuf::from("Gamma::run"));
                assert_eq!(suggestion.as_deref(), Some("A::run (m.rs:3), run (m.rs:5)"));
            }
            other => panic!("expected NotFound, got {other}"),
        }
    }

    /// A name that only skipped files hold is not known to be missing, so
    /// the error names them.
    #[test]
    fn grok_names_the_skipped_files_that_hold_an_undefined_name() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let big = "// padding\n".repeat(limit / 10) + "fn far() {}\nfn run() {}\n";
        for (name, text) in [
            ("big.rs", big.as_str()),
            ("x.min.js", "function far(){}function packed(){}"),
            ("m.rs", "struct A;\nimpl A { fn run(&self) {} }\n"),
            // A usage defines nothing, so the minified file is still named.
            ("use.js", "packed();\n"),
        ] {
            write_fixture(tmp.path(), name, text);
        }
        let large =
            |name| format!("\n> 1 file over 500 KB contains `{name}` and was not searched: big.rs");
        let minified =
            |name| format!("\n> 1 minified file contains `{name}` and was not searched: x.min.js");
        for (target, notes) in [
            ("far", large("far") + &minified("far")),
            ("packed", minified("packed")),
            ("B::run", large("run") + "\ndid you mean: A::run (m.rs:2)"),
        ] {
            let error = grok_target(tmp.path(), target).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("not found in the files searched: {target}{notes}")
            );
            assert_eq!(error.exit(), crate::exit::Exit::Missing);
        }
        let error = grok_target(tmp.path(), "absent").unwrap_err();
        assert_eq!(error.to_string(), "not found: absent");
    }

    /// A definition on the side of a merge conflict that a parse leaves out
    /// is named, with the side's lines, by its name and by its place.
    #[test]
    fn grok_names_the_unread_side_of_a_conflict_that_holds_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        // The second conflict's `theirs` stands in no definition of ours.
        let text = format!(
            "{UNREAD_THEIRS_FIXTURE}<<<<<<< HEAD\n=======\nfn alone() {{}}\n>>>>>>> topic\n"
        );
        let path = write_fixture(tmp.path(), "m.rs", &text);
        let note = |name, lines| {
            format!(
                "\n> 1 side of a merge conflict holds a definition of `{name}` \
                 and was not read: m.rs:{lines}"
            )
        };
        let refusal = |target| grok_target(tmp.path(), target).unwrap_err().to_string();
        assert_eq!(
            refusal("theirs"),
            "not found in the files searched: theirs".to_owned() + &note("theirs", "7-8")
        );
        let path = shown::path(&path);
        assert_eq!(
            refusal("m.rs:13"),
            format!("no definition encloses line 13 of {path}") + &note("alone", "13")
        );
    }

    /// The target is found, and the side left out defines it too.
    #[test]
    fn grok_names_the_unread_side_that_defines_the_target_again() {
        let tmp = tempfile::tempdir().unwrap();
        let text = "<<<<<<< HEAD\nfn a(x: u8) {\n=======\nfn a(x: u16) {\n>>>>>>> topic\n    x;\n}\n\nfn b() {}\n";
        write_fixture(tmp.path(), "m.rs", text);
        let grok = |target: &str| {
            let request = Request {
                target: target.to_owned(),
                scope: Scope::Dir(tmp.path().to_path_buf()),
                ..fit::tests::request(1)
            };
            let config = Config::default();
            grok(&request, &BloomFilterCache::new(), config.walk, &config).unwrap()
        };
        let note = "\n> 1 side of a merge conflict holds a definition of `a` \
                    and was not read: m.rs:4\n";
        for target in ["a", "m.rs:4", "m.rs:6"] {
            let out = grok(target);
            assert!(
                out.starts_with(&format!("# grok: a [m.rs:2]\n{note}")),
                "{out}"
            );
        }
        for target in ["b", "m.rs:2"] {
            let out = grok(target);
            assert!(!out.contains("conflict"), "{out}");
        }
    }

    /// A conflict in the file of a target it does not define adds nothing.
    #[test]
    fn grok_says_nothing_of_a_conflict_that_does_not_define_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "m.rs", UNREAD_THEIRS_FIXTURE);
        for (target, line) in [("shared", 1), ("ours", 4), ("m.rs:1", 1), ("m.rs:5", 4)] {
            let found = grok_target(tmp.path(), target).unwrap();
            assert_eq!(found.lines.first(), line, "{target}");
            assert!(found.unread_sides.is_empty(), "{target}");
        }
        let error = grok_target(tmp.path(), "m.rs:2").unwrap_err();
        assert!(!error.to_string().contains("conflict"), "{error}");
    }

    /// `path:line` on a decorator or attribute line resolves to the
    /// definition it decorates, not to the class or module around it.
    #[test]
    fn grok_path_line_on_a_decorator_resolves_to_the_decorated_definition() {
        let tmp = tempfile::tempdir().unwrap();
        let ts = write_fixture(
            tmp.path(),
            "service.ts",
            "@Injectable()\nclass Service {\n  @First()\n  @Second()\n  method() {\n    return 1;\n  }\n}\n",
        );
        let py = write_fixture(
            tmp.path(),
            "s.py",
            "class S:\n    @property\n    @other\n    def run(self):\n        return 1\n",
        );
        let rs = write_fixture(
            tmp.path(),
            "t.rs",
            "mod t {\n    #[test]\n    #[ignore]\n    fn case() {\n        go();\n    }\n}\n",
        );
        for (path, line, name) in [
            (&ts, 1, "Service"),
            (&ts, 3, "method"),
            (&ts, 4, "method"),
            (&py, 2, "run"),
            (&py, 3, "run"),
            (&rs, 2, "case"),
            (&rs, 3, "case"),
        ] {
            let Resolved { target, .. } =
                resolve_by_path_line(path, line, Config::default().full_size_cap).unwrap();
            assert_eq!(target.name, name, "{path:?}:{line}");
        }
    }

    /// A recursive method call is the method calling itself, not a caller,
    /// though its label carries the owner (`Walker.walk`).
    #[test]
    fn grok_does_not_list_a_recursive_method_as_its_own_caller() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "w.ts",
            "class Walker {\n  walk(n: number): number {\n    return n ? this.walk(n - 1) : 0;\n  }\n}\n\
             export function start(w: Walker) { return w.walk(3); }\n",
        );
        let bloom = BloomFilterCache::default();
        let result = gather(
            "Walker.walk",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        let callers: Vec<String> = result
            .callers
            .rows
            .iter()
            .map(|c| c.caller.to_string())
            .collect();
        assert_eq!(callers, ["start"]);
        assert_eq!(result.callers.found, 1);
    }

    /// The review's `fxC` fixture: `Engine` and `Other` both define `run`,
    /// `drive` calls `e.run() + o.run()`, and `Engine::run` calls
    /// `self.step()` and `Self::helper()`. `Cache.get` is called once on a
    /// plain argument, `d.get("b")`.
    fn fx_c(dir: &Path) {
        write_fixture(
            dir,
            "src/engine.rs",
            "pub struct Engine { n: u32 }\n\nimpl Engine {\n    \
             pub fn new() -> Self { Engine { n: 0 } }\n    \
             pub fn run(&self) -> u32 { self.step() + Self::helper() }\n    \
             fn step(&self) -> u32 { self.n }\n    fn helper() -> u32 { 1 }\n}\n\n\
             pub struct Other;\nimpl Other {\n    pub fn new() -> Self { Other }\n    \
             pub fn run(&self) -> u32 { 2 }\n}\n\npub fn drive() -> u32 {\n    \
             let e = Engine::new();\n    let o = Other::new();\n    e.run() + o.run()\n}\n",
        );
        write_fixture(
            dir,
            "py/svc.py",
            "class Cache:\n    def get(self, key):\n        return self._store.get(key)\n\n    \
             def expensive(self, key):\n        return self.get(key)\n\n\
             def use(d):\n    c = Cache()\n    return c.get(\"a\"), d.get(\"b\")\n",
        );
    }

    fn grok_fx_c(dir: &Path, spec: &str) -> Answer {
        let bloom = BloomFilterCache::default();
        gather(
            spec,
            Walk::new(dir, WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap_or_else(|e| panic!("{spec}: {e}"))
    }

    /// Callers are found by the target's name. When the syntax of a call
    /// does not name the target's owner, the call may be another owner's,
    /// and the result says so. A call through `self` or `Self` inside the
    /// owner's own methods, or through the owner's name, names it.
    #[test]
    fn grok_says_when_its_callers_were_matched_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        fx_c(tmp.path());
        for (spec, total, by_name) in [
            ("Engine::run", 2, true),
            ("run", 2, true),
            ("src/engine.rs:5", 2, true),
            ("Cache.get", 3, true),
            ("Engine::new", 2, true),
            ("step", 1, false),
            ("Engine::helper", 1, false),
            ("Cache.expensive", 0, false),
            ("drive", 0, false),
        ] {
            let result = grok_fx_c(tmp.path(), spec);
            assert_eq!(
                (result.callers.found, result.callers_matched_by_name),
                (total, by_name),
                "{spec}"
            );
        }
    }

    /// The callers heading carries the note when the callers were matched by
    /// name, and only then.
    #[test]
    fn print_notes_callers_matched_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        fx_c(tmp.path());
        let note = calls_by_name_note("run");
        let out = whole(&grok_fx_c(tmp.path(), "Engine::run"), tmp.path());
        assert!(
            out.contains(&format!("## callers (2)\n{note}\n  src/engine.rs\n")),
            "{out}"
        );
        let out = whole(&grok_fx_c(tmp.path(), "step"), tmp.path());
        assert!(out.contains("## callers (1)\n  src/engine.rs\n"), "{out}");
        assert!(!out.contains("By name:"), "{out}");
    }

    /// The issue's fixture: `Engine` and `Other` both define `run`, and the
    /// one test calls `o.run()` on an `Other`.
    fn engine_and_other_tests(dir: &Path) {
        write_fixture(
            dir,
            "src/lib.rs",
            "pub struct Engine;\nimpl Engine { pub fn run(&self) -> u32 { 1 } }\n\
             pub struct Other;\nimpl Other { pub fn run(&self) -> u32 { 2 } }\n\
             pub fn step() -> u32 { 3 }\n",
        );
        write_fixture(
            dir,
            "tests/t.rs",
            "use demo::{step, Other};\n#[test]\nfn t() { let o = Other; assert_eq!(o.run(), 2); }\n\
             #[test]\nfn s() { assert_eq!(step(), 3); }\n",
        );
    }

    /// Tests are found by the target's name, like its callers, and the same
    /// rule says when one of them may call another owner's definition.
    #[test]
    fn grok_says_when_its_tests_were_matched_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        engine_and_other_tests(tmp.path());
        for (spec, total, by_name) in [("Engine::run", 1, true), ("step", 1, false)] {
            let result = grok_fx_c(tmp.path(), spec);
            assert_eq!(
                (result.tests.found, result.tests_matched_by_name),
                (total, by_name),
                "{spec}"
            );
        }
    }

    /// The tests heading carries the note when the tests were matched by
    /// name, and only then.
    #[test]
    fn print_notes_tests_matched_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        engine_and_other_tests(tmp.path());
        let note = calls_by_name_note("run");
        let out = whole(&grok_fx_c(tmp.path(), "Engine::run"), tmp.path());
        assert!(out.contains(&format!("## tests (1)\n{note}\nt ")), "{out}");
        let out = whole(&grok_fx_c(tmp.path(), "step"), tmp.path());
        assert!(out.contains("## tests (1)\ns "), "{out}");
        assert!(!out.contains("By name:"), "{out}");
    }

    /// A top-level function is called by its bare name or through its
    /// module. A count that holds `c.New()`, a call on a value, says it was
    /// matched by name; `m.Make()` from another package names this one by
    /// its package clause, though neither the file nor its directory is
    /// called `m`.
    #[test]
    fn grok_says_when_a_top_level_functions_callers_were_matched_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "lib/core.go",
            "package m\n\nfunc New() int { return 1 }\n\n\
             func use(c Maker) int { return c.New() }\n\nfunc Make() int { return 2 }\n",
        );
        write_fixture(
            tmp.path(),
            "app/main.go",
            "package main\n\nimport \"example.com/demo/lib\"\n\nfunc main() { _ = m.Make() }\n",
        );
        write_fixture(
            tmp.path(),
            "lib/extra.go",
            "package m\n\nfunc twice() int { return Make() + Make() }\n",
        );
        for (spec, total, by_name) in [("New", 1, true), ("Make", 3, false)] {
            let result = grok_fx_c(tmp.path(), spec);
            assert_eq!(
                (result.callers.found, result.callers_matched_by_name),
                (total, by_name),
                "{spec}"
            );
        }
    }

    /// `errors.New()` and `require.New()` call the `New` of the package their
    /// file imports, so the target's lists hold neither and one line counts
    /// both. `m.New()` is imported too, and is the target.
    #[test]
    fn grok_leaves_out_and_counts_the_calls_an_import_leads_elsewhere() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "go.mod", "module example.com/demo\n");
        write_fixture(
            tmp.path(),
            "m/core.go",
            "package m\n\nimport \"errors\"\n\nfunc New() int { return 1 }\n\n\
             func use() error { return errors.New(\"x\") }\n",
        );
        write_fixture(
            tmp.path(),
            "app/main.go",
            "package main\n\nimport \"example.com/demo/m\"\n\nfunc main() { _ = m.New() }\n",
        );
        write_fixture(
            tmp.path(),
            "m/core_test.go",
            "package m\n\nimport \"github.com/a/require\"\n\n\
             func TestNew(t *testing.T) { require.New(t); New() }\n",
        );
        let result = grok_fx_c(tmp.path(), "New");
        assert_eq!(
            (result.callers.found, result.callers_matched_by_name),
            (1, false)
        );
        assert_eq!(
            (result.tests.found, result.tests_matched_by_name),
            (1, false)
        );
        let out = whole(&result, tmp.path());
        let note = elsewhere_note(2, ["New"]).unwrap();
        assert!(
            out.contains(&format!("## callers (1)\n> {note}\n  app/main.go\n")),
            "{out}"
        );
    }

    /// A merge conflict is parsed on one side alone, and the other may call.
    #[test]
    fn grok_names_the_unread_side_of_a_conflict_that_calls_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "c.rs", UNREAD_THEIRS_FIXTURE);
        let out = whole(&grok_fx_c(tmp.path(), "shared"), tmp.path());
        let note =
            "> 1 side of a merge conflict holds a call of `shared` and was not read: c.rs:7-8\n";
        assert!(
            out.contains("## callers (1)\n") && out.contains(note),
            "{out}"
        );
    }

    /// A test that calls the target often is one test, so the cap counts
    /// tests: every file's first before any file's second.
    #[test]
    fn grok_lists_a_test_once_with_its_count_of_calls() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "lib.py", "def target():\n    return 1\n");
        let mut many = String::from("from lib import target\n");
        for i in 0..9 {
            let _ = write!(many, "\ndef test_{i}():\n    target()\n    target()\n");
        }
        write_fixture(tmp.path(), "test_a.py", &many);
        let one = "from lib import target\n\ndef test_b():\n    target()\n";
        write_fixture(tmp.path(), "test_b.py", one);
        let result = grok_fx_c(tmp.path(), "target");
        assert_eq!((result.tests.rows.len(), result.tests.found), (8, 10));
        let out = whole(&result, tmp.path());
        assert!(out.contains("## tests (8 of 10)\n"), "{out}");
        assert!(out.contains("test_a.py:4 ×2\n"), "{out}");
        assert!(out.contains("test_b.py:4\n"), "{out}");
    }

    /// A function that is only passed on has no call, and lines that name it.
    /// The lines of the function itself are not among them.
    #[test]
    fn grok_says_when_a_name_has_uses_but_no_call() {
        let tmp = tempfile::tempdir().unwrap();
        let source = "function handler(n) { return n && handler(n - 1); }\n\
                      function other() {}\nfunction called() {}\ncalled();\n\
                      app.get(\"/\", handler);\n";
        write_fixture(tmp.path(), "a.js", source);
        let note = "## callers (0)\n> No call found. 1 other line names `handler`, ";
        for (target, is_said) in [("handler", true), ("other", false), ("called", false)] {
            let out = whole(&grok_fx_c(tmp.path(), target), tmp.path());
            assert_eq!(out.contains("No call found"), is_said, "{out}");
            assert_eq!(out.contains(note), is_said, "{out}");
        }
    }

    /// The header is a label that names the target alone, as a caller's does.
    #[test]
    fn the_header_names_the_type_that_holds_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let source = "class Shape {\n public:\n  int area() const { return 1; }\n};\n\
                      int free_one() { return 2; }\n";
        write_fixture(tmp.path(), "a.h", source);
        for (target, header) in [
            ("a.h:3", "# grok: Shape.area [a.h:3]\n"),
            ("area", "# grok: Shape.area [a.h:3]\n"),
            ("free_one", "# grok: free_one [a.h:5]\n"),
        ] {
            let out = whole(&grok_fx_c(tmp.path(), target), tmp.path());
            assert!(out.starts_with(header), "{out}");
        }
    }

    /// Many callers in test files fill the tests section; the callers section
    /// still lists the production callers.
    #[test]
    fn grok_keeps_its_callers_when_test_callers_outnumber_them() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "src/lib.rs",
            "pub fn target_fn() -> u32 { 1 }\n",
        );
        let mut prod = String::new();
        for i in 0..75 {
            let _ = writeln!(prod, "pub fn c{i}() -> u32 {{ target_fn() }}");
        }
        write_fixture(tmp.path(), "src/callers.rs", &prod);
        let mut tests = String::new();
        for i in 0..65 {
            let _ = writeln!(
                tests,
                "#[test]\nfn t{i}() {{ assert_eq!(target_fn(), 1); }}"
            );
        }
        write_fixture(tmp.path(), "src/cases_test.rs", &tests);
        let bloom = BloomFilterCache::default();
        let result = gather(
            "target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        assert_eq!((result.callers.rows.len(), result.callers.found), (5, 75));
        assert_eq!((result.tests.rows.len(), result.tests.found), (8, 65));
        let text = whole(&result, tmp.path());
        assert!(text.contains("## callers (5 of 75)"), "{text}");
        assert!(text.contains("## tests (8 of 65)"), "{text}");
    }

    // -- find_entry_at_line ----------------------------------------------

    #[test]
    fn line_lookup_finds_top_level_entry() {
        let entries = vec![
            make_entry(OutlineKind::Function, "foo", 10, 20),
            make_entry(OutlineKind::Function, "bar", 30, 40),
        ];
        let hit = find_entry_at_line(&entries, 15).expect("expected entry at line 15");
        assert_eq!(hit.name, "foo");
    }

    #[test]
    fn line_lookup_prefers_deepest_match() {
        let mut class = make_entry(OutlineKind::Class, "MyClass", 1, 50);
        class
            .children
            .push(make_entry(OutlineKind::Function, "method", 10, 25));
        let entries = vec![class];
        let hit = find_entry_at_line(&entries, 12).expect("expected method match");
        assert_eq!(hit.name, "method", "should pick child over parent");
    }

    #[test]
    fn line_lookup_returns_parent_when_no_child_match() {
        let mut class = make_entry(OutlineKind::Class, "MyClass", 1, 50);
        class
            .children
            .push(make_entry(OutlineKind::Function, "method", 10, 25));
        let entries = vec![class];
        let hit = find_entry_at_line(&entries, 30).expect("expected class match");
        assert_eq!(hit.name, "MyClass");
    }

    #[test]
    fn line_lookup_miss_returns_none() {
        let entries = vec![make_entry(OutlineKind::Function, "foo", 10, 20)];
        assert!(find_entry_at_line(&entries, 100).is_none());
    }

    // -- find_by_start_line ----------------------------------------------

    #[test]
    fn start_line_lookup_matches_exact_start() {
        let mut class = make_entry(OutlineKind::Class, "Outer", 1, 50);
        class
            .children
            .push(make_entry(OutlineKind::Function, "inner", 10, 25));
        let entries = vec![class];
        let hit = find_by_start_line(&entries, 10).expect("expected inner");
        assert_eq!(hit.name, "inner");
    }

    #[test]
    fn start_line_lookup_no_match_returns_none() {
        let entries = vec![make_entry(OutlineKind::Function, "foo", 10, 20)];
        assert!(find_by_start_line(&entries, 11).is_none());
    }

    // -- resolve_by_path_line — integration via tempdir ------------------

    fn write_fixture(dir: &Path, rel: &str, body: &str) -> PathBuf {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        path
    }

    /// A Markdown heading that names the symbol counts as a definition in
    /// search, but it is no rival for grok to pick: only code definitions
    /// make the target ambiguous.
    #[test]
    fn doc_headings_do_not_make_a_target_ambiguous() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "lib.rs",
            "pub fn render_page() -> u32 {\n    1\n}\n",
        );
        write_fixture(
            tmp.path(),
            "README.md",
            "# Docs\n\n## render_page\n\nText.\n",
        );
        write_fixture(
            tmp.path(),
            "GUIDE.md",
            "# More\n\n## render_page\n\nMore.\n",
        );
        let target = grok_target(tmp.path(), "render_page").unwrap();
        assert_eq!(target.other_def_count, 0);
        write_fixture(
            tmp.path(),
            "other.rs",
            "pub fn render_page() -> u32 {\n    2\n}\n",
        );
        let target = grok_target(tmp.path(), "render_page").unwrap();
        assert_eq!(target.other_def_count, 1);
    }

    #[test]
    fn resolve_by_path_line_finds_enclosing_function() {
        let tmp = tempfile::tempdir().unwrap();
        let body = "fn alpha() {\n    let x = 1;\n}\n\nfn beta() {\n    let y = 2;\n}\n";
        let path = write_fixture(tmp.path(), "src/a.rs", body);

        let Resolved {
            target,
            content,
            parsed,
        } = resolve_by_path_line(&path, 2, Config::default().full_size_cap).unwrap();
        assert_eq!(target.name, "alpha");
        assert_eq!(target.kind, OutlineKind::Function);
        assert_eq!(target.lines.first(), 1);
        assert_eq!(target.other_def_count, 0);
        assert!(
            content.contains("fn alpha"),
            "content should be the file body"
        );
        let parsed = parsed.unwrap();
        assert_eq!(
            (parsed.text(), parsed.lang()),
            (content.as_str(), Lang::Rust)
        );
    }

    #[test]
    fn resolve_by_path_line_returns_not_found_outside_any_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let body = "fn alpha() {}\n";
        let path = write_fixture(tmp.path(), "src/a.rs", body);
        let err = resolve_by_path_line(&path, 99, Config::default().full_size_cap).unwrap_err();
        assert!(matches!(err, Error::NoDefinitionAt { line: 99, .. }));
    }

    #[test]
    fn resolve_by_path_line_rejects_non_code_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_fixture(tmp.path(), "notes.txt", "hello\n");
        let err = resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap_err();
        assert!(matches!(err, Error::InvalidQuery { .. }));
    }

    #[test]
    fn resolve_by_path_line_missing_file_is_not_found() {
        // Missing-file wins over every content judgement — including for
        // non-code extensions, where a typo'd path must not be reported as
        // "not a code file".
        let tmp = tempfile::tempdir().unwrap();
        for missing in ["nope.rs", "nope.md"] {
            let path = tmp.path().join(missing);
            let err = resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap_err();
            assert!(
                matches!(err, Error::NotFound { .. }),
                "{missing}: expected NotFound, got {err}"
            );
        }
    }

    #[test]
    fn resolve_by_path_line_refuses_binary_code_file_by_design() {
        // NUL bytes are valid UTF-8 — the old strict read grokked this file
        // happily, so this refusal is a deliberate change, not a bug fix.
        // Strict read_to_string doubled as an accidental DoS guard (garbage
        // is almost never valid UTF-8, so it errored instantly); decoding
        // lossily removes that guard (measured: 6.7s / 1.07GB peak RSS on a
        // 5MB garbage .rs). The binary probe and the size cap replace it
        // with explicit, recoverable refusals.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("tainted.rs");
        fs::write(&path, b"fn alpha() {}\n\x00\x01\x02").unwrap();
        let err = resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap_err();
        match err {
            Error::InvalidQuery { reason, .. } => {
                assert_eq!(
                    reason.to_string(),
                    "binary or non-text file (null bytes in first 512B) — grok needs source; \
                     use tilth_search \"<symbol>\" for matches in this file"
                );
            }
            other => panic!("expected InvalidQuery, got {other}"),
        }
    }

    #[test]
    fn resolve_by_path_line_reads_non_utf8_code_file_lossily() {
        // Invalid UTF-8, no null byte — the read path shows this as text, so
        // grok must outline it lossily rather than error.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("latin1.rs");
        fs::write(&path, b"fn alpha() {} // caf\xff\n").unwrap();
        let Resolved { target, parsed, .. } =
            resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap();
        assert_eq!(target.name, "alpha");
        assert_eq!(parsed.unwrap().lang(), Lang::Rust);
    }

    #[test]
    fn resolve_by_path_line_refuses_over_cap_code_file() {
        // The binary probe only inspects the first 512B, so a clean head
        // followed by megabytes of garbage slips past it into the lossy
        // decode and the outline parser. The size cap must refuse first.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cleanhead_garbage.rs");
        let mut body = Vec::with_capacity(3_000_512);
        body.extend_from_slice(b"fn cleanhead_alpha() { let x = 1; }\n");
        body.resize(512, b'a');
        let mut state: u32 = 0x9e37_79b9;
        body.extend((0..3_000_000).map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        }));
        fs::write(&path, &body).unwrap();
        let err = resolve_by_path_line(&path, 1, Config::default().full_size_cap).unwrap_err();
        match err {
            Error::InvalidQuery { reason, .. } => {
                let reason = reason.to_string();
                assert!(
                    reason.contains("too large"),
                    "expected size refusal: {reason}"
                );
                assert!(
                    reason.contains("tilth_search"),
                    "refusal must point at recovery: {reason}"
                );
            }
            other => panic!("expected InvalidQuery, got {other}"),
        }
    }

    // -- resolve_target — full spec dispatch -----------------------------

    #[test]
    fn resolve_target_dispatches_path_line() {
        let tmp = tempfile::tempdir().unwrap();
        let body = "fn one() {}\n\nfn two() {\n    let x = 1;\n}\n";
        write_fixture(tmp.path(), "src/a.rs", body);

        // Relative path is joined with scope.
        let Resolved { target, .. } = resolve(
            "src/a.rs:3",
            Walk::new(tmp.path(), WalkConfig::default()),
            &Config::default(),
        )
        .unwrap();
        assert_eq!(target.name, "two");
    }

    #[test]
    fn resolve_by_name_refusal_names_the_query_not_the_path() {
        // The refusal fires inside enrich_from_outline after the symbol search
        // already resolved a path; the error must still name what the user
        // asked for, not the file the search walked to. A doc heading is the
        // one definition here, and grok refuses a file that is not code.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("notes.md");
        fs::write(&path, "# alpha\ntext\n").unwrap();
        let err = resolve_by_name(
            "alpha",
            Walk::new(tmp.path(), WalkConfig::default()),
            &Config::default(),
        )
        .unwrap_err();
        match err {
            Error::InvalidQuery { query, .. } => assert_eq!(query, "alpha"),
            other => panic!("expected InvalidQuery, got {other}"),
        }
    }

    // -- collect_siblings ------------------------------------------------

    fn target_in_file(name: &str, start: u32, end: u32, path: &str) -> ResolvedTarget {
        ResolvedTarget {
            name: name.to_string(),
            path: PathBuf::from(path),
            lines: LineRange::new(start, end).unwrap(),
            kind: OutlineKind::Function,
            signature: None,
            doc: None,
            other_def_count: 0,
            unread_sides: Vec::new(),
        }
    }

    #[test]
    fn siblings_top_level_skips_target_and_imports() {
        let entries = vec![
            make_entry(OutlineKind::Import, "std::fs", 1, 1),
            make_entry(OutlineKind::Function, "target", 5, 10),
            make_entry(OutlineKind::Function, "alpha", 12, 15),
            make_entry(OutlineKind::Function, "beta", 17, 20),
        ];
        let target = target_in_file("target", 5, 10, "src/a.rs");
        let sibs = collect_siblings(&entries, &target, &spec(Lang::Python).words, 8).rows;
        let names: Vec<&str> = sibs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    #[test]
    fn siblings_methods_uses_parent_children() {
        let mut class = make_entry(OutlineKind::Class, "MyStruct", 1, 50);
        class
            .children
            .push(make_entry(OutlineKind::Function, "target", 5, 10));
        class
            .children
            .push(make_entry(OutlineKind::Function, "peer_a", 12, 15));
        class
            .children
            .push(make_entry(OutlineKind::Function, "peer_b", 17, 20));
        let entries = vec![
            class,
            make_entry(OutlineKind::Function, "unrelated_top_level", 60, 65),
        ];
        let target = target_in_file("target", 5, 10, "src/a.rs");
        let sibs = collect_siblings(&entries, &target, &spec(Lang::Python).words, 8).rows;
        let names: Vec<&str> = sibs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["peer_a", "peer_b"],
            "should pick parent children, not top-level"
        );
    }

    #[test]
    fn siblings_functions_before_fields() {
        let entries = vec![
            make_entry(OutlineKind::Function, "target", 5, 10),
            make_entry(OutlineKind::Variable, "field_a", 12, 12),
            make_entry(OutlineKind::Function, "peer", 14, 18),
            make_entry(OutlineKind::Module, "inner", 20, 22),
            make_entry(OutlineKind::Property, "size", 24, 24),
        ];
        let target = target_in_file("target", 5, 10, "src/a.rs");
        let sibs = collect_siblings(&entries, &target, &spec(Lang::Python).words, 8).rows;
        let kinds: Vec<&str> = sibs.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            kinds,
            vec!["fn", "var", "mod", "prop"],
            "functions sort first, and each has its word"
        );
    }

    /// The list is cut from its end, so blocks of a type listed already must
    /// not take the place of another definition.
    #[test]
    fn siblings_that_define_a_name_come_before_impls() {
        let entries = vec![
            make_entry(OutlineKind::Function, "target", 5, 10),
            make_entry(OutlineKind::Impl, "Config", 12, 14),
            make_entry(OutlineKind::Struct, "Searcher", 16, 18),
        ];
        let target = target_in_file("target", 5, 10, "src/a.rs");
        let sibs = collect_siblings(&entries, &target, &spec(Lang::Rust).words, 8).rows;
        let names: Vec<&str> = sibs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Searcher", "Config"]);
    }

    /// A header of many macros does not fill the list with them: the cap
    /// keeps the functions beside the target, as they stand in the file.
    #[test]
    fn siblings_past_the_cap_are_those_farthest_from_the_target() {
        let at = |name, line| make_entry(OutlineKind::Function, name, line, line);
        let entries = [
            at("ALPHA", 1),
            at("BETA", 2),
            at("before", 9),
            at("target", 10),
            at("after", 11),
            at("later", 13),
            at("last", 90),
        ];
        let target = target_in_file("target", 10, 10, "a.h");
        let siblings = collect_siblings(&entries, &target, &spec(Lang::Cpp).words, 3);
        let names: Vec<&str> = siblings.rows.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            (names, siblings.found),
            (vec!["before", "after", "later"], 6)
        );
    }

    // -- grok end-to-end integration ------------------------------------

    #[test]
    fn grok_assembles_callees_callers_siblings_tests() {
        let tmp = tempfile::tempdir().unwrap();

        // Target file: defines `target_fn` which calls a helper, plus one sibling.
        let lib = "\
pub fn helper() -> u32 { 1 }

pub fn sibling_fn() {}

pub fn target_fn() {
    let _ = helper();
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);

        // Caller file: calls target_fn from a prod function.
        let caller = "\
use crate::target_fn;

pub fn caller_fn() {
    target_fn();
}
";
        write_fixture(tmp.path(), "src/caller.rs", caller);

        // Test file: calls target_fn from a test function.
        let tests = "\
use crate::target_fn;

#[test]
fn test_calls_target() {
    target_fn();
}
";
        write_fixture(tmp.path(), "src/lib.test.rs", tests);

        let bloom = BloomFilterCache::default();
        let result = gather(
            "target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();

        assert_eq!(result.target.name, "target_fn");
        assert_eq!(result.target.kind, OutlineKind::Function);

        let callee_names: Vec<&str> = result
            .callees_internal
            .rows
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(
            callee_names.contains(&"helper"),
            "expected helper in callees, got {callee_names:?}"
        );

        let caller_names: Vec<String> = result
            .callers
            .rows
            .iter()
            .map(|c| c.caller.to_string())
            .collect();
        assert!(
            caller_names.iter().any(|n| n == "caller_fn"),
            "expected caller_fn in callers, got {caller_names:?}"
        );

        let sibling_names: Vec<&str> = result
            .siblings
            .rows
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            sibling_names.contains(&"sibling_fn"),
            "expected sibling_fn in siblings, got {sibling_names:?}"
        );
        assert!(
            !sibling_names.contains(&"target_fn"),
            "target should not list itself as a sibling"
        );

        let test_names: Vec<String> = result
            .tests
            .rows
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(
            test_names.iter().any(|n| n == "test_calls_target"),
            "expected test_calls_target in tests, got {test_names:?}"
        );

        // Tests and callers must not overlap.
        let caller_paths: HashSet<&Path> = result
            .callers
            .rows
            .iter()
            .map(|c| c.path.as_path())
            .collect();
        for t in &result.tests.rows {
            assert!(
                !caller_paths.contains(t.path.as_path()),
                "test file leaked into callers section"
            );
        }
    }

    /// Rust calls inside macro arguments are call sites. tree-sitter-rust parses
    /// a macro's arguments as an opaque `token_tree`, so `assert!(target_fn())`
    /// held no `call_expression` and the caller went unreported.
    #[test]
    fn grok_finds_rust_callers_inside_macro_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "src/lib.rs",
            "pub fn target_fn() -> bool { true }\n",
        );
        let caller = "\
use crate::target_fn;

pub fn caller_fn() {
    assert!(target_fn());
}
";
        write_fixture(tmp.path(), "src/caller.rs", caller);

        let bloom = BloomFilterCache::default();
        let result = gather(
            "target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();

        let caller_names: Vec<String> = result
            .callers
            .rows
            .iter()
            .map(|c| c.caller.to_string())
            .collect();
        assert_eq!(caller_names, ["caller_fn"]);
    }

    /// The caller walk quit at 50 call sites, so grok's caller total was
    /// wherever the threads stopped, and the callers shown changed between
    /// runs. 60 files with two callers each: the total is exact, and the five
    /// shown name five files, the same five every run.
    #[test]
    fn grok_caller_totals_are_exact_and_spread_across_files() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", "pub fn target_fn() {}\n");
        for i in 0..60 {
            write_fixture(
                tmp.path(),
                &format!("src/c{i:02}.rs"),
                &format!("pub fn a{i}() {{ target_fn(); }}\npub fn b{i}() {{ target_fn(); }}\n"),
            );
        }
        let bloom = BloomFilterCache::default();
        let run = || {
            gather(
                "target_fn",
                Walk::new(tmp.path(), WalkConfig::default()),
                &bloom,
                GrokCaps::default(),
                &Config::default(),
            )
            .unwrap()
        };
        let first = run();
        assert_eq!(first.callers.found, 120);
        let shown = |r: &Answer| -> Vec<String> {
            r.callers
                .rows
                .iter()
                .map(|c| c.caller.to_string())
                .collect()
        };
        assert_eq!(shown(&first), ["a0", "a1", "a2", "a3", "a4"]);
        for _ in 0..3 {
            let again = run();
            assert_eq!(again.callers.found, 120);
            assert_eq!(shown(&again), shown(&first));
        }
    }

    /// Rust tests live in `tests/` and in `#[test]` functions, not in
    /// `.test.`/`.spec.` files: both are tests, not callers.
    #[test]
    fn grok_counts_rust_test_dirs_and_test_functions_as_tests() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = "\
pub fn target_fn() -> u32 { 1 }

#[cfg(test)]
mod tests {
    use super::*;
    use tilth_core::WalkConfig;

    #[test]
    fn unit_calls_target() {
        let _ = target_fn();
    }
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let integration = "\
use crate::target_fn;

#[test]
fn integration_calls_target() {
    let _ = target_fn();
}
";
        write_fixture(tmp.path(), "tests/target.rs", integration);

        let bloom = BloomFilterCache::default();
        let result = gather(
            "target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();

        let mut test_names: Vec<String> = result
            .tests
            .rows
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        test_names.sort_unstable();
        assert_eq!(
            (test_names, result.callers.rows.len()),
            (
                vec![
                    "integration_calls_target".to_string(),
                    "tests.unit_calls_target".to_string()
                ],
                0
            )
        );
    }

    #[test]
    fn print_renders_full_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = "\
pub fn helper() -> u32 { 1 }
pub fn peer() {}

/// Doc line one.
/// Doc line two.
pub fn target() {
    let _ = helper();
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let result = gather(
            "target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        let rendered = whole(&result, tmp.path());

        assert!(
            rendered.starts_with("# grok: target [src/lib.rs:"),
            "actual: {rendered}"
        );
        assert!(rendered.contains("## signature"), "actual: {rendered}");
        assert!(rendered.contains("## callees"), "actual: {rendered}");
        assert!(rendered.contains("helper"), "actual: {rendered}");
        assert!(rendered.contains("## siblings"), "actual: {rendered}");
        assert!(rendered.contains("peer"), "actual: {rendered}");
        // No callers / tests in this fixture — sections must be omitted.
        assert!(!rendered.contains("## callers"), "actual: {rendered}");
        assert!(!rendered.contains("## tests"), "actual: {rendered}");
    }

    // -- Body --------------------------------------------------------------

    fn lines(first: u32, last: u32) -> LineRange {
        LineRange::new(first, last).unwrap()
    }

    /// The lines of `body`, joined, how many stand before the ones the cap
    /// left out, and how many it left out.
    fn held(body: &Body) -> (String, usize, usize) {
        (body.lines.join("\n"), body.head, body.left_out)
    }

    #[test]
    fn a_body_under_the_cap_is_whole() {
        let content = "fn foo() {\n    let x = 1;\n    x + 1\n}\n";
        let whole = content.trim_end().to_owned();
        assert_eq!(held(&Body::slice(content, lines(1, 4), 60)), (whole, 4, 0));
    }

    #[test]
    fn a_body_over_the_cap_holds_its_first_two_thirds_and_last_third() {
        let text: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
        let ends = [&text[..6], &text[27..]].concat().join("\n");
        let body = Body::slice(&text.join("\n"), lines(1, 30), 9);
        assert_eq!(held(&body), (ends, 6, 21));
    }

    #[test]
    fn a_body_of_no_lines_or_no_cap_holds_none() {
        for (lines, cap) in [(lines(4, 9), 60), (lines(1, 3), 0)] {
            let body = Body::slice("a\nb\nc", lines, cap);
            assert_eq!(body.lines, Vec::<String>::new());
        }
    }

    #[test]
    fn a_body_ends_where_the_file_does() {
        let body = Body::slice("a\nb\nc", lines(1, 10), 60);
        assert_eq!(held(&body), ("a\nb\nc".to_owned(), 3, 0));
    }

    /// The grammar ends a C macro on the line after it, which is no line of its
    /// body.
    #[test]
    fn a_body_holds_no_blank_last_line() {
        let tmp = tempfile::tempdir().unwrap();
        let code = "#define LIMIT \\\n  10\n\n#define MAX(a) \\\n  (a)\n\nint x;\n";
        write_fixture(tmp.path(), "m.c", code);
        for (name, whole) in [
            ("LIMIT", "#define LIMIT \\\n  10"),
            ("MAX", "#define MAX(a) \\\n  (a)"),
        ] {
            let bloom = BloomFilterCache::default();
            let walk = Walk::new(tmp.path(), WalkConfig::default());
            let config = Config::default();
            let result = gather(name, walk, &bloom, GrokCaps::default(), &config).unwrap();
            assert_eq!(held(&result.body), (whole.to_owned(), 2, 0));
        }
        write_fixture(
            tmp.path(),
            "f.c",
            "#define go run\n\nvoid f(void) { go(); }\n",
        );
        let bloom = BloomFilterCache::default();
        let walk = Walk::new(tmp.path(), WalkConfig::default());
        let config = Config::default();
        let result = gather("f", walk, &bloom, GrokCaps::default(), &config).unwrap();
        let (_, body) = result.delegate_body.expect("the macro f calls");
        assert_eq!(held(&body), ("#define go run".to_owned(), 1, 0));
    }

    // -- grok body integration --------------------------------------------

    #[test]
    fn grok_includes_target_body() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = "\
pub fn target_fn() -> u32 {
    let x = 42;
    x + 1
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let result = gather(
            "target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        assert!(
            held(&result.body).0.contains("let x = 42"),
            "body should contain target source, got {:?}",
            result.body
        );
        let rendered = whole(&result, tmp.path());
        assert!(
            rendered.contains("## body"),
            "format must surface body section"
        );
        assert!(rendered.contains("let x = 42"));
    }

    #[test]
    fn grok_caps_truncate_results() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = "\
pub fn target() {
    a(); b(); c(); d(); e(); f(); g(); h();
}

fn a() {}
fn b() {}
fn c() {}
fn d() {}
fn e() {}
fn f() {}
fn g() {}
fn h() {}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);

        let bloom = BloomFilterCache::default();
        let caps = GrokCaps {
            callees: 3,
            callers: 5,
            siblings: 2,
            tests: 8,
            body_lines: 60,
        };
        let result = gather(
            "target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            caps,
            &Config::default(),
        )
        .unwrap();
        assert_eq!(result.callees_internal.rows.len(), 3, "callees capped");
        assert_eq!(result.siblings.rows.len(), 2, "siblings capped");
        assert!(
            result.callees_internal.found >= 8,
            "pre-cap total preserved"
        );
        assert!(result.siblings.found >= 8);
    }

    // ── GROK-DEDUP tests ───────────────────────────────────────────

    /// A function with a body of twenty statements.
    fn long_body_fixture(name: &str) -> String {
        let mut s = format!("pub fn {name}() {{\n");
        for i in 0..20 {
            let _ = writeln!(s, "    let v{i} = {i};");
        }
        s.push_str("}\n");
        s
    }

    /// A second grok of a target gives its body again, whole. A repeat used
    /// to come back cut to a preview marked "shown earlier", which a reader
    /// who never got the first answer could do nothing with (#434).
    #[test]
    fn a_repeated_grok_gives_the_whole_body_again() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", &long_body_fixture("big"));
        let bloom = BloomFilterCache::default();
        let grok_big = || {
            gather(
                "big",
                Walk::new(tmp.path(), WalkConfig::default()),
                &bloom,
                GrokCaps::default(),
                &Config::default(),
            )
            .unwrap()
        };

        let first = grok_big();
        let (text, ..) = held(&first.body);
        assert!(text.ends_with("    let v19 = 19;\n}"), "{text}");
        assert_eq!(first.body, grok_big().body);
    }

    /// Two groks of one target at the same moment both get the whole body:
    /// neither call can take it from the other.
    #[test]
    fn concurrent_groks_of_one_target_both_get_the_whole_body() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", &long_body_fixture("shared"));
        let bloom = BloomFilterCache::default();
        let barrier = std::sync::Barrier::new(2);
        let grok_shared = || {
            barrier.wait();
            gather(
                "shared",
                Walk::new(tmp.path(), WalkConfig::default()),
                &bloom,
                GrokCaps::default(),
                &Config::default(),
            )
            .unwrap()
        };

        let (a, b) = std::thread::scope(|s| {
            let ta = s.spawn(grok_shared);
            let tb = s.spawn(grok_shared);
            (ta.join().unwrap(), tb.join().unwrap())
        });

        let (text, ..) = held(&a.body);
        assert!(text.ends_with("    let v19 = 19;\n}"), "{text}");
        assert_eq!(a.body, b.body);
    }

    #[test]
    fn a_short_body_is_the_same_on_a_repeat() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", "pub fn tiny() { 1 }\n");
        let bloom = BloomFilterCache::default();
        let grok_tiny = || {
            gather(
                "tiny",
                Walk::new(tmp.path(), WalkConfig::default()),
                &bloom,
                GrokCaps::default(),
                &Config::default(),
            )
            .unwrap()
        };

        let first = grok_tiny();
        assert_eq!(held(&first.body).0, "pub fn tiny() { 1 }");
        assert_eq!(first.body, grok_tiny().body);
    }

    /// A grok after an edit shows the body as it is now.
    #[test]
    fn a_grok_after_an_edit_shows_the_edited_body() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", &long_body_fixture("edited"));
        let bloom = BloomFilterCache::default();
        let grok_edited = || {
            gather(
                "edited",
                Walk::new(tmp.path(), WalkConfig::default()),
                &bloom,
                GrokCaps::default(),
                &Config::default(),
            )
            .unwrap()
        };

        let (before, ..) = held(&grok_edited().body);
        let changed = long_body_fixture("edited").replace("let v19 = 19;", "let v19 = 1900;");
        write_fixture(tmp.path(), "src/lib.rs", &changed);
        let (after, ..) = held(&grok_edited().body);

        assert!(before.contains("let v19 = 19;"), "{before}");
        assert!(after.contains("let v19 = 1900;"), "{after}");
    }

    /// A definition whose annotations, decorators or return type sit above
    /// its name line is shown whole by a search after a grok of it, and by a
    /// grok after a search. Each used to give the other's body as shown
    /// earlier (#434).
    #[test]
    fn grok_and_search_each_show_an_annotated_definition_whole() {
        let lines = |indent: &str, end: &str| -> String {
            (0..20).fold(String::new(), |mut out, i| {
                let _ = writeln!(out, "{indent}v{i} = {i}{end}");
                out
            })
        };
        let body = lines("        int ", ";");
        let java = format!(
            "class Svc {{\n    @Override\n    public String run() {{\n{body}        return \"x\";\n    }}\n}}\n"
        );
        let py_body = lines("    ", "");
        let py = format!("@app.get(\"/r\")\ndef route():\n{py_body}    return 1\n");
        let c_body = lines("  int ", ";");
        let c = format!("static int\nrun_c(void)\n{{\n{c_body}  return 0;\n}}\n");
        for (file, fixture, query) in [
            ("Svc.java", java.as_str(), "run"),
            ("app.py", py.as_str(), "route"),
            ("r.c", c.as_str(), "run_c"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            write_fixture(tmp.path(), file, fixture);
            let bloom = BloomFilterCache::default();
            let cache = tilth_core::program::cache::OutlineCache::new();
            let search = || {
                let query = crate::search::Query {
                    find: crate::search::Find::Symbol(crate::search::Names::parse(query).unwrap()),
                    door: crate::search::Door::Mcp,
                    walk: Walk::new(tmp.path(), Config::default().walk),
                    context: None,
                    full: false,
                    expand: 1,
                    budget: crate::fit::DEFAULT_BUDGET,
                    fallback: None,
                };
                crate::search::answer(&query, &cache, &bloom).unwrap()
            };
            let grok_it = || {
                gather(
                    query,
                    Walk::new(tmp.path(), WalkConfig::default()),
                    &bloom,
                    GrokCaps::default(),
                    &Config::default(),
                )
                .unwrap()
            };

            let grokked = grok_it();
            let found = search();
            let again = grok_it();
            let (text, ..) = held(&grokked.body);
            assert!(text.contains("v19 = 19"), "{file}: {text}");
            assert!(
                found.contains("v19 = 19"),
                "{file}: grok, then search: {found}"
            );
            assert_eq!(again.body, grokked.body, "{file}: search, then grok");
        }
    }

    // ── GROK-GROUP tests ───────────────────────────────────────────

    #[test]
    fn format_groups_callers_by_file() {
        // The fixture from existing tests already produces 1 caller in 1 file.
        // Verify the rendered output uses the grouped shape (file header + indented sites).
        let tmp = tempfile::tempdir().unwrap();
        let lib = r"
pub fn target() { let _ = 1; }
pub fn caller_a() { target(); }
pub fn caller_b() { target(); }
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let result = gather(
            "target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        let rendered = whole(&result, tmp.path());

        // File header appears once, then per-site lines are indented.
        let callers_block = rendered
            .split("## callers")
            .nth(1)
            .expect("## callers section missing");
        assert!(
            callers_block.contains("\n  src/lib.rs\n"),
            "expected file header in callers block: {callers_block}"
        );
        // Per-site lines render as `    [<line>]   in <fn>()`.
        assert!(
            callers_block.contains("in caller_a()"),
            "caller_a should appear: {callers_block}"
        );
        assert!(
            callers_block.contains("in caller_b()"),
            "caller_b should appear: {callers_block}"
        );
    }

    #[test]
    fn format_groups_callees_by_file() {
        // target_fn calls helper (same file) and peer (same file). Verify
        // the single file header collapses both callees under it.
        let tmp = tempfile::tempdir().unwrap();
        let lib = r"
pub fn helper() -> u32 { 1 }
pub fn peer() {}
pub fn target_fn() {
    let _ = helper();
    peer();
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let result = gather(
            "target_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        let rendered = whole(&result, tmp.path());

        let callees_block = rendered
            .split("## callees")
            .nth(1)
            .expect("## callees section missing");
        // Both callees live under the same file header.
        let lib_pos = callees_block
            .find("\n  src/lib.rs\n")
            .expect("file header missing");
        let helper_pos = callees_block.find("helper").expect("helper missing");
        let peer_pos = callees_block.find("peer").expect("peer missing");
        assert!(lib_pos < helper_pos, "file header must precede helper");
        assert!(lib_pos < peer_pos, "file header must precede peer");
        // No second `src/lib.rs` header — the grouping collapsed them.
        let later = &callees_block[lib_pos + 1..];
        assert!(
            !later.contains("\n  src/lib.rs\n"),
            "file header should appear once, not duplicated"
        );
    }

    // ── THINWRAP tests ──────────────────────────────────────────────────

    #[test]
    fn read_delegate_content_caps_cross_file_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target.rs");
        let callee = tmp.path().join("callee.rs");
        std::fs::write(&callee, "fn delegate() { real_work() }\n").unwrap();

        // Same file: reuse the passed-in content, no disk read of `target`
        // (which is never written here).
        let same = read_delegate_content(&target, &target, "TARGET BODY", 1000);
        assert_eq!(same.as_deref(), Some("TARGET BODY"));

        // Cross-file under the cap: read the callee file.
        let small = read_delegate_content(&callee, &target, "TARGET BODY", 1000);
        assert!(small.is_some_and(|c| c.contains("real_work")));

        // Cross-file over the cap: skipped (cap=5 < the 30-byte callee). Guards
        // against pulling a huge or generated file into the bundle.
        let capped = read_delegate_content(&callee, &target, "TARGET BODY", 5);
        assert!(capped.is_none(), "oversized callee file must not be read");

        // Missing cross-file: None, not a panic.
        let missing = tmp.path().join("nope.rs");
        assert!(
            read_delegate_content(&missing, &target, "TARGET BODY", 1000).is_none(),
            "missing callee file must yield None, not panic"
        );
    }

    /// A wrapper function: small body (≤10 lines) that calls exactly one
    /// internal function, with no external callees.
    #[test]
    fn thinwrap_wrapper_expands_delegate_body() {
        let tmp = tempfile::tempdir().unwrap();
        // `do_work` is the real implementation with its own distinct logic.
        // `wrapper` just delegates to it — a classic thin wrapper.
        let lib = r"pub fn do_work(x: u32) -> u32 {
    let step1 = x * 2;
    let step2 = step1 + 7;
    step2
}

pub fn wrapper(x: u32) -> u32 {
    do_work(x)
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let result = gather(
            "wrapper",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();

        // The delegate body field must be set.
        assert!(
            result.delegate_body.is_some(),
            "thin wrapper must produce delegate_body"
        );

        // The callee's implementation line must be present in the delegate body,
        // not just in the wrapper's own body (which only contains `do_work(x)`).
        let (_, delegate) = result.delegate_body.as_ref().unwrap();
        let (delegate_text, ..) = held(delegate);
        assert!(
            delegate_text.contains("step1 = x * 2"),
            "delegate body must contain callee implementation, got: {delegate_text:?}"
        );

        // The wrapper's own body does NOT contain `step1`.
        assert!(
            !held(&result.body).0.contains("step1"),
            "wrapper body should not contain callee internals, got: {:?}",
            result.body
        );

        // The printer must emit a `## delegate body` section between body and callees.
        let rendered = whole(&result, tmp.path());
        assert!(
            rendered.contains("## delegate body"),
            "formatted output must contain delegate body heading, got: {rendered}"
        );
        assert!(
            rendered.contains("step1 = x * 2"),
            "formatted output must contain callee implementation line, got: {rendered}"
        );
        // Delegate body section must appear before the callees section.
        let delegate_pos = rendered
            .find("## delegate body")
            .expect("## delegate body missing");
        let callees_pos = rendered.find("## callees").expect("## callees missing");
        assert!(
            delegate_pos < callees_pos,
            "delegate body must appear before callees section"
        );
    }

    /// A non-wrapper function: body > `WRAPPER_MAX_BODY_LINES`. Must NOT expand.
    #[test]
    fn thinwrap_non_wrapper_does_not_expand() {
        let tmp = tempfile::tempdir().unwrap();
        // Substantial function body (> 10 lines).
        let mut lib = String::from("pub fn helper() -> u32 { 42 }\n\npub fn big_fn() {\n");
        for i in 0..12u32 {
            let _ = writeln!(lib, "    let v{i} = {i};");
        }
        lib.push_str("    let _ = helper();\n}\n");
        write_fixture(tmp.path(), "src/lib.rs", &lib);
        let bloom = BloomFilterCache::default();
        let result = gather(
            "big_fn",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();

        // Body is large — no delegate expansion.
        assert!(
            result.delegate_body.is_none(),
            "large-body function must not produce delegate_body"
        );
        let rendered = whole(&result, tmp.path());
        assert!(
            !rendered.contains("## delegate body"),
            "large-body function must not render delegate body section"
        );
    }

    /// A function with multiple callees: must NOT expand even if body is short.
    #[test]
    fn thinwrap_multiple_callees_does_not_expand() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = r"pub fn a() -> u32 { 1 }
pub fn b() -> u32 { 2 }

pub fn multi(x: u32) -> u32 {
    a() + b()
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let result = gather(
            "multi",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();

        assert!(
            result.delegate_body.is_none(),
            "multi-callee function must not produce delegate_body"
        );
        let rendered = whole(&result, tmp.path());
        assert!(
            !rendered.contains("## delegate body"),
            "multi-callee function must not render delegate body section"
        );
    }

    /// Beside its one callee in the project it calls another, so it does more
    /// than hand its work on.
    #[test]
    fn thinwrap_external_callee_does_not_expand() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = "fn a() -> u32 { 1 }\n\nfn b() -> u32 {\n    elsewhere();\n    a()\n}\n";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let result = gather(
            "b",
            Walk::new(tmp.path(), WalkConfig::default()),
            &BloomFilterCache::default(),
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        assert_eq!(result.callees_external.rows, ["elsewhere"]);
        assert!(result.delegate_body.is_none());
    }

    /// No recursion: a wrapper whose single callee is itself a thin wrapper
    /// must only expand ONE level — the immediate callee, not its callee too.
    #[test]
    fn thinwrap_no_recursion_one_level_only() {
        let tmp = tempfile::tempdir().unwrap();
        // inner_impl is the real work; mid delegates to inner_impl (a wrapper);
        // outer delegates to mid (another wrapper). We grok outer.
        // Only mid's body should appear in the delegate body — not inner_impl's.
        let lib = r"pub fn inner_impl(x: u32) -> u32 {
    let result = x * x + 1;
    result
}

pub fn mid(x: u32) -> u32 {
    inner_impl(x)
}

pub fn outer(x: u32) -> u32 {
    mid(x)
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let result = gather(
            "outer",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();

        // Delegate body is set (outer is a thin wrapper around mid).
        assert!(
            result.delegate_body.is_some(),
            "outer is a thin wrapper — must produce delegate_body"
        );

        let (callee, delegate) = result.delegate_body.as_ref().unwrap();
        let (delegate_text, ..) = held(delegate);
        // The immediate callee is `mid`, not `inner_impl`.
        assert_eq!(
            callee.name, "mid",
            "delegate callee should be 'mid', got {:?}",
            callee.name
        );
        // mid's own body contains only the call to inner_impl.
        assert!(
            delegate_text.contains("inner_impl"),
            "mid's body must contain the inner_impl call, got: {delegate_text:?}"
        );
        // inner_impl's internals (`result = x * x + 1`) must NOT appear —
        // that would indicate two levels of expansion.
        assert!(
            !delegate_text.contains("x * x + 1"),
            "two-level expansion must not occur — inner_impl body must not appear, got: {delegate_text:?}"
        );
    }

    /// A large function (definition span > `WRAPPER_MAX_BODY_LINES`) that happens to
    /// call exactly one internal helper must NOT be treated as a wrapper.
    #[test]
    fn thinwrap_large_single_call_fn_not_expanded() {
        let mut lib = String::from(
            "pub fn helper(x: u32) -> u32 { x + 1 }\n\npub fn biggish(x: u32) -> u32 {\n",
        );
        // 18 trivial bindings push the span past WRAPPER_MAX_BODY_LINES; the
        // lone call is the single internal callee.
        for i in 0..18 {
            let _ = writeln!(lib, "    let v{i} = x;");
        }
        lib.push_str("    helper(v17)\n}\n");

        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", &lib);
        let bloom = BloomFilterCache::default();

        let result = gather(
            "biggish",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        assert!(result.delegate_body.is_none(), "a large fn is no wrapper");
    }

    #[test]
    fn type_method_regression_real_impl_block() {
        // Regression for commit 2f7c448 (fix #61): `Type::method` qualified targets
        // must resolve to the method itself, not return NotFound. The `start_line`
        // assertion confirms the resolver lands on the method inside the impl block.
        let tmp = tempfile::tempdir().unwrap();
        let body = "\
pub struct OutlineCache;

pub struct ParsedFile;

impl OutlineCache {
    pub fn new() -> Self {
        Self
    }

    pub fn get_or_parse(&self, _path: &str) -> Option<ParsedFile> {
        None
    }
}
";
        write_fixture(tmp.path(), "src/cache.rs", body);

        for spec in ["OutlineCache::get_or_parse", "OutlineCache.get_or_parse"] {
            let Resolved { target, .. } = resolve(
                spec,
                Walk::new(tmp.path(), WalkConfig::default()),
                &Config::default(),
            )
            .unwrap_or_else(|e| panic!("`{spec}` must resolve, got: {e}"));
            assert_eq!(
                target.name, "get_or_parse",
                "`{spec}` must resolve to method `get_or_parse`, not the qualified form"
            );
            // get_or_parse is the 10th line of the fixture (new() occupies lines 6-8);
            // assert the exact line so a wrong resolution to `new` or a stub would fail.
            assert_eq!(
                target.lines.first(),
                10,
                "`{spec}` resolved to line {} — expected get_or_parse at line 10",
                target.lines.first()
            );
            assert_eq!(
                target.other_def_count, 0,
                "exactly one `get_or_parse` definition in the fixture"
            );
        }
    }

    /// A definition the outline lists no entry for, such as a struct field,
    /// resolves to its own lines, never to the type that holds it.
    #[test]
    fn grok_resolves_a_field_to_its_own_lines() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "config.rs",
            "pub struct Config {\n    pub name: String,\n    pub max_depth: usize,\n}\n",
        );
        let result = gather(
            "max_depth",
            Walk::new(tmp.path(), WalkConfig::default()),
            &BloomFilterCache::default(),
            GrokCaps::default(),
            &Config::default(),
        )
        .expect("grok max_depth");
        assert_eq!(result.target.name, "max_depth");
        assert_eq!(result.target.lines, LineRange::one(3));
    }

    /// Go package-level `type` and grouped `const` declarations resolve by
    /// name, each to its own spec's line, kind and siblings.
    #[test]
    fn grok_resolves_go_type_and_grouped_const() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "main.go",
            tilth_core::program::fixtures::GO_DECLARATIONS_FIXTURE,
        );

        let bloom = BloomFilterCache::default();
        for (name, kind, line) in [
            ("Server", OutlineKind::Struct, 9),
            ("StatusActive", OutlineKind::Constant, 4),
        ] {
            let result = gather(
                name,
                Walk::new(tmp.path(), WalkConfig::default()),
                &bloom,
                GrokCaps::default(),
                &Config::default(),
            )
            .unwrap_or_else(|e| panic!("grok {name} failed: {e}"));
            assert_eq!(result.target.name, name);
            assert_eq!(result.target.kind, kind, "{name} kind");
            assert_eq!(result.target.lines, LineRange::one(line), "{name} range");
            let sibling_names: Vec<&str> = result
                .siblings
                .rows
                .iter()
                .map(|s| s.name.as_str())
                .collect();
            assert!(
                sibling_names.contains(&"NewServer"),
                "{name}: expected NewServer among siblings, got {sibling_names:?}"
            );
        }
    }

    fn assert_test_callers(fixtures: [(&str, &str); 3]) {
        let tmp = tempfile::tempdir().unwrap();
        for (path, source) in fixtures {
            write_fixture(tmp.path(), path, source);
        }
        let bloom = BloomFilterCache::default();
        let result = gather(
            "target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        assert_eq!(result.callers.found, 1);
        assert_eq!(result.tests.found, 1);
        assert!(result.callers.rows[0].path.ends_with(fixtures[1].0));
        assert!(result.tests.rows[0].path.ends_with(fixtures[2].0));
    }

    #[test]
    fn grok_recognizes_go_test_callers() {
        assert_test_callers([
            ("main.go", "package example\nfunc target() {}\n"),
            (
                "test_support.go",
                "package example\nfunc caller() { target() }\n",
            ),
            (
                "main_test.go",
                "package example\nfunc TestTarget() { target() }\n",
            ),
        ]);
    }

    #[test]
    fn grok_recognizes_python_test_callers() {
        assert_test_callers([
            ("main.py", "def target():\n    pass\n"),
            ("test_support/worker.py", "def caller():\n    target()\n"),
            ("test_main.py", "def test_target():\n    target()\n"),
        ]);
    }

    /// A file under a `tests` directory is a test, whatever its name, as
    /// it is to search, which lists it under `## Tests`.
    #[test]
    fn grok_files_a_caller_under_a_tests_directory_as_a_test() {
        assert_test_callers([
            ("pkg/core.py", "def target():\n    pass\n"),
            ("pkg/app.py", "def run():\n    target()\n"),
            ("tests/helpers.py", "def helper():\n    target()\n"),
        ]);
    }

    /// A callee that only its name ties to the call says so, and one whose
    /// name two types share is counted, not guessed.
    #[test]
    fn a_callee_found_by_name_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "till.rs",
            "struct Till;\nimpl Till {\n    fn ring(&self) {}\n    fn close(&self) {}\n}\nstruct Shop;\nimpl Shop {\n    fn close(&self) {}\n}\nfn pay() {}\nfn target(a: Till) {\n    pay();\n    a.ring();\n    a.close();\n    a.len();\n}\n",
        );
        let result = gather(
            "target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &BloomFilterCache::default(),
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        let rendered = whole(&result, tmp.path());
        assert!(
            rendered.contains(
                "## callees (2 internal, 1 extern)\n  \
                 till.rs\n    \
                 ring                 [3-3]   fn ring(&self) (by name)\n    \
                 pay                  [10-10]   fn pay()\n\
                 len                  extern\n\
                 ... and 1 more by name only\n"
            ),
            "{rendered}"
        );
    }

    /// Every unresolved callee whose name a big imported file held was
    /// pinned on that file, so `log` was "defined" in `big.js`. Callees
    /// stay extern, and the block names once each big imported file that
    /// holds one of their names: they may be defined there.
    #[test]
    fn an_imported_file_over_the_size_limit_is_named_under_the_callees() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let filler = "// padding line to push the file over the size limit\n";
        let pad = filler.repeat(limit / filler.len() + 1);
        write_fixture(
            tmp.path(),
            "big.js",
            &format!("export function bigHelper(x) {{ log(x); return x; }}\n{pad}"),
        );
        write_fixture(tmp.path(), "unused.js", &pad);
        write_fixture(
            tmp.path(),
            "small.js",
            "export function small(x) { return x; }\n",
        );
        write_fixture(
            tmp.path(),
            "a.js",
            "import { bigHelper } from './big';\nimport { small } from './small';\n\
             import './unused';\n\
             export function target() {\n  log(1);\n  return bigHelper(small(1)) + outside(2);\n}\n",
        );
        let bloom = BloomFilterCache::default();
        let result = gather(
            "target",
            Walk::new(tmp.path(), WalkConfig::default()),
            &bloom,
            GrokCaps::default(),
            &Config::default(),
        )
        .unwrap();
        let rendered = whole(&result, tmp.path());
        assert!(
            rendered.contains("## callees (1 internal, 3 extern)"),
            "{rendered}"
        );
        for name in ["bigHelper", "log", "outside"] {
            assert!(
                rendered.contains(&format!("{name:<20} extern")),
                "{rendered}"
            );
        }
        assert_eq!(
            rendered
                .matches("callees may be defined in big.js (over 500 KB, not parsed)")
                .count(),
            1,
            "{rendered}"
        );
        assert!(!rendered.contains("unused.js"), "{rendered}");
    }
}
