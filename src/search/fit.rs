//! Cuts a search answer to a budget. A fit orders a part's steps once and
//! keeps the steps before the first prefix of that order that does not
//! fit, so a larger budget keeps every step a smaller one kept. It reads
//! nothing, and prints only to measure.

use super::answer::{CallerPart, Callers, Entry, Facet, Layout, LeftOut, Part};
use super::print;
use crate::budget;

/// One thing a fit keeps or leaves out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The `n`th entry's heading and preview, a test line, or a call site.
    Head(usize),
    /// The source under the `n`th entry, or its pointer to a body above.
    Body(usize),
    /// A part's file overview, or a caller part's second hop.
    Section,
}

/// What a part holds that a fit can leave out.
struct Shape {
    /// How many hits each entry holds.
    hits: Vec<usize>,
    /// Whether each entry has a body.
    bodies: Vec<bool>,
    section: bool,
}

impl Shape {
    /// What the part leaves out of `budget` when it keeps only `steps`.
    fn left_out(&self, steps: &[Step], budget: u64) -> Option<LeftOut> {
        let dropped = |step| !steps.contains(&step);
        let entries = 0..self.hits.len();
        let left = LeftOut {
            hits: entries
                .clone()
                .filter(|&i| dropped(Step::Head(i)))
                .map(|i| self.hits[i])
                .sum(),
            bodies: entries
                .filter(|&i| self.bodies[i] && dropped(Step::Body(i)))
                .count(),
            sections: usize::from(self.section && dropped(Step::Section)),
            budget,
        };
        (left.hits + left.bodies + left.sections > 0).then_some(left)
    }
}

/// The steps of a part, from the bytes each entry's head adds (`heads`),
/// whether each entry has a body (`bodies`), and the bytes the first body
/// adds. The first entry comes first, then its body and the other entries
/// in print order, then the section when there is one and the other
/// bodies in print order. A head or the first body that adds more than all
/// the heads after it together goes after them, so one long step does not
/// hold back every shorter one. A pointer to a body above points at an
/// earlier entry, so it follows that body.
fn order(heads: &[usize], bodies: &[bool], first_body: usize, section: bool) -> Vec<Step> {
    let mut after: usize = heads.iter().skip(1).sum();
    let has_first_body = bodies.first() == Some(&true);
    let body_early = first_body <= after;
    let (mut early, mut late) = (Vec::new(), Vec::new());
    for (i, &size) in heads.iter().enumerate().skip(1) {
        after -= size;
        if size > after && after > 0 {
            late.push(Step::Head(i));
        } else {
            early.push(Step::Head(i));
        }
    }
    let first = |early: bool| (has_first_body && body_early == early).then_some(Step::Body(0));
    (0..heads.len().min(1))
        .map(Step::Head)
        .chain(first(true))
        .chain(early)
        .chain(late)
        .chain(first(false))
        .chain(section.then_some(Step::Section))
        .chain((1..bodies.len()).filter(|&i| bodies[i]).map(Step::Body))
        .collect()
}

/// `whole` when its printed length, by `len`, is within `room` bytes;
/// otherwise `keep` of the steps before the first prefix of its order that
/// is not, with what that leaves out of `budget`. A prefix within a room is
/// within a larger one, and the order does not depend on the room, so a
/// larger room keeps as many steps or more. The header and notes are kept
/// however little fits.
fn cut<A>(
    whole: A,
    shape: &Shape,
    room: usize,
    budget: u64,
    keep: impl Fn(&A, &[Step], Option<LeftOut>) -> A,
    len: impl Fn(&A) -> usize,
) -> A {
    if len(&whole) <= room {
        return whole;
    }
    let kept = |steps: &[Step]| keep(&whole, steps, shape.left_out(steps, budget));
    let printed = |steps: &[Step]| len(&kept(steps));
    let floor = printed(&[]);
    let heads: Vec<usize> = (0..shape.hits.len())
        .map(|i| printed(&[Step::Head(i)]).saturating_sub(floor))
        .collect();
    let first_body = if shape.bodies.first() == Some(&true) {
        let first = printed(&[Step::Head(0)]);
        printed(&[Step::Head(0), Step::Body(0)]).saturating_sub(first)
    } else {
        0
    };
    let steps = order(&heads, &shape.bodies, first_body, shape.section);
    let n = (1..=steps.len())
        .find(|&n| printed(&steps[..n]) > room)
        .map_or(steps.len(), |n| n - 1);
    kept(&steps[..n])
}

