//! Grok: one answer for a symbol in place of the search, expand, callers and
//! read calls an agent would make. Both doors build a [`Request`];
//! `answer` resolves the target and gathers its callees, callers, siblings
//! and tests into an `Answer`, doing every read; `print` writes it and
//! reads nothing.

pub(crate) mod answer;
mod calls;
mod fit;
pub(crate) mod print;
mod target;
#[cfg(test)]
mod target_tests;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use tilth_core::program::callees::{ResolvedCallee, resolve_callees};
use tilth_core::program::scope::Holder;
use tilth_core::program::spec::OutlineWords;
use tilth_core::program::table::spec;
use tilth_core::program::{canonical, scope};
use tilth_core::{
    BloomFilterCache, OutlineEntry, OutlineKind, Parsed, SymbolPath, Walk, WalkConfig,
    outline_entries,
};

use crate::config::Config;
use crate::error::Error;
use crate::scope::{Fallback, Scope};
use crate::types::Capped;
use answer::{Answer, Body, ResolvedTarget, SiblingEntry};
use calls::{Calls, find_calls, lines_naming};
use target::{Resolved, resolve};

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
