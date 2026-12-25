//! What a budget keeps of a search answer, of one part and of several.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::SystemTime;

use grep_regex::RegexMatcher;
use rayon::prelude::*;

use tilth_core::{BloomFilterCache, LineRange, Walk, WalkConfig};

use super::*;
use crate::search::answer::{Body, Fence, FenceLine, Rows, Uses};
use crate::search::callers;
use crate::types::{FacetKind, FileMatches, Hit, HitKind, SearchResult, Skipped, UsagesAre};

/// Numbers that vary from one answer to the next, the same on every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from((self.0 >> 33) % sides).unwrap()
    }
}

/// What one entry of a generated answer is.
#[derive(Clone, Copy, Debug)]
enum Shape {
    Bare,
    /// A body of this many fence lines.
    Source(u32),
    /// A pointer at the body of an earlier entry.
    Above(usize),
    Group,
    Test,
}

/// A search's facts holding a hit per item of `shapes`, each a
/// definition on its own line, of its own file, numbered from `first`,
/// unless it points at an earlier one; then two usages per item, for a
/// group.
fn facts(shapes: &[Shape], first: usize) -> SearchResult {
    let file = |i: usize| PathBuf::from(format!("/r/pkg/file_{i:02}.rs"));
    let mut matches: Vec<Hit> = (0..shapes.len())
        .map(|i| {
            let kind = HitKind::Definition {
                name: "target".to_owned(),
                range: LineRange::new(1, 41).unwrap(),
                weight: 100,
            };
            let path = match shapes[i] {
                Shape::Above(target) => file(target),
                _ => file(first + i),
            };
            let line = u32::try_from(i).unwrap() + 1;
            Hit::new(
                &path,
                line,
                "pub fn target() {",
                true,
                400,
                SystemTime::UNIX_EPOCH,
                kind,
            )
        })
        .collect();
    for i in 0..shapes.len() {
        let usage = |line| {
            Hit::new(
                &file(first + i),
                line,
                "  target();",
                false,
                400,
                SystemTime::UNIX_EPOCH,
                HitKind::Usage,
            )
        };
        matches.extend([usage(60), usage(61)]);
    }
    SearchResult {
        query: "target".to_owned(),
        scope: PathBuf::from("/r"),
        searched: PathBuf::from("/r"),
        total_found: shapes.len() + 7,
        definitions: shapes.len(),
        candidates: shapes.len(),
        usages: 7,
        usages_are: UsagesAre::Name,
        facet_totals: [shapes.len() + 7, 0, 0, 0, 0],
        matches,
        places: [].into(),
        skipped: Skipped::default(),
        past_line_bound: Vec::new(),
        held: vec!["target".to_owned()],
        other_owners: Vec::new(),
        hits: RegexMatcher::new("target").unwrap(),
    }
}

/// The entry of `shape` over the `i`th hit of `facts`, its group of
/// usages after the definitions.
fn entry<'a>(facts: &'a SearchResult, shapes: &[Shape], i: usize) -> Entry<'a> {
    let hit = &facts.matches[i];
    let fence = |lines: u32| Fence {
        range: LineRange::new(1, 41).unwrap(),
        lines: (1..=lines)
            .map(|n| FenceLine::Code(n, format!("    let step_{n} = {n};")))
            .collect(),
    };
    let one = |code: Option<Source>| Entry::Definition {
        hit,
        range: LineRange::new(1, 41).unwrap(),
        owner: None,
        section: None,
        body: code.map(|code| Body {
            code,
            uses: Uses::default(),
        }),
    };
    match shapes[i] {
        Shape::Bare => one(None),
        Shape::Source(lines) => one(Some(Source::Here(fence(lines)))),
        // Every hit of the tests is a definition on the same lines.
        Shape::Above(_) => one(Some(Source::Above { of: 1 })),
        Shape::Group => {
            let usages = shapes.len() + 2 * i;
            Entry::Usages {
                hits: vec![hit, &facts.matches[usages], &facts.matches[usages + 1]],
                scope: Some("function caller".to_owned()),
                around: None,
            }
        }
        Shape::Test => Entry::Test(hit),
    }
}

