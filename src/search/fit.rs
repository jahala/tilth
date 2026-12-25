//! Cuts a search answer to a budget. Each part of an answer orders its
//! steps once. The fit then takes steps across the parts, each time the next
//! step of the part that is shortest after it, and stops at the first that
//! does not fit. Which step comes next does not depend on the budget, so a
//! larger budget keeps every step a smaller one kept. It reads nothing, and
//! prints only to measure.

use std::collections::HashMap;

use super::answer::{
    CallSites, CallerBody, CallerPart, Callers, Entry, Facet, Layout, LeftOut, Locations, Part,
    Site, Source,
};
use super::{ShownBody, print};

/// One thing a fit keeps or leaves out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The `n`th hit's line, under a heading of its own or its group's, a
    /// test line, or a call site.
    Head(usize),
    /// The source under the entry whose first hit is the `n`th, or its
    /// pointer to a body above.
    Body(usize),
    /// The `n`th row of the location list.
    Row(usize),
    /// A part's file overview, or a caller part's second hop.
    Section,
}

/// What an answer shows below a hit.
#[derive(Clone, PartialEq, Eq)]
enum Below {
    Nothing,
    /// The lines around usages, which nothing points at.
    Around,
    /// The body of a definition or a caller.
    Source(ShownBody),
    /// A pointer at that body higher up. It is taken only after the body.
    Above(ShownBody),
}

/// What a part holds that a fit can leave out.
#[derive(Default)]
struct Shape {
    /// What each hit, or each call site, has below it. A group's source is
    /// its first hit's.
    below: Vec<Below>,
    /// How many rows the location list has.
    rows: usize,
    section: bool,
    /// Whether the first body may come before the other heads. A caller
    /// search's list of sites is its point, so every site comes first.
    lead: bool,
}

/// The steps of a part, from the bytes each hit's head adds (`heads`),
/// whether each hit has a body (`bodies`), the bytes the first body adds
/// when it may lead (`first_body`), and how many rows the location list has
/// and the bytes they add (`list`). The first hit comes first, then its
/// body, the other hits in print order and the list, then the section
/// when there is one and the other bodies in print order. A head that adds
/// more than all the other heads together goes after them; a first body
/// that adds more than all the heads after the first goes after them, and
/// one that adds more than the list too goes after the list: one long step
/// does not hold back every shorter one. A pointer to a body above points
/// at an earlier hit, so it follows that body.
fn order(
    heads: &[usize],
    bodies: &[bool],
    mut first_body: Option<usize>,
    list: (usize, usize),
    section: bool,
) -> Vec<Step> {
    let total: usize = heads.iter().sum();
    let others = total - heads.first().unwrap_or(&0);
    let rest = usize::from(first_body.is_some());
    let mut body_within = |bytes: usize| {
        let body = first_body.take_if(|size| *size <= bytes);
        body.map(|_| Step::Body(0))
    };
    let mut steps: Vec<Step> = (0..heads.len().min(1)).map(Step::Head).collect();
    steps.extend(body_within(others));
    let (late, early): (Vec<usize>, Vec<usize>) =
        (1..heads.len()).partition(|&i| heads[i] > total - heads[i]);
    steps.extend(early.into_iter().chain(late).map(Step::Head));
    let (rows, bytes) = list;
    steps.extend(body_within(bytes));
    steps.extend((0..rows).map(Step::Row));
    steps.extend(body_within(usize::MAX));
    steps.extend(section.then_some(Step::Section));
    steps.extend((rest..bodies.len()).filter(|&i| bodies[i]).map(Step::Body));
    steps
}

/// The order of a part's steps, from the bytes `printed` prints of the part
/// with a set of them.
fn steps(shape: &Shape, printed: impl Fn(&[Step]) -> usize) -> Vec<Step> {
    let floor = printed(&[]);
    let bodies: Vec<bool> = shape.below.iter().map(|b| *b != Below::Nothing).collect();
    let heads: Vec<usize> = (0..bodies.len())
        .map(|i| printed(&[Step::Head(i)]).saturating_sub(floor))
        .collect();
    let first_body = (shape.lead && bodies.first() == Some(&true)).then(|| {
        let first = printed(&[Step::Head(0)]);
        printed(&[Step::Head(0), Step::Body(0)]).saturating_sub(first)
    });
    let rows: Vec<Step> = (0..shape.rows).map(Step::Row).collect();
    let list = (shape.rows, printed(&rows).saturating_sub(floor));
    order(&heads, &bodies, first_body, list, shape.section)
}