/// `part` whole when `len` prints it within `room` bytes; otherwise cut
/// as [`cut`] cuts.
pub(super) fn part<'a>(
    part: Part<'a>,
    room: usize,
    budget: u64,
    len: impl Fn(&Part<'a>) -> usize,
) -> Part<'a> {
    let entries = part.layout.entries();
    let shape = Shape {
        hits: entries.iter().map(|entry| entry.hits()).collect(),
        bodies: entries
            .iter()
            .map(|entry| matches!(entry, Entry::One { body: Some(_), .. }))
            .collect(),
        section: part.overview.is_some(),
    };
    cut(part, &shape, room, budget, keep, len)
}

/// `part` with the entries whose head `steps` holds, each with its body
/// only when `steps` holds it, and its overview only when `steps` holds
/// the section.
fn keep<'a>(part: &Part<'a>, steps: &[Step], left_out: Option<LeftOut>) -> Part<'a> {
    let mut index = 0;
    let mut entries = |entries: &[Entry<'a>]| -> Vec<Entry<'a>> {
        let mut kept = Vec::new();
        for entry in entries {
            let (head, body) = (Step::Head(index), Step::Body(index));
            index += 1;
            if steps.contains(&head) {
                let mut entry = entry.clone();
                if let Entry::One { body: source, .. } = &mut entry {
                    source.take_if(|_| !steps.contains(&body));
                }
                kept.push(entry);
            }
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
    Part {
        facts: part.facts,
        overview: part
            .overview
            .clone()
            .filter(|_| steps.contains(&Step::Section)),
        layout,
        left_out,
    }
}

/// `answer` whole when it fits `budget`; otherwise each target's part cut
/// to an equal share of the room the lines around the parts leave. Those
/// lines are measured on the whole answer, whose token count is the
/// largest any cut of it prints.
pub(super) fn callers(mut answer: Callers<'_>, budget: u64) -> Callers<'_> {
    let whole = print::callers(&answer);
    if budget::fits(&whole, budget) {
        return answer;
    }
    let parts = std::mem::take(&mut answer.parts);
    let len = |part: &CallerPart<'_>| {
        let mut out = String::new();
        print::caller_part(&mut out, part, &answer);
        out.len()
    };
    let around = whole.len() - parts.iter().map(len).sum::<usize>();
    let share = budget::bytes(budget).saturating_sub(around) / parts.len();
    let fitted = parts
        .into_iter()
        .map(|part| {
            let shape = match &part {
                CallerPart::Sites { sites, impact, .. } => Shape {
                    hits: vec![1; sites.len()],
                    bodies: sites.iter().map(|site| site.fence.is_some()).collect(),
                    section: impact.is_some(),
                },
                CallerPart::NoSites { .. } => Shape {
                    hits: Vec::new(),
                    bodies: Vec::new(),
                    section: false,
                },
            };
            cut(part, &shape, share, budget, keep_sites, len)
        })
        .collect();
    answer.parts = fitted;
    answer
}

/// A caller part with the sites `steps` holds, each with its caller's
/// source only when `steps` holds it, and its second hop only when `steps`
/// holds the section.
fn keep_sites<'a>(
    part: &CallerPart<'a>,
    steps: &[Step],
    left_out: Option<LeftOut>,
) -> CallerPart<'a> {
    let CallerPart::Sites {
        target,
        total,
        by_name,
        marker,
        sites,
        impact,
        ..
    } = part
    else {
        return part.clone();
    };
    let sites = sites
        .iter()
        .enumerate()
        .filter(|&(i, _)| steps.contains(&Step::Head(i)))
        .map(|(i, site)| {
            let mut site = site.clone();
            site.fence = site.fence.filter(|_| steps.contains(&Step::Body(i)));
            site
        })
        .collect();
    CallerPart::Sites {
        target,
        total: *total,
        by_name: *by_name,
        marker: marker.clone(),
        sites,
        impact: impact.clone().filter(|_| steps.contains(&Step::Section)),
        left_out,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::time::SystemTime;

    use grep_regex::RegexMatcher;

    use super::*;
    use crate::search::answer::{Body, Capped, Fence, FenceLine, Preview};
    use crate::types::{FacetKind, Hit, HitKind, SearchResult};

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
    /// definition on its own line, of its own file unless it points at an
    /// earlier one; then two usages per item, for a group.
    fn facts(shapes: &[Shape]) -> SearchResult {
        let file = |i: usize| PathBuf::from(format!("/r/pkg/file_{i:02}.rs"));
        let mut matches: Vec<Hit> = (0..shapes.len())
            .map(|i| {
                let kind = HitKind::Definition {
                    name: "target".to_owned(),
                    range: Some((1, 41)),
                    weight: 100,
                };
                let path = match shapes[i] {
                    Shape::Above(target) => file(target),
                    _ => file(i),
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
                    &file(i),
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
            code_definitions: shapes.len(),
            usages: 7,
            usages_by_qualified_text: false,
            facet_totals: [shapes.len() + 7, 0, 0, 0, 0],
            matches,
            skipped_large: Vec::new(),
            past_line_bound: Vec::new(),
            skipped_for: "target".to_owned(),
            other_owners: Vec::new(),
            hits: RegexMatcher::new("target").unwrap(),
        }
    }

    /// The entry of `shape` over the `i`th hit of `facts`, its group of
    /// usages after the definitions.
    fn entry<'a>(facts: &'a SearchResult, shapes: &[Shape], i: usize) -> Entry<'a> {
        let hit = &facts.matches[i];
        let source = |lines: u32| Body::Source {
            fence: Fence {
                range: (1, 41),
                lines: (1..=lines)
                    .map(|n| FenceLine::Code(n, format!("    let step_{n} = {n};")))
                    .collect(),
            },
            calls: Capped::default(),
            siblings: Capped::default(),
        };
        let one = |body| Entry::One {
            hit,
            scope: None,
            preview: Preview::Line,
            body,
        };
        match shapes[i] {
            Shape::Bare => one(None),
            Shape::Source(lines) => one(Some(source(lines))),
            Shape::Above(_) => one(Some(Body::Above)),
            Shape::Group => {
                let usages = shapes.len() + 2 * i;
                Entry::Group {
                    hits: vec![hit, &facts.matches[usages], &facts.matches[usages + 1]],
                    scope: Some("function caller".to_owned()),
                    outline: None,
                }
            }
            Shape::Test => Entry::Test(hit),
        }
    }

    /// Shapes of up to twelve entries, an `Above` only after the `Source`
    /// it points at.
    fn shapes(dice: &mut Dice) -> Vec<Shape> {
        let n = 1 + dice.roll(12);
        let mut shapes = Vec::new();
        for _ in 0..n {
            let sources: Vec<usize> = (0..shapes.len())
                .filter(|&j| matches!(shapes[j], Shape::Source(_)))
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

    /// A part over `facts`, faceted past five entries, with an overview
    /// when `overview`.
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
            overview: overview.then(|| crate::search::answer::Overview {
                path: PathBuf::from("/r/target.rs"),
                lines: 120,
                outline: "[1-40]   fn target\n[42-120] fn other".into(),
            }),
            layout,
            left_out: None,
        }
    }

    fn len(part: &Part<'_>) -> usize {
        let mut out = String::new();
        print::part(&mut out, part);
        out.len()
    }

    /// The line of each kept entry's first hit, and of those whose body
    /// shows.
    fn kept(part: &Part<'_>) -> (HashSet<u32>, HashSet<u32>) {
        let (mut heads, mut bodies) = (HashSet::new(), HashSet::new());
        for entry in part.layout.entries() {
            let (hit, body) = match entry {
                Entry::One { hit, body, .. } => (*hit, body.is_some()),
                Entry::Group { hits, .. } => (hits[0], false),
                Entry::Test(hit) => (*hit, false),
            };
            if body {
                bodies.insert(hit.line);
            }
            heads.insert(hit.line);
        }
        (heads, bodies)
    }

    /// Rooms from 0 to 12,000 bytes, rising.
    fn rooms() -> impl Iterator<Item = usize> {
        (0..=12_000).step_by(80)
    }

    /// Each of 100 generated answers, every third with an overview.
    fn answers() -> impl Iterator<Item = (Vec<Shape>, bool)> {
        let mut dice = Dice(553);
        (0..100).map(move |answer| (shapes(&mut dice), answer % 3 == 0))
    }

    /// Every generated answer, whole and as the fit returns it, at every
    /// room.
    fn each_fit(check: impl Fn(&Part<'_>, usize, &Part<'_>)) {
        for (shapes, overview) in answers() {
            let facts = facts(&shapes);
            let whole = part(&facts, &shapes, overview);
            for room in rooms() {
                let fitted = super::part(part(&facts, &shapes, overview), room, 1500, len);
                check(&whole, room, &fitted);
            }
        }
    }

    /// A long head waits behind the shorter heads after it, and so does a
    /// first body longer than all of them; the last head holds back none.
    #[test]
    fn a_long_step_goes_after_the_shorter_heads_it_would_hold_back() {
        use Step::{Body, Head, Section};
        let heads = [10, 500, 20, 20];
        let bodies = [true, false, true, false];
        assert_eq!(
            order(&heads, &bodies, 30, true),
            [
                Head(0),
                Body(0),
                Head(2),
                Head(3),
                Head(1),
                Section,
                Body(2)
            ]
        );
        assert_eq!(
            order(&heads, &bodies, 1000, true),
            [
                Head(0),
                Head(2),
                Head(3),
                Head(1),
                Body(0),
                Section,
                Body(2)
            ]
        );
        assert_eq!(order(&[10], &[true], 1000, false), [Head(0), Body(0)]);
    }

    #[test]
    fn the_fit_is_within_its_room_or_holds_only_the_floor() {
        each_fit(|_, room, fitted| {
            let floor = fitted.layout.entries().is_empty() && fitted.overview.is_none();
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
            let facts = facts(&shapes);
            let mut before = (HashSet::new(), HashSet::new());
            for room in rooms() {
                let fitted = super::part(part(&facts, &shapes, overview), room, 1500, len);
                let now = kept(&fitted);
                assert!(
                    before.0.is_subset(&now.0),
                    "{shapes:?} loses a hit at {room}"
                );
                assert!(
                    before.1.is_subset(&now.1),
                    "{shapes:?} loses a body at {room}"
                );
                before = now;
            }
        }
    }

    #[test]
    fn a_pointer_up_keeps_the_body_it_points_at() {
        each_fit(|_, _, fitted| {
            let mut sources = HashSet::new();
            for entry in fitted.layout.entries() {
                let Entry::One {
                    hit,
                    body: Some(body),
                    ..
                } = entry
                else {
                    continue;
                };
                match body {
                    Body::Source { .. } => {
                        sources.insert(&hit.path);
                    }
                    Body::Above => assert!(sources.contains(&hit.path), "line {}", hit.line),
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
            assert!(fitted.layout.entries().is_empty() && fitted.overview.is_none());
            let left = fitted.left_out.expect("a cut part says what it left out");
            let hits: usize = whole.layout.entries().iter().map(|e| e.hits()).sum();
            let bodies = whole
                .layout
                .entries()
                .iter()
                .filter(|e| matches!(e, Entry::One { body: Some(_), .. }))
                .count();
            let sections = usize::from(whole.overview.is_some());
            assert_eq!(
                (left.hits, left.bodies, left.sections),
                (hits, bodies, sections)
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
}
