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
            match body.as_ref().map(|body| &body.code) {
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
mod tests;
