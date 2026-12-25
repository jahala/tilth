//! Caller search up to its answer: finds each target's call sites, ranks
//! them, and reads what the answer shows, the source of each expanded
//! caller and the second hop. `print::callers` writes it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::answer::{
    CallSites, CallerBody, CallerPart, Callers, Fence, FenceLine, Impact, Reached, Site,
    Unattributed, Uncalled,
};
use crate::error::Error;
use crate::search::locations::{self, Found};
use crate::search::symbol::word_matcher;
use crate::search::{Query, ShownBody, print};
use crate::types::{Capped, FileMatches, Skipped};
use tilth_core::program::callers::{Callable, Lead, Sought, find_callers};
use tilth_core::program::scope;
use tilth_core::{BloomFilterCache, Caller, CallerMatch, LineRange, Walk};

const MAX_MATCHES: usize = 10;
/// Max unique caller functions to trace for 2nd hop. Above this = wide fan-out, skip.
const IMPACT_FANOUT_THRESHOLD: usize = 10;
/// Max 2nd-hop results to display.
const IMPACT_MAX_RESULTS: usize = 15;
/// Match-count cap when `--full` is set. Mirrors the symbol/content search caps.
const FULL_MAX_MATCHES: usize = 100;

/// One target's call sites over the whole walk.
#[derive(Default)]
struct TargetSites {
    /// Where every call site is.
    places: Vec<FileMatches>,
    /// Every distinct function or type a site sits in, for the second hop.
    callers: HashSet<Callable>,
    /// Every distinct owner a site's syntax names (see
    /// `CallerMatch::named_owner`), `None` for a site that names none.
    named_owners: HashSet<Option<String>>,
    /// The first sites in `rank_callers` order.
    kept: Vec<CallerMatch>,
    /// How many more calls their imports lead elsewhere.
    elsewhere: usize,
}

impl TargetSites {
    /// Whether some site may call another definition of the name than the
    /// one `target`'s owner holds (see `scope::matched_by_name`).
    fn matched_by_name(&self, target: &str) -> bool {
        let owner = scope::split_qualified(target).0;
        self.named_owners
            .iter()
            .any(|named| scope::matched_by_name(owner, named.as_deref()))
    }

    /// Takes in the `other` sites, and keeps the first `keep` of both.
    fn merge(&mut self, other: Self, keep: usize, scope: &Path, context: Option<&Path>) {
        self.places.extend(other.places);
        self.callers.extend(other.callers);
        self.named_owners.extend(other.named_owners);
        self.kept.extend(other.kept);
        rank_callers(&mut self.kept, scope, context);
        self.kept.truncate(keep);
        self.elsewhere += other.elsewhere;
    }
}

/// The call sites of each of `targets`, counted in full, with each target's
/// first `keep` sites in `rank_callers` order kept.
///
/// Each file offers its first `keep` sites per target by line, and they are
/// merged into the running first `keep`. That loses nothing: `rank_callers`
/// compares two sites of one file by line alone, so any site in the overall
/// first `keep` is in its own file's first `keep`. The order is total across
/// files, since it ends on path and line, so the result does not depend on
/// the order files arrive in. Only `keep` sites per target and lead are held
/// at once, which keeps memory flat on a large tree: each site holds its
/// file's text. The sites of a lead that reaches no definition are counted
/// alone. Also returns the code that holds a target and was not read.
fn collect_sites(
    targets: &HashSet<String>,
    walk: Walk<'_>,
    bloom: &BloomFilterCache,
    context: Option<&Path>,
    keep: usize,
) -> Result<(HashMap<String, TargetSites>, Skipped), Error> {
    let merged: Mutex<HashMap<(String, Lead), TargetSites>> = Mutex::new(HashMap::new());
    let sought = Sought {
        names: targets,
        known: &HashSet::new(),
        owners_of: &HashSet::new(),
        limits: None,
        defined_in: &HashMap::new(),
        before: None,
    };
    let (walked, leads) = find_callers(sought, walk, bloom, |sites, _| {
        let mut by_lead: HashMap<(String, Lead), TargetSites> = HashMap::new();
        for (target, lead, m) in sites {
            let entry = by_lead.entry((target, lead)).or_default();
            match entry.places.last_mut() {
                Some(file) => file.lines.push(m.line),
                None => entry.places.push(FileMatches {
                    path: m.path.clone(),
                    lines: vec![m.line],
                }),
            }
            entry.callers.extend(Callable::around(&m));
            entry
                .named_owners
                .insert(m.named_owner().map(str::to_string));
            if entry.kept.len() < keep {
                entry.kept.push(m);
            }
        }
        let mut merged = merged
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (lead, file) in by_lead {
            let sites = merged.entry(lead).or_default();
            sites.merge(file, keep, walk.scope, context);
        }
    })?;
    let merged = merged
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut by_target: HashMap<String, TargetSites> = HashMap::new();
    for ((target, lead), sites) in merged {
        let sites = if leads.lead_away(&target, &lead) {
            TargetSites {
                elsewhere: FileMatches::total(&sites.places),
                ..TargetSites::default()
            }
        } else {
            sites
        };
        let found = by_target.entry(target).or_default();
        found.merge(sites, keep, walk.scope, context);
    }
    for found in by_target.values_mut() {
        found.places.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        // A file has a part of its own for each lead.
        found.places.dedup_by(|next, file| {
            let is_same = next.path == file.path;
            if is_same {
                file.lines.append(&mut next.lines);
                file.lines.sort_unstable();
            }
            is_same
        });
    }
    let skipped = Skipped::by_calls(walked.skipped_large, walked.unread_sides);
    Ok((by_target, skipped))
}