/// `parts` whole when their printed lengths, by `len`, add up to `room`
/// bytes or less. Otherwise each part keeps the steps the fit takes: each
/// time, of every part's first step in its order not yet taken, the one that
/// leaves its part shortest, until the first that passes the room. A pointer
/// waits until the body it points at is taken, and the steps after it go on.
/// Which step comes next does not depend on the room, so a larger room keeps
/// every step a smaller one kept. A part stops only when its next step would
/// leave it longer than the parts that took theirs, so when each part's
/// floor fits an equal share of the room, a part keeps all that share keeps
/// but a pointer, unless the share holds the part whole. The headers and
/// notes are kept however little fits.
fn cut<A>(
    parts: Vec<A>,
    shapes: &[Shape],
    room: usize,
    keep: impl Fn(&A, &[Step]) -> A,
    len: impl Fn(&A) -> usize,
) -> Vec<A> {
    if parts.iter().map(&len).sum::<usize>() <= room {
        return parts;
    }
    let mut sources = HashMap::new();
    for (p, shape) in shapes.iter().enumerate() {
        for (i, below) in shape.below.iter().enumerate() {
            if let Below::Source(at) = below {
                sources.entry(at).or_insert((p, i));
            }
        }
    }
    let printed = |i: usize, steps: &[Step]| len(&keep(&parts[i], steps));
    let orders: Vec<Vec<Step>> = (0..parts.len())
        .map(|i| steps(&shapes[i], |s| printed(i, s)))
        .collect();
    // Part `i`'s next step and its length with it, given the steps `kept`.
    let next = |i: usize, kept: &[Vec<Step>]| {
        let ready = |step: &&Step| {
            let waits = match **step {
                Step::Body(hit) => match &shapes[i].below[hit] {
                    Below::Above(at) => sources.get(at),
                    _ => None,
                },
                _ => None,
            };
            !kept[i].contains(step) && waits.is_none_or(|&(p, h)| kept[p].contains(&Step::Body(h)))
        };
        let step = *orders[i].iter().find(ready)?;
        Some((step, printed(i, &[&kept[i][..], &[step]].concat())))
    };
    let mut kept = vec![Vec::new(); parts.len()];
    let mut used: Vec<usize> = (0..parts.len()).map(|i| printed(i, &[])).collect();
    let mut ahead: Vec<_> = (0..parts.len()).map(|i| next(i, &kept)).collect();
    while let Some((i, (step, longer))) = (0..parts.len())
        .filter_map(|i| ahead[i].map(|next| (i, next)))
        .min_by_key(|&(_, (_, longer))| longer)
    {
        if used.iter().sum::<usize>() - used[i] + longer > room {
            break;
        }
        used[i] = longer;
        kept[i].push(step);
        // A body taken may free a pointer in another part.
        for (j, ahead) in ahead.iter_mut().enumerate() {
            if j == i || matches!(step, Step::Body(_)) {
                *ahead = next(j, &kept);
            }
        }
    }
    parts
        .iter()
        .zip(&kept)
        .map(|(part, steps)| keep(part, steps))
        .collect()
}

/// `parts` fitted together within `room` bytes, each measured by `len`, as
/// [`cut`] fits them; a part cut says what it left out of `budget`.
pub(super) fn parts<'a>(
    parts: Vec<Part<'a>>,
    room: usize,
    budget: u64,
    len: impl Fn(&Part<'a>) -> usize,
) -> Vec<Part<'a>> {
    let shapes: Vec<Shape> = parts
        .iter()
        .map(|part| Shape {
            below: part.layout.entries().flat_map(below).collect(),
            rows: part.locations.as_ref().map_or(0, |list| list.kept),
            section: part.overview.is_some(),
            lead: true,
        })
        .collect();
    cut(
        parts,
        &shapes,
        room,
        |part, steps| keep_entries(part, steps, budget),
        len,
    )
}

/// What `entry` shows below each of its hits.
fn below(entry: &Entry<'_>) -> Vec<Below> {
    let first = match entry {
        Entry::Definition {
            hit, range, body, ..
        } => {
            let at = |line| (hit.path.clone(), line);
            match body.as_ref().map(|body| &body.source) {
                Some(Source::Here(_)) => Below::Source(at(range.first())),
                Some(Source::Above { of }) => Below::Above(at(*of)),
                None => Below::Nothing,
            }
        }
        Entry::Usages {
            around: Some(_), ..
        } => Below::Around,
        Entry::Usages { around: None, .. } | Entry::Test(_) => Below::Nothing,
    };
    let mut hits = vec![Below::Nothing; entry.hits()];
    hits[0] = first;
    hits
}

/// `part` with the hits whose head `steps` holds, each entry with its body
/// only when `steps` holds it, and its overview only when `steps` holds
/// the section.
fn keep_entries<'a>(part: &Part<'a>, steps: &[Step], budget: u64) -> Part<'a> {
    let mut hits = 0;
    let mut entries = |entries: &[Entry<'a>]| -> Vec<Entry<'a>> {
        let mut kept = Vec::new();
        for entry in entries {
            kept.extend(keep_entry(entry, hits, steps));
            hits += entry.hits();
        }
        kept
    };
    let layout = match &part.layout {
        Layout::Linear(list) => Layout::Linear(entries(list)),
        Layout::Faceted(facets) => Layout::Faceted(facets.each_ref().map(|facet| Facet {
            kind: facet.kind,
            entries: entries(&facet.entries),
        })),
    };
    let section = steps.contains(&Step::Section);
    let mut kept = Part {
        overview: part.overview.clone().filter(|_| section),
        layout,
        locations: keep_rows(part.locations.as_ref(), steps),
        left_out: None,
        ..*part
    };
    kept.left_out = LeftOut::of(part.counts(), kept.counts(), budget);
    kept
}

