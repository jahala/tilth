//! What a file makes a name mean: by its imports, and by code of its own that
//! gives the name to something else.

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use tree_sitter::Node;

use super::taken::is_name;
use crate::imports::statements;
use crate::lang::definitions::{Definition, Reader};
use crate::lang::import_rules::{Binding, Members, Reference, ancestors, is_under};
use crate::lang::javascript::imports::{direct_member, first_parameter, then_callback};
use crate::lang::table::spec;
use crate::lang::treesitter::{FUNCTION_KINDS, declares_function, is_pattern};
use crate::parsed::Parsed;
use crate::source::mentions_of;

/// The names of one file.
pub(crate) struct Names<'t> {
    parsed: &'t Parsed,
    imports: Vec<Statement>,
    lines: OnceCell<Vec<&'t str>>,
    /// The answers of `may_be_bound_again`.
    bound_again: RefCell<HashMap<(String, bool), bool>>,
    /// The answers of `own_meanings`.
    own: RefCell<HashMap<String, Rc<[OwnMeaning]>>>,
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
    /// It sits in test code inside the file.
    pub(crate) in_test: bool,
}

impl Statement {
    /// Whether the names it binds are the file's: it stands in no function and
    /// no inline module.
    pub(crate) fn is_of_file(&self) -> bool {
        self.scope == WHOLE_FILE
    }

    fn new(at: Node, names: Vec<Reference>, parsed: &Parsed) -> Self {
        let has_bindings = names.iter().any(|r| r.bound().next().is_some());
        let (declares, scope) = then_callback(at, parsed.text()).map_or_else(
            || {
                direct_member(at).map_or_else(
                    || {
                        let mut around = ancestors(at);
                        let declarator =
                            around.find(|around| around.kind() == "variable_declarator");
                        let declares = declarator
                            .filter(|_| has_bindings)
                            .and_then(|declarator| declarator.child_by_field_name("name"));
                        let scope = ancestors(at).find(|around| {
                            FUNCTION_KINDS.contains(&around.kind()) || around.kind() == "mod_item"
                        });
                        (declares, scope)
                    },
                    |member| (None, Some(member)),
                )
            },
            |callback| {
                let param = first_parameter(callback).filter(|_| has_bindings);
                (param, Some(callback))
            },
        );
        Self {
            at: at.byte_range(),
            declares: declares.map(|name| name.byte_range()),
            scope: scope.map_or(WHOLE_FILE, |scope| scope.byte_range()),
            names,
            in_test: spec(parsed.lang()).tests.is_test_code(at, parsed.text()),
        }
    }
}

/// A meaning the code of a file gives a name.
struct OwnMeaning {
    /// Where the name has it.
    scope: Range<usize>,
    /// It is a type's or a module's, so a path can go on from it.
    is_type: bool,
}

const WHOLE_FILE: Range<usize> = 0..usize::MAX;

