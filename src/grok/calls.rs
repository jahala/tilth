//! What calls a grok's target, in one walk: its callers and its tests, counted
//! in full and the first of them kept, and the calls that mean another
//! definition of its name.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use tilth_core::program::callers::{Lead, Sought, find_callers};
use tilth_core::program::scope::Holder;
use tilth_core::{BloomFilterCache, Caller, CallerMatch, Parsed, Walk};

use super::answer::{ResolvedTarget, TestMatch};
use crate::error::Error;
use crate::types::{Capped, FileMatches, Skipped};

/// What calls a target.
#[derive(Default)]
pub(super) struct Calls {
    pub(super) callers: CallSites,
    pub(super) tests: TestCalls,
    /// How many more their imports lead elsewhere.
    pub(super) elsewhere: usize,
}

impl Calls {
    pub(super) fn is_empty(&self) -> bool {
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
/// (`Answer::skipped`). Its callers and tests are found by its bare name;
/// its definition's `holder` tells which of them may call
/// another definition of the name, however the target was spelled. Keeps `cap`
/// call sites of the callers.
pub(super) fn find_calls(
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
pub(super) struct CallSites {
    total: usize,
    /// Some site's syntax does not name the target's holder.
    pub(super) matched_by_name: bool,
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
    pub(super) fn listed(self) -> Capped<CallerMatch> {
        Capped {
            rows: self.kept.into_iter().map(|(_, site)| site).collect(),
            found: self.total,
        }
    }
}

/// The tests that call a target.
#[derive(Default)]
pub(super) struct TestCalls {
    /// Some call's syntax does not name the target's holder.
    pub(super) matched_by_name: bool,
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
    pub(super) fn listed(self, cap: usize) -> Capped<TestMatch> {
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

/// Whether `line` of the file at `path` is one of the target's.
fn is_in(target: &ResolvedTarget, canonical_target: &Path, path: &Path, line: u32) -> bool {
    // The walker's paths keep the scope's spelling, which is the target's
    // own path when the scope sits behind a symlink.
    (path == canonical_target || path == target.path) && target.lines.holds(line)
}

/// How many lines hold the target's name, but for definitions of it and what
/// the target says of itself.
pub(super) fn lines_naming(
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