/// Scan the files `walk` visits for the literal `target` byte sequence.
/// Used to distinguish "typo, doesn't exist" from "real symbol with no
/// direct callers" (indirect dispatch, dead code, framework registration, …)
/// when the caller walk returned zero matches.
fn target_seen_in_scope(target: &str, walk: Walk<'_>) -> bool {
    let Ok(walker) = tilth_core::program::walk::walker(walk) else {
        return false;
    };
    let seen = walker.collect(|| {
        // One finder per walker thread, its buffers reused for every file.
        let mut finder = tilth_core::program::source::StreamFinder::new(target.as_bytes());
        move |path: &Path| {
            // Read in chunks: the file can be of any size.
            let is_seen = tilth_core::program::source::OpenFile::open(path)
                .ok()
                .flatten()
                .is_some_and(|mut file| {
                    let found = file.reader().and_then(|reader| finder.contains(reader));
                    found.unwrap_or(false)
                });
            if is_seen {
                ControlFlow::Break(Some(()))
            } else {
                ControlFlow::Continue(None)
            }
        }
    });
    !seen.is_empty()
}

/// The call sites of each of `targets`, ranked, `query.expand` of each with
/// their caller's source, which shows once in the whole answer, and each
/// target's second hop. One walk finds them all and counts each target on
/// its own, so a hit-rich target cannot starve a rarer one.
pub(super) fn answer<'a>(
    targets: &[&'a str],
    query: &Query<'a>,
    bloom: &BloomFilterCache,
) -> Result<Callers<'a>, Error> {
    let Query {
        walk,
        context,
        full,
        expand,
        ..
    } = *query;
    let keep = if full { FULL_MAX_MATCHES } else { MAX_MATCHES };
    let names: HashSet<String> = targets.iter().map(|t| called_name(t).to_string()).collect();
    let (by_target, skipped) = collect_sites(&names, walk, bloom, context, keep)?;
    let mut shown = HashSet::new();
    // Two targets can share a name (`A.run,B.run`), so each reads its sites.
    let mut parts: Vec<CallerPart<'a>> = targets
        .iter()
        .map(|&target| {
            let name = called_name(target);
            // The walk lists what holds any of the names.
            let mut skipped = skipped.clone();
            let holds = |file: &PathBuf| tilth_core::program::source::file_mentions(file, &[name]);
            skipped.too_large.retain(holds);
            skipped.unread_sides.retain(|side| side.name == name);
            let found = by_target.get(name);
            if let Some(sites) = found.filter(|sites| !sites.kept.is_empty()) {
                let bodies = bodies(&sites.kept, expand, &mut shown);
                return part(target, sites, bodies, skipped, walk, bloom);
            }
            let name = if !skipped.is_empty() {
                Uncalled::Unsearched(skipped)
            } else if target_seen_in_scope(name, walk) {
                Uncalled::Seen
            } else {
                Uncalled::Absent
            };
            Ok(CallerPart::NoSites {
                target,
                name,
                elsewhere: found.map_or(0, |sites| sites.elsewhere),
            })
        })
        .collect::<Result<_, _>>()?;
    let found: Vec<Found> = targets
        .iter()
        .map(|target| by_target.get(called_name(target)))
        .map(|sites| Found {
            places: sites.map_or_else(Default::default, |s| s.places.clone().into()),
            shown: sites.map_or(0, |s| s.kept.len()),
        })
        .collect();
    let lists = locations::lists(&found, walk.scope, print::CALL_SITES);
    for (part, list) in parts.iter_mut().zip(lists) {
        if let CallerPart::Sites(sites) = part {
            sites.locations = list;
        }
    }
    Ok(Callers {
        searched: walk.searched(),
        root: walk.scope,
        glob: walk.glob.is_some(),
        parts,
    })
}