pub(crate) fn is_in(inner: &Range<usize>, outer: &Range<usize>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

impl<'t> Names<'t> {
    pub(crate) fn new(parsed: &'t Parsed) -> Self {
        // An inline module names no other, and is around code.
        let imports = statements(parsed, |at, names| {
            (!names.is_empty()).then(|| Statement::new(at, names, parsed))
        });
        Self {
            parsed,
            imports: imports.into_iter().flatten().collect(),
            lines: OnceCell::new(),
            bound_again: RefCell::default(),
            own: RefCell::default(),
        }
    }

    pub(crate) fn imports(&self) -> &[Statement] {
        &self.imports
    }

    pub(crate) fn into_imports(self) -> Vec<Statement> {
        self.imports
    }

    /// The modules its imports name.
    pub(crate) fn references(&self) -> impl Iterator<Item = &Reference> {
        self.imports.iter().flat_map(|import| &import.names)
    }

    /// Whether an import of the file gives this `binding`.
    pub(crate) fn binds(&self, binding: &Binding) -> bool {
        let mut imports = self.references().filter_map(Reference::import);
        imports.any(|import| import.bindings.contains(binding))
    }

    /// Whether `binding` is in scope at `at`: true if an import statement
    /// binding its name encloses `at`, or if no import statement in the file
    /// directly binds that name (e.g. a name rewritten through a re-export).
    pub(crate) fn is_binding_in_scope(&self, at: &Range<usize>, binding: &Binding) -> bool {
        let matches_binding = |reference: &Reference| match binding {
            Binding::Member { name, .. } | Binding::Source { name } => {
                reference.bound().any(|bound| bound == name)
            }
            Binding::Glob => reference
                .import()
                .is_some_and(|import| import.bindings.contains(&Binding::Glob)),
        };
        let mut matching = self
            .imports
            .iter()
            .filter(|import| import.names.iter().any(matches_binding))
            .peekable();
        if matching.peek().is_none() {
            return true;
        }
        matching.any(|import| is_in(at, &import.scope))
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
            let can_bind = is_name(node)
                || node.kind() == "shorthand_property_identifier_pattern"
                // The name of a shell's function is a word.
                || node.parent().is_some_and(|parent| {
                    parent.kind() == "function_definition" && is_under(parent, "name", node)
                });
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

    /// Whether the code of the file gives the name at `node` its meaning, by a
    /// definition, a parameter or a variable that is nearer to it than any
    /// import that could. What is unclear does not count. Before a `::`, where
    /// `is_scoped`, a name is a type's or a module's.
    pub(crate) fn is_own(&self, node: Node, is_scoped: bool) -> bool {
        let (name, at) = (&self.parsed.text()[node.byte_range()], node.byte_range());
        let own = self.own_meanings(name);
        let own = own.iter().filter(|own| own.is_type || !is_scoped);
        let Some(own) = own
            .map(|own| &own.scope)
            .filter(|scope| is_in(&at, scope))
            .min_by_key(|scope| scope.len())
        else {
            return false;
        };
        let may_bind = |reference: &Reference| {
            let is_glob = |import: &Binding| *import == Binding::Glob;
            let mut bindings = reference.import().into_iter().flat_map(|i| &i.bindings);
            reference.bound().any(|bound| bound == name)
                || (bindings.any(is_glob) && !reference.takes_all_around())
        };
        let imports = self.imports.iter();
        let imports = imports.filter(|import| is_in(&at, &import.scope));
        let mut imports = imports.filter(|import| import.names.iter().any(may_bind));
        imports.all(|import| own.len() <= import.scope.len())
    }

    /// Whether the file says what the name at `node`, before a `::`, means: by
    /// its own code, or by an import of something else of that name. If not,
    /// it can be a library's.
    pub(crate) fn gives(&self, node: Node) -> bool {
        let name = &self.parsed.text()[node.byte_range()];
        let is_of_another = |reference: &Reference| {
            let itself = reference.import().is_some_and(|i| i.source == name);
            !itself && reference.bound().any(|bound| bound == name)
        };
        self.references().any(is_of_another) || self.is_own(node, true)
    }

    fn own_meanings(&self, name: &str) -> Rc<[OwnMeaning]> {
        if let Some(known) = self.own.borrow().get(name) {
            return Rc::clone(known);
        }
        let found = self.stands(name).filter_map(|node| self.meaning_at(node));
        let found: Rc<[OwnMeaning]> = found.collect();
        self.own
            .borrow_mut()
            .insert(name.to_owned(), Rc::clone(&found));
        found
    }

    /// The meaning the name at `node` is given there. `None` where it is only
    /// used, and for a member that code reaches through its type alone.
    fn meaning_at(&self, node: Node<'t>) -> Option<OwnMeaning> {
        const USED: [&str; 5] = ["type", "right", "default_value", "return_type", "value"];
        // The grammar takes a macro on a line of its own for a type or a name
        // of what follows, and makes it one with an error in it.
        let is_repaired = |outer: Node| {
            let mut cursor = outer.walk();
            let mut parts = outer.children(&mut cursor);
            parts.any(|part| part.is_error() || part.is_missing())
        };
        let mut inner = node;
        for outer in ancestors(node) {
            if is_repaired(outer) {
                return None;
            }
            let holds = |fields: &[&str]| fields.iter().any(|f| is_under(outer, f, inner));
            let kind = outer.kind();
            // The value of JavaScript's `{ key: value }` is what it binds.
            if kind != "pair_pattern" && holds(&USED) {
                return None;
            }
            let defines = &spec(self.parsed.lang()).defines;
            let definition = holds(&["name", "left", "declarator"])
                .then(|| defines.read(outer, self.lines(), Reader::Search))
                .flatten();
            let scope = match kind {
                _ if definition.as_ref().is_some_and(|d| self.is_open(d)) => None,
                _ if definition.is_some() => self.scope_around(outer),
                // What it is set to can still use the name of an import.
                "let_declaration" if holds(&["pattern"]) => rest_of_block(outer),
                "short_var_declaration" if holds(&["left"]) => rest_of_block(outer),
                "variable_declarator" if holds(&["name"]) => self.scope_around(outer),
                "assignment" | "for_statement" if holds(&["left"]) => self.scope_around(outer),
                "declaration" if !declares_function(outer) => self.scope_around(outer),
                "as_pattern_target" => self.scope_around(outer),
                "for_expression" if holds(&["pattern"]) => Some(outer.byte_range()),
                "for_in_statement" if holds(&["left"]) => Some(outer.byte_range()),
                "for_in_clause" | "range_clause" if holds(&["left"]) => {
                    outer.parent().map(|loops| loops.byte_range())
                }
                // JavaScript's `till => till.open()`.
                _ if holds(&["parameter"]) => Some(outer.byte_range()),
                _ if kind.contains("parameter") && !kind.starts_with("type_parameter") => {
                    Some(function_of(outer).byte_range())
                }
                _ => None,
            };
            if let Some(scope) = scope {
                return Some(OwnMeaning {
                    scope,
                    is_type: definition.is_some_and(|definition| definition.thing().is_type()),
                });
            }
            if !is_pattern(kind) && kind != "expression_list" && !holds(&["declarator"]) {
                return None;
            }
            inner = outer;
        }
        None
    }

    /// Whether other files can hold more of what `definition` names, so that it
    /// takes the name from none of theirs: a namespace of C++, and a module or a
    /// class of Ruby.
    fn is_open(&self, definition: &Definition) -> bool {
        let spec = spec(self.parsed.lang());
        let package = spec.imports.package.as_ref();
        let is_program = package.is_some_and(|p| matches!(p.members, Members::Program));
        definition.is_open_module() || (is_program && definition.thing().is_type())
    }

    /// The bytes a name declared at `node` holds in: the function, the module
    /// or the file around it. In a type that is the type, where code there
    /// spells its members alone, and else nowhere.
    fn scope_around(&self, node: Node<'t>) -> Option<Range<usize>> {
        let spec = spec(self.parsed.lang());
        for around in ancestors(node) {
            let is_type = spec.defines.is_type(around, self.lines());
            if is_type
                && !spec.call_forms.members_bare
                && !spec.defines.is_module(around, self.lines())
            {
                return None;
            }
            if is_type || FUNCTION_KINDS.contains(&around.kind()) {
                return Some(around.byte_range());
            }
        }
        Some(WHOLE_FILE)
    }
}

/// The bytes from the end of the declaration at `node` to that of the block or
/// the statement it is in.
fn rest_of_block(node: Node) -> Option<Range<usize>> {
    Some(node.end_byte()..node.parent()?.end_byte())
}

/// What has the parameter at `node`: a function, or the type of one.
fn function_of(node: Node) -> Node {
    let is_function =
        |node: &Node| !node.kind().contains("parameter") && !node.kind().ends_with("declarator");
    ancestors(node).find(is_function).unwrap_or(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsed::parse;
    use crate::types::Lang;

    /// Whether the file gives `till` a meaning of its own at each place that has
    /// it before a `.`, a `::` or a `(`, but for those of its imports.
    fn own(lang: Lang, source: &str) -> Vec<bool> {
        let parsed = parse(source, lang);
        let names = Names::new(&parsed);
        let uses = ["till.", "till::", "till("];
        let is_use = |at: &Range<usize>| uses.iter().any(|on| source[at.start..].starts_with(on));
        let uses = mentions_of(source, "till").filter(is_use);
        let is_scoped = |at: &Range<usize>| source[at.end..].starts_with("::");
        uses.filter(|at| !names.is_of_an_import(at))
            .map(|at| {
                let node = parsed.root().descendant_for_byte_range(at.start, at.end);
                names.is_own(node.expect("a node"), is_scoped(&at))
            })
            .collect()
    }

    /// A parameter, a variable and a definition hold in the code around them,
    /// and an import that is nearer takes the name back. A value, a type and an
    /// argument of the name give it no meaning.
    #[test]
    fn code_gives_a_name_its_meaning_where_it_declares_it() {
        for (lang, source, expected) in [
            (
                Lang::Python,
                "import till\ndef a(till):\n    till.f()\ndef b(till=1, *x):\n    till.f()\ndef c(x: till.T, y=till.D):\n    till.f(till)\ndef d():\n    till = make()\n    till.f()\ndef e():\n    for till in x:\n        till.f()\ndef g():\n    with x as till:\n        till.f()\ndef h():\n    import till\n    x = till\n    till.f()\nclass K:\n    till = 1\n    def i(self):\n        till.f()\nz = lambda till: till.f()\nw = [till.x for till in y]\ntill.f(till=1)\n",
                &[
                    true, true, false, false, false, true, true, true, false, false, true, true,
                    false,
                ][..],
            ),
            (
                Lang::TypeScript,
                "import * as till from './till';\nfunction a(till: T) { till.f(); }\nconst b = till => till.f();\nconst c = ({ till }) => till.f();\nconst d = ({ x: till }, y = 1) => till.f();\nfunction e(x: till.T) { const y = till; till.f(); }\nfunction g() { const { till } = x; till.f(); }\ntype F = (till: T) => void;\nfor (const till of x) {}\nclass K { till() { till.f(); } }\n",
                &[true, true, true, true, false, false, true, false, false],
            ),
            (
                Lang::Go,
                "package p\nimport \"m/till\"\nfunc a(till T) { till.F() }\nfunc b() { till := x; till.F() }\nfunc c(x till.T) { till.F() }\nfunc d() { for _, till := range x { till.F() } }\nfunc (till T) e() { till.F() }\nfunc g() { var till T; till.F() }\n",
                &[true, true, false, false, true, true, true],
            ),
            (
                Lang::Rust,
                "use crate::till;\nfn a(till: T) { till.f(); till::f(); }\nfn b() { let (till, x) = till(1); till(1); }\nmod m { use super::*; fn till() {} fn c() { till(1); } }\nfn d(x: till::T) { till::f(); }\n",
                &[true, false, false, true, true, true, false, false],
            ),
            (
                Lang::Rust,
                "use crate::shop::*;\nfn till() {}\nfn a() { till(1); }\nmod m { use crate::shop::till; fn b() { till(1); } }\nmod tests { use super::*; fn c() { till(1); } }\nimpl T { fn till(&self) {} }\n",
                &[true, true, false, true, true],
            ),
            (
                Lang::Rust,
                "use crate::shop::*;\nimpl T { fn till(&self) {} }\nfn a() { till(1); }\n",
                &[false, false],
            ),
            (
                Lang::C,
                "#include \"till.h\"\nint till(int);\nint a(void) { return till(1); }\n",
                &[false, false, false],
            ),
            (
                Lang::C,
                "#include \"till.h\"\nstatic int *till(int x) { return 0; }\nint a(void) { return till(1); }\n",
                &[false, true, true],
            ),
            (
                Lang::Cpp,
                "#include \"till.h\"\nnamespace till { void f(); }\nvoid h() { till::f(); }\n",
                &[false, false],
            ),
            (
                Lang::Cpp,
                "#include \"till.h\"\nBEGIN\ntill\n// Why.\nclass A {};\nEND\ntill\n#ifdef X\n#endif\nint a = till(1);\n",
                &[false, false],
            ),
            (Lang::Bash, "source till.sh\ntill() { :; }\n", &[true]),
        ] {
            assert_eq!(own(lang, source), expected, "{source}");
        }
    }
}
