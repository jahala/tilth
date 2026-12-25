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
mod tests {
    use super::*;
    use crate::fit::DEFAULT_BUDGET;
    use crate::format::{calls_by_name_note, elsewhere_note};
    use crate::search::{Door, Find, Names, window};
    use std::fmt::Write as _;
    use tilth_core::WalkConfig;
    use tilth_core::program::cache::OutlineCache;
    use tilth_core::program::fixtures::UNREAD_THEIRS_FIXTURE;

    /// The callers answer for the targets `query` lists, over `walk`, the
    /// first `expand` sites with their source.
    fn callers_of(query: &str, walk: Walk<'_>, expand: usize, full: bool) -> String {
        let query = Query {
            find: Find::Callers(Names::parse(query).unwrap()),
            door: Door::Mcp,
            walk,
            context: None,
            full,
            expand,
            budget: DEFAULT_BUDGET,
            fallback: None,
        };
        crate::search::answer(&query, &OutlineCache::new(), &BloomFilterCache::new()).unwrap()
    }

    /// The answer holds what it shows as data: each site, the source of its
    /// caller when it expands, the second hop's rows and totals, and for a
    /// name with no call site, whether it appears at all.
    #[test]
    fn the_answer_holds_sites_their_source_and_the_second_hop() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "fn target() {}\nfn mid() {\n    target();\n}\nfn top() { mid(); }\n",
        )
        .unwrap();
        let query = Query {
            find: Find::Callers(Names::parse("target").unwrap()),
            door: Door::Mcp,
            walk: Walk::new(dir.path(), WalkConfig::default()),
            context: None,
            full: false,
            expand: 1,
            budget: DEFAULT_BUDGET,
            fallback: None,
        };
        let targets = ["target", "top", "absent"];
        let answer = answer(&targets, &query, &BloomFilterCache::new()).unwrap();

        let [
            CallerPart::Sites(CallSites {
                total,
                sites,
                impact: Some(impact),
                ..
            }),
            CallerPart::NoSites {
                name: Uncalled::Seen,
                ..
            },
            CallerPart::NoSites {
                name: Uncalled::Absent,
                ..
            },
        ] = &answer.parts[..]
        else {
            panic!("parts: target with sites, top seen, absent unseen");
        };
        assert_eq!((*total, sites.len()), (1, 1));
        let site = &sites[0];
        assert_eq!((site.line, site.caller.to_string()), (3, "mid".to_string()));
        let Some(CallerBody::Source(fence)) = &site.body else {
            panic!("the first site shows its caller's source");
        };
        let lines: Vec<u32> = fence
            .lines
            .iter()
            .map(|line| match line {
                FenceLine::Code(n, _) => *n,
                FenceLine::Gap(_) => 0,
            })
            .collect();
        assert_eq!(lines, [2, 3, 4]);
        let rows: Vec<(String, u32, &str)> = impact
            .functions
            .rows
            .iter()
            .map(|r| (r.function.to_string(), r.line, r.via.as_str()))
            .collect();
        assert_eq!(rows, [("top".to_string(), 5, "mid")]);
        assert_eq!((impact.functions.found, impact.affected), (1, 2));
    }

    /// A variable whose value makes the call is its caller by name, but
    /// `args()` in `other` calls something else: code calls no variable, only
    /// one that holds the function the call is in, as `mid` does here.
    #[test]
    fn the_second_hop_follows_a_variable_only_into_its_function() {
        for (file, source) in [
            (
                "a.py",
                "args = target()\nmid = wrap(lambda: target())\ndef top():\n    mid()\ndef other(args):\n    args()\n",
            ),
            (
                "a.js",
                "const args = target();\nconst mid = wrap(() => target());\nfunction top() { mid(); }\nfunction other(args) { args(); }\n",
            ),
            (
                "a.go",
                "package a\nvar args = target()\nvar mid = wrap(func() { target() })\nfunc top() { mid() }\nfunc other(args func()) { args() }\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(file), source).unwrap();
            let walk = Walk::new(dir.path(), WalkConfig::default());
            let out = callers_of("target", walk, 0, false);
            assert!(out.contains("[caller: args]"), "{out}");
            let hop = out.split_once("(2nd hop) --\n").expect("a second hop").1;
            assert!(hop.contains("-> mid"), "{hop}");
            assert!(!hop.contains("other"), "{hop}");
            assert!(hop.contains("2 functions affected"), "{hop}");
        }
    }

    /// Two types that define a method leave its calls unattributed. A type
    /// with a property of the name defines no method, so `top` calls `run`.
    #[test]
    fn a_property_of_a_methods_name_leaves_the_second_hop_its_calls() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.ts"),
            "class Service {\n  run() {\n    target();\n  }\n}\ninterface Options {\n  run: boolean;\n}\nfunction top(s: Service) {\n  s.run();\n}\n",
        )
        .unwrap();
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let out = callers_of("target", walk, 0, false);
        assert!(
            out.contains("top                  a.ts:10  -> run"),
            "{out}"
        );
    }

    /// The caller walk quit on a shared counter at 50 sites, so the header
    /// total was wherever the threads stopped: "175 call sites" for 625, and
    /// the sites listed changed from run to run.
    #[test]
    fn caller_totals_are_exact_and_identical_across_runs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("def.rs"), "pub fn hot() {}\n").unwrap();
        for f in 0..25 {
            let mut body = String::new();
            for i in 0..25 {
                let _ = writeln!(body, "fn caller_{f}_{i}() {{ hot(); }}");
            }
            std::fs::write(dir.path().join(format!("f{f:02}.rs")), body).unwrap();
        }
        let query = Query {
            find: Find::Callers(Names::parse("hot").unwrap()),
            door: Door::Mcp,
            walk: Walk::new(dir.path(), WalkConfig::default()),
            context: None,
            full: false,
            expand: 0,
            budget: DEFAULT_BUDGET,
            fallback: None,
        };
        // One bloom cache for every run, so the later runs meet it warm.
        let (cache, bloom) = (OutlineCache::new(), BloomFilterCache::new());
        let run = || crate::search::answer(&query, &cache, &bloom).unwrap();
        let first = run();
        assert!(
            first.contains("— 10 of 625 call sites"),
            "header must give the exact total:\n{first}"
        );
        for _ in 0..4 {
            assert_eq!(run(), first, "same output every run");
        }
        let full = callers_of("hot", Walk::new(dir.path(), WalkConfig::default()), 0, true);
        assert!(full.contains("— 100 of 625 call sites"), "{full}");
    }

    /// A list cut short must say so: 12 call sites with 10 shown said
    /// nothing about the other two. The list says where all 12 are.
    #[test]
    fn a_capped_caller_list_says_how_many_are_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let mut body = String::from("pub fn target_fn() {}\n");
        for i in 0..12 {
            let _ = writeln!(body, "fn c{i}() {{ target_fn(); }}");
        }
        std::fs::write(dir.path().join("lib.rs"), body).unwrap();
        let out = callers_of(
            "target_fn",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        assert!(out.contains("— 10 of 12 call sites"), "{out}");
        assert!(
            out.contains("\n\n## Every location\nlib.rs:2-13\n"),
            "{out}"
        );
        assert_eq!(out.matches("\n## lib.rs:").count(), 10);
    }

    /// A call on a line longer than the line width shows as a window around
    /// the called name, in the `->` line and in the expanded caller alike.
    #[test]
    fn a_call_on_a_long_line_shows_as_a_window_around_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let pad = (0..400)
            .map(|i| format!("v{i}"))
            .collect::<Vec<_>>()
            .join(" + ");
        std::fs::write(
            dir.path().join("lib.rs"),
            format!("pub fn target_fn() -> u32 {{ 1 }}\nfn caller() -> u32 {{\n{pad} + target_fn() + {pad}\n}}\n"),
        )
        .unwrap();
        let out = callers_of(
            "target_fn",
            Walk::new(dir.path(), WalkConfig::default()),
            1,
            false,
        );
        let cut: Vec<&str> = out.lines().filter(|l| l.ends_with(" chars]")).collect();
        assert_eq!(cut.len(), 2, "{out}");
        for line in cut {
            assert!(line.contains(" + target_fn() + "), "{line}");
            assert!(line.chars().count() < window::LINE_WIDTH + 30, "{line}");
        }
    }

    /// A call inside a macro's arguments is parsed as raw tokens in a
    /// `token_tree`, not a `call_expression`, so the call-expression patterns
    /// alone never saw it — `write!(out, "{}", alpha(1))` reported no caller at
    /// all. The negative fixture is the shape the token-tree pattern matches
    /// too loosely and `callee_filter` has to reject.
    #[test]
    fn callers_sees_calls_inside_macro_arguments() {
        let dir = tempfile::tempdir().unwrap();

        std::fs::write(
            dir.path().join("a.rs"),
            "fn alpha(_n: u32) {}\n\
             fn macro_arg_caller(out: &mut String) { let _ = write!(out, \"{}\", alpha(1)); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("b.rs"),
            "fn tuple_not_a_call() { assert_eq!(alpha, (1, 2)); }\n",
        )
        .unwrap();

        let result = callers_of(
            "alpha",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );

        assert!(
            result.contains("[caller: macro_arg_caller]"),
            "call site inside macro arguments not reported:\n{result}"
        );
        assert!(
            !result.contains("tuple_not_a_call"),
            "a bare token before a tuple must not count as a call:\n{result}"
        );
    }

    /// `call_text` shows the call's source line. When the capture's parent
    /// spans lines there is no one line that is the call, so it falls back to
    /// the callee's own line — in every language, not only Rust. A macro's
    /// token tree nearly always spans lines, so without this the call sites the
    /// token-tree pattern finds would render as a bare echo of the query.
    #[test]
    fn call_text_falls_back_to_the_callee_line_across_languages() {
        let dir = tempfile::tempdir().unwrap();

        std::fs::write(
            dir.path().join("wrapped.py"),
            "def target(n):\n    return n\n\ndef py_multi():\n    return target(\n        1,\n    )\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("wrapped.rs"),
            "fn target(n: u32) -> u32 { n }\n\
             fn rs_macro(out: &mut String) {\n\
             \x20   let _ = write!(\n\
             \x20       out,\n\
             \x20       \"{}\",\n\
             \x20       target(1),\n\
             \x20   );\n\
             }\n",
        )
        .unwrap();

        let result = callers_of(
            "target",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );

        assert!(
            result.contains("-> return target("),
            "a wrapped Python call should render its own line:\n{result}"
        );
        assert!(
            result.contains("-> target(1),"),
            "a call inside a multi-line macro should render its own line:\n{result}"
        );
    }

    /// Regression test: when there are more than `MAX_MATCHES` (10) hop-1 call
    /// sites but still <= `IMPACT_FANOUT_THRESHOLD` unique callers, the footer
    /// "N functions affected across 2 hops" must use the pre-truncation unique
    /// count, not the post-truncation count.
    ///
    /// Setup: 8 unique functions, each calling `target_fn` twice = 16 call
    /// sites. Truncation to `MAX_MATCHES=10` only keeps the first ~5 functions,
    /// dropping functions 6-8. The old code rebuilt the hop-1 set from
    /// `sorted_callers` AFTER truncation and undercounted. The fix uses
    /// `all_caller_names` (pre-truncation) which always holds 8.
    #[test]
    fn footer_count_uses_pre_truncation_caller_set() {
        let dir = tempfile::tempdir().unwrap();

        // 8 files: each declares one function that calls `target_fn` twice.
        // Total: 16 call sites from 8 unique caller names.
        // One hop-2 file calls caller_a_0 so the 2nd-hop block fires.
        for i in 0..8usize {
            let content = format!(
                "fn target_fn() {{}}\
                \nfn caller_a_{i}() {{ target_fn(); target_fn(); }}\
                \n"
            );
            std::fs::write(dir.path().join(format!("f{i}.rs")), content).unwrap();
        }
        std::fs::write(
            dir.path().join("hop2.rs"),
            "fn hop2_fn() { caller_a_0(); }\n",
        )
        .unwrap();

        let result = callers_of(
            "target_fn",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );

        let footer_line = result
            .lines()
            .find(|l| l.contains("functions affected across 2 hops"))
            .unwrap_or_else(|| panic!("footer line missing from output:\n{result}"));

        let reported: usize = footer_line
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap_or_else(|_| panic!("footer count not a number: {footer_line}"));

        // hop-1 = 8 (all_caller_names, pre-truncation); hop-2 = 1 (hop2_fn → caller_a_0).
        assert_eq!(
            reported, 9,
            "footer reported {reported} but expected exactly 9 (8 hop-1 + 1 hop-2); \
             old post-truncation rebuild would undercount: {footer_line}"
        );
    }

    /// The second hop finds the callers of each first-hop caller by its own
    /// name. A method's label carries its owner (`Service.run`); the call
    /// sites of that method name only `run`.
    #[test]
    fn second_hop_reaches_the_callers_of_a_method() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("service.ts"),
            "function target() { return 1; }\n\
             class Service {\n  run() { return target(); }\n}\n\
             function outer() {\n  const result = target();\n  return result;\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("app.ts"),
            "function app(s: Service) { return s.run(); }\n",
        )
        .unwrap();

        let result = callers_of(
            "target",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );

        assert!(result.contains("[caller: Service.run]"), "{result}");
        assert!(result.contains("[caller: outer]"), "{result}");
        let impact = result
            .split("-- impact (2nd hop) --")
            .nth(1)
            .unwrap_or_else(|| panic!("no 2nd-hop block:\n{result}"));
        assert!(impact.contains("app.ts:1"), "{result}");
    }

    /// A call names a method without its type, so when several types define
    /// that name the second hop cannot tell whose method a site reaches.
    /// Every class whose `__init__` calls `super().__init__()` would be
    /// listed as affected. The sites are counted on one line instead, and
    /// the real chain keeps its place.
    #[test]
    fn second_hop_counts_a_method_several_types_define_apart() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("routes.py"),
            "def target():\n    return 1\n\n\
             class Route:\n    def __init__(self):\n        target()\n\n\
             def helper():\n    return target()\n\n\
             def app():\n    return helper()\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("models.py"),
            "class Base:\n    def __init__(self):\n        pass\n\n\
             class First(Base):\n    def __init__(self):\n        super().__init__()\n\n\
             class Second(Base):\n    def __init__(self):\n        super().__init__()\n",
        )
        .unwrap();

        let result = callers_of(
            "target",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );

        assert!(result.contains("[caller: Route.__init__]"), "{result}");
        let impact = result
            .split("-- impact (2nd hop) --")
            .nth(1)
            .unwrap_or_else(|| panic!("no 2nd-hop block:\n{result}"));
        assert!(impact.contains("app "), "{result}");
        assert!(impact.contains("-> helper"), "{result}");
        assert!(!impact.contains("First.__init__"), "{result}");
        assert!(!impact.contains("Second.__init__"), "{result}");
        assert!(
            impact.contains("__init__: 2 call sites, not attributed (4 types define it)"),
            "{result}"
        );
        assert!(
            impact.contains("3 functions affected across 2 hops."),
            "{result}"
        );
    }

    /// A caller label names its owner (`Engine.handle`), and passing one back
    /// to callers found nothing: no call site is written that way. A
    /// qualified target is looked up by its name, and the header says so.
    #[test]
    fn a_qualified_target_finds_the_calls_of_its_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("engine.go"),
            "package gin\n\ntype Engine struct{}\n\nfunc (e *Engine) handle() {}\n\n\
             func (e *Engine) ServeHTTP() {\n\te.handle()\n}\n",
        )
        .unwrap();
        let bare = callers_of(
            "handle",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        assert!(bare.contains("[caller: Engine.ServeHTTP]"), "{bare}");
        for target in ["Engine.handle", "Engine::handle"] {
            let out = callers_of(
                target,
                Walk::new(dir.path(), WalkConfig::default()),
                0,
                false,
            );
            assert!(out.contains(&format!("# Callers of \"{target}\"")), "{out}");
            assert!(out.contains("— 1 call site"), "{out}");
            assert!(
                out.contains("engine.go:8 [caller: Engine.ServeHTTP]"),
                "{out}"
            );
            assert!(out.contains(&calls_by_name_note("handle")), "{out}");
        }
        let multi = callers_of(
            "Engine.handle,ServeHTTP",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        assert!(
            multi.contains("# Callers of \"Engine.handle\" in"),
            "{multi}"
        );
        assert!(
            multi.contains("engine.go:8 [caller: Engine.ServeHTTP]"),
            "{multi}"
        );
    }

    /// A qualified target's header says its calls were matched by name only
    /// when some call site's syntax does not name the target's owner. Each
    /// target of a comma query is judged by its own owner.
    #[test]
    fn a_qualified_target_says_it_matched_by_name_only_when_a_call_may_be_another_owners() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("engine.rs"),
            "pub struct Engine;\npub struct Other;\n\
             impl Engine {\n    fn helper() {}\n    fn run(&self) {\n        Self::helper();\n    }\n}\n\
             impl Other {\n    fn helper() {}\n}\n\
             pub fn go() {\n    Engine::helper();\n}\n",
        )
        .unwrap();
        let note = calls_by_name_note("helper");
        for (target, by_name) in [("Engine::helper", false), ("Other.helper", true)] {
            let out = callers_of(
                target,
                Walk::new(dir.path(), WalkConfig::default()),
                0,
                false,
            );
            assert!(out.contains("— 2 call sites"), "{out}");
            assert_eq!(out.contains(&note), by_name, "{out}");
        }
        let multi = callers_of(
            "Engine::helper,Other.helper",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        let other = multi.find("# Callers of \"Other.helper\"").unwrap();
        assert!(!multi[..other].contains(&note), "{multi}");
        assert!(multi[other..].contains(&note), "{multi}");
    }

    /// The second hop traces a method by its name alone. When one type in
    /// the repository defines the name, a call on any other receiver (a
    /// `dict.get` for `Cache.get`) counts as reaching it, so the affected
    /// total says the method calls were matched by name.
    #[test]
    fn a_second_hop_through_a_method_says_it_matched_by_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("cache.py"),
            "def fetch(key):\n    return key\n\n\nclass Cache:\n    def get(self, key):\n        return fetch(key)\n\n\n\
             def lookup(d):\n    return d.get(\"k\")\n",
        )
        .unwrap();
        let out = callers_of(
            "fetch",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        assert!(out.contains("[caller: Cache.get]"), "{out}");
        assert!(out.contains("lookup"), "{out}");
        assert!(
            out.contains("2 functions affected across 2 hops (method calls by name)"),
            "{out}"
        );

        // A second hop through plain functions has nothing to say.
        std::fs::write(
            dir.path().join("free.py"),
            "def leaf():\n    return 1\n\n\ndef mid():\n    return leaf()\n\n\ndef top():\n    return mid()\n",
        )
        .unwrap();
        let out = callers_of(
            "leaf",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        assert!(
            out.contains("2 functions affected across 2 hops.\n"),
            "{out}"
        );
    }

    /// The callers of a project's own `Error`: a test file calls the
    /// `Error` of the package it imports, which the answer leaves out and
    /// counts, whether or not a caller is left.
    #[test]
    fn a_caller_search_leaves_out_and_counts_the_calls_an_import_leads_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| std::fs::write(dir.path().join(file), text).unwrap();
        write("go.mod", "module example.com/gin\n");
        write(
            "errors.go",
            "package gin\n\nfunc Error() string { return \"\" }\n",
        );
        write(
            "errors_test.go",
            "package gin\n\nimport \"github.com/a/require\"\n\n\
             func TestError(t *testing.T) {\n\trequire.Error(t)\n\trequire.Error(t)\n}\n",
        );
        let callers = || {
            callers_of(
                "Error",
                Walk::new(dir.path(), WalkConfig::default()),
                0,
                false,
            )
        };
        let note = elsewhere_note(2, ["Error"]).unwrap();
        let out = callers();
        assert!(out.contains(&note), "{out}");
        assert!(!out.contains("errors_test.go"), "{out}");

        write("use.go", "package gin\n\nfunc use() { Error() }\n");
        let out = callers();
        assert!(out.contains(&format!("— 1 call site\n> {note}\n")), "{out}");
        assert!(!out.contains("errors_test.go"), "{out}");
    }

    /// The second hop takes the callers of `New`, a caller of the target,
    /// and `errors.New()` is none of them.
    #[test]
    fn a_second_hop_leaves_out_and_counts_the_calls_an_import_leads_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| std::fs::write(dir.path().join(file), text).unwrap();
        write("go.mod", "module example.com/gin\n");
        write(
            "gin.go",
            "package gin\n\nfunc setup() {}\n\nfunc New() { setup() }\n\nfunc Default() { New() }\n",
        );
        write(
            "fail.go",
            "package gin\n\nimport \"errors\"\n\nfunc fail() error { return errors.New(\"x\") }\n",
        );
        let out = callers_of(
            "setup",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        assert!(out.contains("2 functions affected across 2 hops."), "{out}");
        assert!(out.contains(&elsewhere_note(1, ["New"]).unwrap()), "{out}");
        assert!(!out.contains("fail.go"), "{out}");

        // They are counted when no call is left too.
        write(
            "gin.go",
            "package gin\n\nfunc setup() {}\n\nfunc New() { setup() }\n",
        );
        let out = callers_of(
            "setup",
            Walk::new(dir.path(), WalkConfig::default()),
            0,
            false,
        );
        assert!(out.contains("1 function affected across 2 hops."), "{out}");
        assert!(out.contains(&elsewhere_note(1, ["New"]).unwrap()), "{out}");
    }

    /// What a caller search of `target` in `files` says.
    fn callers_in(files: &[(&str, &str)], target: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in files {
            std::fs::write(dir.path().join(file), text).unwrap();
        }
        let walk = Walk::new(dir.path(), WalkConfig::default());
        callers_of(target, walk, 0, false)
    }

    /// A Ruby `run` is called from Ruby. The calls and the types of a `run`
    /// in Elixir and Rust are of other programs.
    #[test]
    fn a_second_hop_stays_in_the_language_of_the_caller() {
        let out = callers_in(
            &[
                (
                    "a.rb",
                    "class Job\n  def run\n    target\n    target()\n  end\nend\n",
                ),
                ("top.rb", "def top(job)\n  job.run()\nend\n"),
                (
                    "b.ex",
                    "defmodule Other do\n  def run(x), do: x\n  def go(x), do: run(x)\nend\n",
                ),
                (
                    "c.rs",
                    "struct A;\nimpl A {\n    fn run(&self) {}\n}\nfn go(a: A) { a.run() }\n",
                ),
            ],
            "target",
        );
        let hop = out.split_once("(2nd hop) --\n").expect("a second hop").1;
        assert!(hop.contains("top.rb:2  -> run"), "{hop}");
        assert!(
            !hop.contains("go") && !hop.contains("not attributed"),
            "{hop}"
        );
        assert!(hop.contains("2 functions affected across 2 hops"), "{hop}");
    }

    /// `x.data()` calls a member, never the type `data`.
    #[test]
    fn a_second_hop_follows_a_type_to_no_call_on_a_value() {
        let out = callers_in(
            &[
                ("a.cpp", "struct data { int n = target(); };\n"),
                ("b.cpp", "int member(vec x) { return x.data(); }\n"),
                ("c.cpp", "void make() { data(); }\n"),
            ],
            "target",
        );
        let hop = out.split_once("(2nd hop) --\n").expect("a second hop").1;
        assert!(hop.contains("make"), "{hop}");
        assert!(!hop.contains("member"), "{hop}");
    }

    /// Where nothing calls the caller but a file too large to read names it,
    /// the second hop says so.
    #[test]
    fn a_second_hop_that_found_nothing_names_the_file_it_did_not_read() {
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
        let big = format!("{pad}fn b() {{ mid(); }}\n");
        let files = [
            ("lib.rs", "fn target() {}\nfn mid() { target(); }\n"),
            ("big.rs", &big),
        ];
        let out = callers_in(&files, "target");
        let hop = out.split_once("(2nd hop) --\n").expect("a second hop").1;
        assert!(
            hop.contains("contains `mid` and was not searched: big.rs"),
            "{hop}"
        );
        assert!(
            hop.contains("at least 1 function affected across 2 hops"),
            "{hop}"
        );
    }

    /// The count of the rows left out is a lower bound where the total is.
    #[test]
    fn the_rows_a_partial_second_hop_leaves_out_are_a_lower_bound() {
        let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
        let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
        let big = format!("{pad}fn b() {{ mid(); }}\n");
        let mut calls = String::from("fn target() {}\nfn mid() { target(); }\n");
        for i in 0..IMPACT_MAX_RESULTS + 5 {
            let _ = writeln!(calls, "fn top{i}() {{ mid(); }}");
        }
        let out = callers_in(&[("lib.rs", &calls), ("big.rs", &big)], "target");
        assert!(out.contains("  ... and at least 5 more\n"), "{out}");
    }

    /// A merge conflict is parsed on one side alone, and the other may call.
    #[test]
    fn a_caller_search_names_the_unread_side_of_a_conflict() {
        let uncalled = UNREAD_THEIRS_FIXTURE.replacen("    shared();\n", "", 1);
        for (conflict, note) in [
            (
                UNREAD_THEIRS_FIXTURE,
                "> 1 side of a merge conflict holds a call of `shared` and was not read: c.rs:7-8\n",
            ),
            (
                uncalled.as_str(),
                "> 1 side of a merge conflict holds a call of `shared` and was not read: c.rs:6-7\n",
            ),
        ] {
            let out = callers_in(&[("c.rs", conflict)], "shared");
            assert!(out.contains(note), "{out}");
        }
    }

    /// The `->` line is all of a caller that is one line, so its source would
    /// say it twice, and one blank line stands before the footer.
    #[test]
    fn a_caller_of_one_line_shows_no_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = "const app = target();\nfunction top() {\n  target();\n}\n";
        std::fs::write(dir.path().join("a.js"), source).unwrap();
        let walk = Walk::new(dir.path(), WalkConfig::default());
        let out = callers_of("target", walk, 1, false);
        assert_eq!(out.matches("const app = target();").count(), 1, "{out}");
        assert!(out.contains("```a.js:2-4\n"), "{out}");
        let (before, _) = out.rsplit_once("\n(~").unwrap();
        assert!(before.ends_with("```\n"), "{out}");
    }
}