/// Shapes of up to twelve entries, numbered from `first`, an `Above`
/// only after the `Source` it points at, here or among an earlier
/// part's `earlier`.
fn shapes(dice: &mut Dice, first: usize, earlier: &[usize]) -> Vec<Shape> {
    let n = 1 + dice.roll(12);
    let mut shapes = Vec::new();
    for _ in 0..n {
        let sources: Vec<usize> = (0..shapes.len())
            .filter(|&j| matches!(shapes[j], Shape::Source(_)))
            .map(|j| first + j)
            .chain(earlier.iter().copied())
            .collect();
        let shape = match dice.roll(6) {
            0 => Shape::Bare,
            1 | 2 => Shape::Source(u32::try_from(dice.roll(120)).unwrap()),
            3 if !sources.is_empty() => Shape::Above(sources[dice.roll(sources.len() as u64)]),
            3 | 4 => Shape::Group,
            _ => Shape::Test,
        };
        shapes.push(shape);
    }
    shapes
}

/// A location list of `n` rows, of lines or of counts.
fn list(n: usize) -> Option<Locations> {
    let path = |i: usize| PathBuf::from(format!("/r/pkg/file_{i:02}.rs"));
    let rows = if n.is_multiple_of(2) {
        let lines = |i: usize| vec![3; 1 + i % 2];
        let file = |i| FileMatches {
            path: path(i),
            lines: lines(i),
        };
        Rows::Lines((0..n).map(file).collect())
    } else {
        Rows::Counts {
            first: (0..n).map(|i| (path(i), 40 - i)).collect(),
            more_files: n % 3,
            more_matches: n % 3 * 5,
        }
    };
    Locations { rows, kept: n }.first(n)
}

/// A part over `facts`, faceted past five entries, with an overview
/// when `overview`, and a location list of up to 30 rows.
fn part<'a>(facts: &'a SearchResult, shapes: &[Shape], overview: bool) -> Part<'a> {
    let entries: Vec<Entry<'a>> = (0..shapes.len()).map(|i| entry(facts, shapes, i)).collect();
    let layout = if entries.len() > 5 {
        let mut facets = FacetKind::ALL.map(|kind| Facet {
            kind,
            entries: Vec::new(),
        });
        facets[FacetKind::Definitions as usize].entries = entries;
        Layout::Faceted(facets)
    } else {
        Layout::Linear(entries)
    };
    Part {
        facts,
        other_reading: None,
        overview: overview.then(|| crate::search::answer::Overview {
            path: PathBuf::from("/r/target.rs"),
            lines: 120,
            outline: "[1-40]   fn target\n[42-120] fn other".into(),
        }),
        layout,
        locations: list(shapes.len() * 7 % 31),
        left_out: None,
    }
}

fn len(part: &Part<'_>) -> usize {
    let mut out = String::new();
    print::part(&mut out, part);
    out.len()
}

