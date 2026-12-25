//! What a file makes a name mean: by its imports, and by code of its own that
//! gives the name to something else.

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::ops::Range;

use tree_sitter::Node;

use super::taken::is_name;
use crate::imports::statements;
use crate::lang::definitions::Reader;
use crate::lang::import_rules::{Reference, ancestors, is_under};
use crate::lang::table::spec;
use crate::lang::treesitter::FUNCTION_KINDS;
use crate::parsed::Parsed;
use crate::source::mentions_of;

/// The names of one file.
pub(crate) struct Names<'t> {
    parsed: &'t Parsed,
    imports: Vec<Statement>,
    lines: OnceCell<Vec<&'t str>>,
    /// The answers of `may_be_bound_again`.
    bound_again: RefCell<HashMap<(String, bool), bool>>,
}

/// A statement that imports, by the bytes it takes in its file.
pub(crate) struct Statement {
    pub(crate) at: Range<usize>,
    /// The name that is declared to be what a `require` gives.
    declares: Option<Range<usize>>,
    /// The function or inline module around it, or the file: where the names
    /// it binds stand.
    pub(crate) scope: Range<usize>,
    pub(crate) names: Vec<Reference>,
}

impl Statement {
    fn new((at, names): (Node, Vec<Reference>)) -> Self {
        let mut around = ancestors(at);
        let declarator = around.find(|around| around.kind() == "variable_declarator");
        let declares = declarator.and_then(|declarator| declarator.child_by_field_name("name"));
        let scope = ancestors(at)
            .find(|around| FUNCTION_KINDS.contains(&around.kind()) || around.kind() == "mod_item");
        Self {
            at: at.byte_range(),
            declares: declares.map(|name| name.byte_range()),
            scope: scope.map_or(WHOLE_FILE, |scope| scope.byte_range()),
            names,
        }
    }
}

const WHOLE_FILE: Range<usize> = 0..usize::MAX;

pub(crate) fn is_in(inner: &Range<usize>, outer: &Range<usize>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

impl<'t> Names<'t> {
    pub(crate) fn new(parsed: &'t Parsed) -> Self {
        let imports = statements(parsed).into_iter();
        // An inline module names no other, and is around code.
        let imports = imports.filter(|(_, names)| !names.is_empty());
        Self {
            parsed,
            imports: imports.map(Statement::new).collect(),
            lines: OnceCell::new(),
            bound_again: RefCell::default(),
        }
    }

    pub(crate) fn imports(&self) -> &[Statement] {
        &self.imports
    }

    /// The modules its imports name.
    pub(crate) fn references(&self) -> impl Iterator<Item = &Reference> {
        self.imports.iter().flat_map(|import| &import.names)
    }

    fn lines(&self) -> &[&'t str] {
        self.lines.get_or_init(|| self.parsed.lines())
    }

    /// Whether the name at the bytes `at` is an import's own.
    pub(crate) fn is_of_an_import(&self, at: &Range<usize>) -> bool {
        self.imports.iter().any(|import| {
            is_in(at, &import.at) || import.declares.as_ref().is_some_and(|name| is_in(at, name))
        })
    }

    /// Where `name` stands outside the imports, and is not what another name
    /// holds.
    fn stands<'a>(&'a self, name: &'a str) -> impl Iterator<Item = Node<'t>> + use<'a, 't> {
        let text = self.parsed.text();
        mentions_of(text, name).filter_map(move |at| {
            if text[..at.start].trim_end().ends_with("::") {
                return None;
            }
            let root = self.parsed.root();
            let node = root.descendant_for_byte_range(at.start, at.end)?;
            let can_bind = is_name(node) || node.kind() == "shorthand_property_identifier_pattern";
            (can_bind && !self.is_of_an_import(&at)).then_some(node)
        })
    }

    /// Whether the file may give `name` a meaning of its own next to that of
    /// an import, anywhere in it: by a definition, or where it stands by
    /// itself, as what is assigned and a parameter do. In a path parted by
    /// `::`, where `is_scoped`, only a definition does. What is unclear counts.
    pub(crate) fn may_be_bound_again(&self, name: &str, is_scoped: bool) -> bool {
        let key = (name.to_owned(), is_scoped);
        if let Some(is_bound) = self.bound_again.borrow().get(&key) {
            return *is_bound;
        }
        let (text, lang) = (self.parsed.text(), self.parsed.lang());
        let is_definition = |node: Node| {
            let Some(parent) = node.parent().filter(|p| is_under(*p, "name", node)) else {
                return false;
            };
            let definition = spec(lang)
                .defines
                .read(parent, self.lines(), Reader::Search);
            !is_scoped
                || definition.is_none_or(|definition| definition.thing().is_type())
                    && parent.kind() != "enum_variant"
        };
        let is_bound = self.stands(name).any(|node| {
            let after = text[node.end_byte()..].trim_start();
            let is_used = ["(", ".", "?.", "::"]
                .iter()
                .any(|on| after.starts_with(on));
            is_definition(node) || (!is_scoped && !is_used)
        });
        self.bound_again.borrow_mut().insert(key, is_bound);
        is_bound
    }
}
