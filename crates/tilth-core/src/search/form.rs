//! What the form of a call says of what it calls: some languages mark the call
//! of a macro, and some make a value of a type by a word before it.

use tree_sitter::Node;

use super::scope::{is_word_char, receiver};
use crate::lang::definitions::Thing;
use crate::lang::table::spec;
use crate::parsed::Parsed;

/// What the form of a call says of what it calls.
#[derive(Clone, Copy)]
pub(super) struct Form {
    /// Whether it is written as the call of a macro. `None` in a language that
    /// writes one as any other.
    is_macro: Option<bool>,
    /// It makes a value of a type.
    makes_value: bool,
}

impl Form {
    /// That of the call of the name at `callee` of `parsed`.
    pub(super) fn of(callee: Node, parsed: &Parsed) -> Self {
        let forms = &spec(parsed.lang()).call_forms;
        let after = parsed.text()[callee.end_byte()..].trim_start();
        Self {
            is_macro: forms.macro_mark.map(|mark| after.starts_with(mark)),
            makes_value: forms
                .type_mark
                .is_some_and(|mark| is_after(callee, parsed, mark)),
        }
    }

    /// Whether it is written as nothing but the call of a macro is.
    pub(super) fn is_macro(self) -> bool {
        self.is_macro == Some(true)
    }

    /// Whether such a call can mean what is defined as a `thing`.
    pub(super) fn can_mean(self, thing: Thing) -> bool {
        let is_of_kind = |is_macro| is_macro == (thing == Thing::Macro);
        self.is_macro.is_none_or(is_of_kind)
            && (!self.makes_value || thing.is_type() || thing == Thing::Constructor)
    }
}

/// Whether the call of the name at `callee` stands after `word`, by itself or
/// with what it is written through: `new books.Till()`.
pub(super) fn is_after(callee: Node, parsed: &Parsed, word: &str) -> bool {
    let first = first_name(callee, parsed).unwrap_or(callee);
    // PHP's `new \Books\Till()` starts at the outermost namespace.
    let is_between = |c: char| c.is_whitespace() || c == '\\';
    let before = parsed.text()[..first.start_byte()].trim_end_matches(is_between);
    let rest = before.strip_suffix(word);
    rest.is_some_and(|rest| !rest.ends_with(is_word_char))
}

/// The node of the first name of what the call of `callee` is written through.
/// `None` for a bare call, and where that starts with no name.
pub(super) fn first_name<'t>(callee: Node, parsed: &'t Parsed) -> Option<Node<'t>> {
    let through = receiver(callee, parsed.text())?;
    let first = through.split(|c| !is_word_char(c)).next()?;
    let first = (!first.is_empty()).then_some(first)?;
    parsed.node_of(first)
}