/// `part` fitted alone to `room`.
fn fit(part: Part<'_>, room: usize) -> Part<'_> {
    super::parts(vec![part], room, 1500, len).pop().unwrap()
}

/// The line of each kept entry's first hit, of those whose body shows,
/// and how many rows of the location list are kept.
fn kept(part: &Part<'_>) -> (HashSet<u32>, HashSet<u32>, usize) {
    let (mut heads, mut bodies) = (HashSet::new(), HashSet::new());
    for entry in part.layout.entries() {
        let (hit, body) = match entry {
            Entry::Definition { hit, body, .. } => (*hit, body.is_some()),
            Entry::Usages { hits, around, .. } => (hits[0], around.is_some()),
            Entry::Test(hit) => (*hit, false),
        };
        if body {
            bodies.insert(hit.line);
        }
        heads.insert(hit.line);
    }
    let rows = part.locations.as_ref().map_or(0, |list| list.kept);
    (heads, bodies, rows)
}

/// Rooms from 0 to 12,000 bytes, rising.
fn rooms() -> impl Iterator<Item = usize> {
    (0..=12_000).step_by(80)
}

/// Each of 100 generated answers, every third with an overview.
fn answers() -> impl Iterator<Item = (Vec<Shape>, bool)> {
    let mut dice = Dice(553);
    (0..100).map(move |answer| (shapes(&mut dice, 0, &[]), answer % 3 == 0))
}

/// Every generated answer, whole and as the fit returns it, at every
/// room.
fn each_fit(check: impl Fn(&Part<'_>, usize, &Part<'_>)) {
    for (shapes, overview) in answers() {
        let facts = facts(&shapes, 0);
        let whole = part(&facts, &shapes, overview);
        for room in rooms() {
            check(&whole, room, &fit(part(&facts, &shapes, overview), room));
        }
    }
}

/// A head longer than all the others waits behind them, and so does a
/// first body longer than all the heads after the first; one longer than
/// the location list waits behind that too.
#[test]
fn a_long_step_goes_after_the_shorter_ones_it_would_hold_back() {
    use Step::{Body, Head, Row, Section};
    let heads = [10, 500, 20, 20];
    let bodies = [true, false, true, false];
    assert_eq!(
        order(&heads, &bodies, Some(30), (2, 25), true),
        [
            Head(0),
            Body(0),
            Head(2),
            Head(3),
            Head(1),
            Row(0),
            Row(1),
            Section,
            Body(2)
        ]
    );
    assert_eq!(
        order(&heads, &bodies, Some(1000), (2, 25), true),
        [
            Head(0),
            Head(2),
            Head(3),
            Head(1),
            Row(0),
            Row(1),
            Body(0),
            Section,
            Body(2)
        ]
    );
    assert_eq!(
        order(&[10, 20], &[true, false], Some(1000), (1, 1000), false),
        [Head(0), Head(1), Body(0), Row(0)]
    );
    assert_eq!(
        order(&[10], &[true], Some(1000), (0, 0), false),
        [Head(0), Body(0)]
    );
}

/// A head a few bytes longer than the one after it keeps its rank: it
/// waits only when it outweighs every other head together.
#[test]
fn a_head_keeps_its_rank_unless_it_outweighs_all_the_others() {
    use Step::Head;
    let ranked = [Head(0), Head(1), Head(2), Head(3)];
    assert_eq!(
        order(&[10, 20, 25, 20], &[false; 4], None, (0, 0), false),
        ranked
    );
    assert_eq!(
        order(&[10, 30, 25, 20], &[false; 4], None, (0, 0), false),
        ranked
    );
}

/// A first body that may not lead, as a caller site's, comes after
/// every head and the location list, however short it is.
#[test]
fn a_body_that_may_not_lead_follows_every_head_and_the_list() {
    use Step::{Body, Head, Row, Section};
    assert_eq!(
        order(&[10, 20, 20], &[true, true, false], None, (1, 9), true),
        [Head(0), Head(1), Head(2), Row(0), Section, Body(0), Body(1)]
    );
}

/// A caller fit keeps every call site before it keeps any caller's
/// source, at every budget.
#[test]
fn a_caller_fit_shows_every_site_before_any_source() {
    let tree = crate::search::spec_tests::Tree::new();
    let targets = ["new", "route"];
    let query = crate::search::Query {
        find: crate::search::Find::Text(""),
        door: crate::search::Door::Mcp,
        walk: Walk::new(&tree.scope, WalkConfig::default()),
        context: None,
        full: true,
        expand: 3,
        budget: 0,
        fallback: None,
    };
    let bloom = BloomFilterCache::new();
    let answer = || callers::answer(&targets, &query, &bloom).unwrap();
    let whole = answer();
    for budget in (100..=4000).step_by(50) {
        let fitted = super::callers(answer(), crate::fit::bytes(budget), budget);
        for (part, whole) in fitted.parts.iter().zip(&whole.parts) {
            let (CallerPart::Sites(part), CallerPart::Sites(whole)) = (part, whole) else {
                continue;
            };
            let sources = part.sites.iter().filter(|s| s.body.is_some()).count();
            assert!(
                sources == 0 || part.sites.len() == whole.sites.len(),
                "`{}` at {budget}: {sources} sources over {} of {} sites",
                part.target,
                part.sites.len(),
                whole.sites.len()
            );
        }
    }
}

#[test]
fn the_fit_is_within_its_room_or_holds_only_the_floor() {
    each_fit(|_, room, fitted| {
        let floor = fitted.counts() == [0; 4];
        assert!(
            len(fitted) <= room || floor,
            "{} bytes in {room}",
            len(fitted)
        );
    });
}

#[test]
fn a_larger_room_keeps_every_hit_and_body_a_smaller_one_kept() {
    for (shapes, overview) in answers() {
        let facts = facts(&shapes, 0);
        let mut before = (HashSet::new(), HashSet::new(), 0);
        for room in rooms() {
            let now = kept(&fit(part(&facts, &shapes, overview), room));
            assert!(
                before.0.is_subset(&now.0),
                "{shapes:?} loses a hit at {room}"
            );
            assert!(
                before.1.is_subset(&now.1),
                "{shapes:?} loses a body at {room}"
            );
            assert!(before.2 <= now.2, "{shapes:?} loses a row at {room}");
            before = now;
        }
    }
}

/// A location list takes no room from the matches: every one a part cut
/// without the list shows, the first above all, it shows with it.
#[test]
fn a_location_list_costs_no_match_a_cut_part_showed_without_it() {
    for (shapes, overview) in answers() {
        let facts = facts(&shapes, 0);
        for room in rooms() {
            let mut without = part(&facts, &shapes, overview);
            without.locations = None;
            let without = fit(without, room);
            let with = kept(&fit(part(&facts, &shapes, overview), room));
            assert!(
                without.left_out.is_none() || kept(&without).0.is_subset(&with.0),
                "{shapes:?} loses a hit at {room}"
            );
        }
    }
}

#[test]
fn a_pointer_up_keeps_the_body_it_points_at() {
    each_fit(|_, _, fitted| {
        let mut sources = HashSet::new();
        for entry in fitted.layout.entries() {
            let Entry::Definition {
                hit,
                body: Some(body),
                ..
            } = entry
            else {
                continue;
            };
            match body.code {
                Source::Here(_) => {
                    sources.insert(&hit.path);
                }
                Source::Above { .. } => {
                    assert!(sources.contains(&hit.path), "line {}", hit.line);
                }
            }
        }
    });
}

#[test]
fn a_room_below_the_floor_keeps_the_floor_and_counts_the_rest() {
    each_fit(|whole, room, fitted| {
        if room > 0 {
            return;
        }
        assert_eq!(fitted.counts(), [0; 4]);
        let left = fitted.left_out.expect("a cut part says what it left out");
        let hits: usize = whole.layout.entries().map(Entry::hits).sum();
        let bodies = whole.layout.entries().filter(|e| e.has_body()).count();
        let rows = whole.locations.as_ref().map_or(0, |list| list.kept);
        let sections = usize::from(whole.overview.is_some());
        assert_eq!(
            (left.hits, left.rows, left.bodies, left.sections),
            (hits, rows, bodies, sections)
        );
    });
}

#[test]
fn a_part_that_fits_is_returned_whole() {
    each_fit(|whole, room, fitted| {
        if len(whole) <= room {
            assert!(fitted.left_out.is_none());
            assert_eq!(len(fitted), len(whole));
        }
    });
}

/// Answers of two to five parts, every third part with an overview, a
/// later part's pointers aimed at an earlier part's bodies too: the
/// shapes of each part and its facts.
fn several() -> impl Iterator<Item = (Vec<Vec<Shape>>, Vec<SearchResult>)> {
    let mut dice = Dice(589);
    (0..60).map(move |_| {
        let (mut parts, mut sources) = (Vec::new(), Vec::new());
        let mut found = Vec::new();
        for _ in 0..2 + dice.roll(4) {
            let first = parts.iter().map(Vec::len).sum();
            let part = shapes(&mut dice, first, &sources);
            sources.extend(
                (0..part.len())
                    .filter(|&j| matches!(part[j], Shape::Source(_)))
                    .map(|j| first + j),
            );
            found.push(facts(&part, first));
            parts.push(part);
        }
        (parts, found)
    })
}

fn parts_of<'a>(shapes: &[Vec<Shape>], facts: &'a [SearchResult]) -> Vec<Part<'a>> {
    (0..shapes.len())
        .map(|i| part(&facts[i], &shapes[i], i % 3 == 2))
        .collect()
}

