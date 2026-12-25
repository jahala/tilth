//! A grok's answer as data: what it found of a definition, each list as its
//! cap holds it.

use std::path::PathBuf;

use tilth_core::program::callees::ResolvedCallee;
use tilth_core::{Caller, CallerMatch, LineRange, OutlineKind, SymbolPath, UnreadSide};

use crate::types::{Capped, Skipped};

/// The answer to one grok.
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
    pub(super) first: u32,
    pub(super) lines: Vec<String>,
    /// How many of `lines` stand before the ones the cap left out.
    pub(super) head: usize,
    /// How many lines the cap left out.
    pub(super) left_out: usize,
}

impl Body {
    /// The lines of `range` in `content`, at most `cap` of them.
    pub(super) fn slice(content: &str, range: LineRange, cap: usize) -> Self {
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
    pub(super) fn ends(&self, n: usize) -> (&[String], &[String]) {
        let head = (2 * n).div_ceil(3).min(self.head);
        let tail = n - head;
        (&self.lines[..head], &self.lines[self.lines.len() - tail..])
    }
}