/// `target`'s part: its kept sites, each with what `bodies` holds of its
/// caller, the second hop, and what was `skipped` although it holds its name.
fn part<'a>(
    target: &'a str,
    found: &TargetSites,
    bodies: Vec<Option<CallerBody>>,
    skipped: Skipped,
    walk: Walk<'_>,
    bloom: &BloomFilterCache,
) -> Result<CallerPart<'a>, Error> {
    let sites = found
        .kept
        .iter()
        .zip(bodies)
        .map(|(call, body)| Site {
            path: call.path.clone(),
            line: call.line,
            caller: call.caller.clone(),
            text: call.call_text.clone(),
            body,
        })
        .collect();
    Ok(CallerPart::Sites(CallSites {
        target,
        total: FileMatches::total(&found.places),
        by_name: found.matched_by_name(target),
        elsewhere: found.elsewhere,
        marker: word_matcher(target, called_name(target))?,
        sites,
        locations: None,
        impact: impact(&found.callers, &found.kept, walk, bloom),
        skipped,
        left_out: None,
    }))
}

/// What each of `calls` shows of the function that makes it, while the
/// `left` slots last: its source, which spends one, or for a function among
/// the `shown`, whose source is higher up in the answer, a pointer at it. A
/// call in no function shows neither, nor does one in a caller of one line,
/// which the answer shows as it is.
fn bodies(
    calls: &[CallerMatch],
    mut left: usize,
    shown: &mut HashSet<ShownBody>,
) -> Vec<Option<CallerBody>> {
    let body = |call: &CallerMatch| {
        let range = call.caller_range.filter(|range| range.count() > 1)?;
        if left == 0 {
            return None;
        }
        if !shown.insert((call.path.clone(), range.first())) {
            return Some(CallerBody::Above(range));
        }
        left -= 1;
        Some(CallerBody::Source(fence(call, range)))
    };
    calls.iter().map(body).collect()
}

/// The lines of `range` in the file `call` is in, from the text the walk
/// read.
fn fence(call: &CallerMatch, range: LineRange) -> Fence {
    let from = range.first() as usize - 1;
    let lines = range.numbers().zip(call.content.lines().skip(from));
    let lines = lines.map(|(n, text)| FenceLine::Code(n, text.to_owned()));
    Fence {
        range,
        lines: lines.collect(),
    }
}

/// The name a call site of `target` is written with. A caller label names
/// its owner (`Engine.handle`), but a call names the method alone
/// (`e.handle()`), so a qualified target is looked up by its name.
pub(super) fn called_name(target: &str) -> &str {
    scope::split_qualified(target).1
}

/// One file's part of the second hop. Which method names several types
/// define is known only once the walk ends, so a file keeps what either
/// answer needs: the first call of each name by each function, and its
/// call sites per name.
struct Hop2File {
    path: PathBuf,
    /// (name called, its lead, caller, line) for the first call of each name
    /// and lead by each caller, in line order.
    firsts: Vec<(String, Lead, Caller, u32)>,
    /// Call sites of each name and lead.
    sites: HashMap<(String, Lead), usize>,
    /// (name, owner) for each owned definition of a method name.
    owners: Vec<(String, String)>,
}

impl Hop2File {
    /// The part of the file `sites` are in, without those at `hop1`.
    fn new(
        sites: Vec<(String, Lead, CallerMatch)>,
        owners: Vec<(String, String)>,
        hop1: &HashSet<(PathBuf, u32)>,
    ) -> Self {
        let first = sites.first();
        let mut file = Self {
            path: first.map(|(.., m)| m.path.clone()).unwrap_or_default(),
            firsts: Vec::new(),
            sites: HashMap::new(),
            owners,
        };
        let mut seen: HashSet<(String, Lead, Caller)> = HashSet::new();
        for (via, lead, m) in sites {
            if hop1.contains(&(m.path.clone(), m.line)) {
                continue;
            }
            let led = (via.clone(), lead.clone());
            *file.sites.entry(led).or_default() += 1;
            if seen.insert((via.clone(), lead.clone(), m.caller.clone())) {
                file.firsts.push((via, lead, m.caller, m.line));
            }
        }
        file
    }
}