/// Every generated answer of several parts, whole and as the fit returns
/// it, at every room. The answers are fitted side by side.
fn each_several_fit(check: impl Fn(&[Part<'_>], usize, &[Part<'_>]) + Sync) {
    several().par_bridge().for_each(|(shapes, facts)| {
        let whole = parts_of(&shapes, &facts);
        for room in rooms() {
            check(
                &whole,
                room,
                &super::parts(parts_of(&shapes, &facts), room, 1500, len),
            );
        }
    });
}

#[test]
fn parts_fit_together_or_hold_only_their_floors_and_each_keeps_its_header() {
    each_several_fit(|whole, room, fitted| {
        assert_eq!(fitted.len(), whole.len());
        assert!(
            fitted
                .iter()
                .zip(whole)
                .all(|(f, w)| std::ptr::eq(f.facts, w.facts))
        );
        let used: usize = fitted.iter().map(len).sum();
        let floors = fitted.iter().all(|p| p.counts() == [0; 4]);
        assert!(used <= room || floors, "{used} bytes in {room}");
    });
}

#[test]
fn a_larger_room_keeps_every_hit_and_body_of_every_part_a_smaller_one_kept() {
    several().par_bridge().for_each(|(shapes, facts)| {
        let mut before: Vec<(HashSet<u32>, HashSet<u32>, usize)> = Vec::new();
        for room in rooms() {
            let now: Vec<_> = super::parts(parts_of(&shapes, &facts), room, 1500, len)
                .iter()
                .map(kept)
                .collect();
            for (i, (was, is)) in before.iter().zip(&now).enumerate() {
                assert!(
                    was.0.is_subset(&is.0),
                    "part {i} of {shapes:?} loses a hit at {room}"
                );
                assert!(
                    was.1.is_subset(&is.1),
                    "part {i} of {shapes:?} loses a body at {room}"
                );
                assert!(
                    was.2 <= is.2,
                    "part {i} of {shapes:?} loses a row at {room}"
                );
            }
            before = now;
        }
    });
}