/// `entry`, whose first hit is the `first`th of its part, with the hits and
/// the body `steps` holds; `None` when it holds no hit.
fn keep_entry<'a>(entry: &Entry<'a>, first: usize, steps: &[Step]) -> Option<Entry<'a>> {
    let mut entry = entry.clone();
    let head = |hit| steps.contains(&Step::Head(first + hit));
    let bare = !steps.contains(&Step::Body(first));
    match &mut entry {
        Entry::Definition { body, .. } => {
            body.take_if(|_| bare);
        }
        Entry::Usages { hits, around, .. } => {
            let mut index = 0..;
            hits.retain(|_| index.next().is_some_and(head));
            around.take_if(|_| bare);
            return (!hits.is_empty()).then_some(entry);
        }
        Entry::Test(_) => {}
    }
    head(0).then_some(entry)
}

/// `list` with the rows `steps` holds, which are its first.
fn keep_rows(list: Option<&Locations>, steps: &[Step]) -> Option<Locations> {
    list?.first(steps.iter().filter(|s| matches!(s, Step::Row(_))).count())
}

/// `answer` whole when it fits `room` bytes; otherwise its targets' call sites
/// cut together as [`cut`] cuts, within what the rest of the answer leaves of
/// them. A part cut says what it left out of `budget`.
pub(super) fn callers<'a>(mut answer: Callers<'a>, room: usize, budget: u64) -> Callers<'a> {
    let whole = print::callers(&answer).len();
    let parts = std::mem::take(&mut answer.parts);
    let len = |part: &CallerPart<'_>| match part {
        CallerPart::Sites(sites) => {
            let mut out = String::new();
            print::sites(&mut out, sites, &answer);
            out.len()
        }
        CallerPart::NoSites { .. } => 0,
    };
    let room = room.saturating_sub(whole - parts.iter().map(len).sum::<usize>());
    let shapes: Vec<Shape> = parts
        .iter()
        .map(|part| match part {
            CallerPart::Sites(sites) => Shape {
                below: sites.sites.iter().map(below_site).collect(),
                rows: sites.locations.as_ref().map_or(0, |list| list.kept),
                section: sites.impact.is_some(),
                ..Shape::default()
            },
            CallerPart::NoSites { .. } => Shape::default(),
        })
        .collect();
    let keep = |part: &CallerPart<'a>, steps: &[Step]| match part {
        CallerPart::Sites(sites) => CallerPart::Sites(keep_sites(sites, steps, budget)),
        CallerPart::NoSites {
            target,
            name,
            elsewhere,
        } => CallerPart::NoSites {
            target,
            name: name.clone(),
            elsewhere: *elsewhere,
        },
    };
    answer.parts = cut(parts, &shapes, room, keep, len);
    answer
}

/// What `site` shows below its line.
fn below_site(site: &Site) -> Below {
    let at = |start| (site.path.clone(), start);
    match &site.body {
        Some(CallerBody::Source(fence)) => Below::Source(at(fence.range.first())),
        Some(CallerBody::Above(range)) => Below::Above(at(range.first())),
        None => Below::Nothing,
    }
}

/// `part` with the sites `steps` holds, each with its caller's source only
/// when `steps` holds it, and its second hop only when `steps` holds the
/// section.
fn keep_sites<'a>(part: &CallSites<'a>, steps: &[Step], budget: u64) -> CallSites<'a> {
    let sites = part
        .sites
        .iter()
        .enumerate()
        .filter(|&(i, _)| steps.contains(&Step::Head(i)))
        .map(|(i, site)| {
            let mut site = site.clone();
            site.body.take_if(|_| !steps.contains(&Step::Body(i)));
            site
        })
        .collect();
    let section = steps.contains(&Step::Section);
    let mut kept = CallSites {
        marker: part.marker.clone(),
        sites,
        locations: keep_rows(part.locations.as_ref(), steps),
        impact: part.impact.clone().filter(|_| section),
        skipped: part.skipped.clone(),
        left_out: None,
        ..*part
    };
    kept.left_out = LeftOut::of(part.counts(), kept.counts(), budget);
    kept
}

#[cfg(test)]
mod tests {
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
        let one = |source: Option<Source>| Entry::Definition {
            hit,
            range: LineRange::new(1, 41).unwrap(),
            owner: None,
            section: None,
            body: source.map(|source| Body {
                source,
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
                match body.source {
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
                match body.source {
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
                                    source: Source::Above { .. },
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
}