/// The second hop: the functions that call the target's callers, found by
/// their bare names. `None` when the callers fan out past
/// `IMPACT_FANOUT_THRESHOLD`, or when none is called in all there is to read.
///
/// `callers` holds every caller of the target that code may call, not
/// only the kept sites', so the fan-out check and the affected total count
/// them all.
fn impact(
    callers: &HashSet<Callable>,
    kept: &[CallerMatch],
    walk: Walk<'_>,
    bloom: &BloomFilterCache,
) -> Option<Impact> {
    if callers.is_empty() || callers.len() > IMPACT_FANOUT_THRESHOLD {
        return None;
    }

    // The lines the answer lists as calls of the target.
    let hop1_locations: HashSet<(PathBuf, u32)> =
        kept.iter().map(|c| (c.path.clone(), c.line)).collect();

    // A call names a method without its type (`s.run()`), so one of a name
    // that several types define could reach any of them: such calls are
    // counted apart, and the walk also asks who defines each method's name.
    let mut hop2_targets: HashSet<String> = HashSet::new();
    let mut method_names: HashSet<String> = HashSet::new();
    for Callable { path, .. } in callers {
        hop2_targets.insert(path.name.clone());
        if path.owner.is_some() {
            method_names.insert(path.name.clone());
        }
    }

    let sought = Sought {
        names: &hop2_targets,
        known: callers,
        owners_of: &method_names,
        limits: None,
        defined_in: &HashMap::new(),
        before: None,
    };
    let (walked, leads) = find_callers(sought, walk, bloom, |sites, owners| {
        Hop2File::new(sites, owners, &hop1_locations)
    })
    .ok()?;

    let ambiguous = ambiguous(&walked.per_file);

    // Each function counts once, at its first call of a name that is not
    // ambiguous; all count toward the total, though only the first are listed.
    let mut unique_total = 0;
    let mut listed: Vec<Reached> = Vec::new();
    let mut unattributed: HashMap<&str, usize> = HashMap::new();
    let mut method_calls_by_name = false;
    let mut elsewhere: BTreeMap<String, usize> = BTreeMap::new();
    for file in &walked.per_file {
        for ((via, lead), &n) in &file.sites {
            if leads.lead_away(via, lead) {
                *elsewhere.entry(via.clone()).or_default() += n;
            } else if ambiguous.contains_key(via.as_str()) {
                *unattributed.entry(via).or_default() += n;
            } else {
                method_calls_by_name |= method_names.contains(via);
            }
        }
        let mut functions: HashSet<&Caller> = HashSet::new();
        for (via, lead, function, line) in &file.firsts {
            let is_affected = !ambiguous.contains_key(via.as_str()) && !leads.lead_away(via, lead);
            if is_affected && functions.insert(function) {
                listed.push(Reached {
                    function: function.clone(),
                    path: file.path.clone(),
                    line: *line,
                    via: via.clone(),
                });
            }
        }
        unique_total += functions.len();
    }
    let skipped = Skipped::by_calls(walked.skipped_large, walked.unread_sides);
    if unique_total == 0 && unattributed.is_empty() && elsewhere.is_empty() && skipped.is_empty() {
        return None;
    }
    listed.sort_by(|a, b| {
        path_depth(&a.path, walk.scope)
            .cmp(&path_depth(&b.path, walk.scope))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
    });
    listed.truncate(IMPACT_MAX_RESULTS);
    let mut unattributed: Vec<Unattributed> = unattributed
        .into_iter()
        .map(|(name, sites)| Unattributed {
            name: name.to_string(),
            sites,
            types: ambiguous[name],
        })
        .collect();
    unattributed.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Some(Impact {
        functions: Capped {
            rows: listed,
            found: unique_total,
        },
        unattributed,
        affected: callers.len() + unique_total,
        names: hop2_targets.into_iter().collect(),
        skipped,
        method_calls_by_name,
        elsewhere,
    })
}

/// The method names that more than one type defines in `files`, each
/// with how many do.
fn ambiguous(files: &[Hop2File]) -> HashMap<&str, usize> {
    let mut types: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (name, owner) in files.iter().flat_map(|f| &f.owners) {
        types.entry(name).or_default().insert(owner);
    }
    types
        .into_iter()
        .filter(|(_, types)| types.len() > 1)
        .map(|(name, types)| (name, types.len()))
        .collect()
}

/// Orders `callers`: the context file's first, then those nearest to `scope`,
/// then by path and line. Stable, so two calls on one line keep their order.
fn rank_callers(callers: &mut [CallerMatch], scope: &Path, context: Option<&Path>) {
    callers.sort_by(|a, b| {
        if let Some(ctx) = context {
            match (a.path == ctx, b.path == ctx) {
                (true, false) => return std::cmp::Ordering::Less,
                (false, true) => return std::cmp::Ordering::Greater,
                _ => {}
            }
        }

        path_depth(&a.path, scope)
            .cmp(&path_depth(&b.path, scope))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
    });
}

/// How many components `path` has below `scope`.
fn path_depth(path: &Path, scope: &Path) -> usize {
    path.strip_prefix(scope)
        .unwrap_or(path)
        .components()
        .count()
}

#[cfg(test)]
mod tests;