#[test]
fn a_pointer_up_keeps_the_body_it_points_at_in_any_part() {
    each_several_fit(|_, room, fitted| {
        let mut sources = HashSet::new();
        for entry in fitted.iter().flat_map(|part| part.layout.entries()) {
            let Entry::Definition {
                hit,
                body: Some(body),
                ..
            } = entry
            else {
                continue;
            };
            match body.code {
                Source::Here(_) => {
                    sources.insert(&hit.path);
                }
                Source::Above { .. } => {
                    assert!(sources.contains(&hit.path), "line {} at {room}", hit.line);
                }
            }
        }
    });
}

/// A copy of `part`, to fit apart from it.
fn copy<'a>(part: &Part<'a>) -> Part<'a> {
    let layout = match &part.layout {
        Layout::Linear(list) => Layout::Linear(list.clone()),
        Layout::Faceted(facets) => Layout::Faceted(facets.each_ref().map(|f| Facet {
            kind: f.kind,
            entries: f.entries.clone(),
        })),
    };
    Part {
        overview: part.overview.clone(),
        layout,
        locations: part.locations.clone(),
        ..*part
    }
}

/// The fit across parts keeps every hit and every source that fitting
/// each part alone to an equal share of the room keeps, when each part's
/// floor fits its share. A pointer waits for its body, and meanwhile
/// other parts may take its room. A share that holds a part whole needs
/// no room for the line that says what a cut left out, which can be
/// longer than the steps it counts.
#[test]
fn no_part_keeps_less_than_an_equal_share_of_the_room_keeps() {
    each_several_fit(|whole, room, fitted| {
        let share = room / whole.len();
        let alone: Vec<Part<'_>> = whole
            .iter()
            .map(|part| (len(&fit(copy(part), 0)) <= share).then(|| fit(copy(part), share)))
            .collect::<Option<_>>()
            .unwrap_or_default();
        for (i, ((part, alone), fitted)) in whole.iter().zip(&alone).zip(fitted).enumerate() {
            let pointers: HashSet<u32> = part
                .layout
                .entries()
                .filter_map(|entry| match entry {
                    Entry::Definition {
                        hit,
                        body:
                            Some(Body {
                                code: Source::Above { .. },
                                ..
                            }),
                        ..
                    } => Some(hit.line),
                    _ => None,
                })
                .collect();
            let uncut = alone.left_out.is_none();
            let (alone, joint) = (kept(alone), kept(fitted));
            assert!(
                uncut
                    || alone.0.is_subset(&joint.0)
                        && alone.2 <= joint.2
                        && alone
                            .1
                            .difference(&pointers)
                            .all(|line| joint.1.contains(line)),
                "part {i} of {} at {room}: {alone:?} alone, {joint:?} together",
                whole.len()
            );
        }
    });
}
