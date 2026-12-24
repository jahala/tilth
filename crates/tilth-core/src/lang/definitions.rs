//! What a language's nodes define. Each language lists it once, as the rows
//! of its [`Definitions`], and each [`Reader`] says once which things it
//! takes. An answer that follows from neither is a [`Difference`], written
//! in the row it holds for.

use tree_sitter::Node;

use crate::lang::treesitter::{extract_definition_name, in_function};

/// The thing a definition is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thing {
    Function,
    /// A function declared without a body: a trait's or an interface's
    /// method, an overload.
    Signature,
    Class,
    Struct,
    Enum,
    Interface,
    Trait,
    Protocol,
    /// A name given to a type.
    Type,
    Impl,
    Object,
    /// A module or a namespace.
    Module,
    Constant,
    Static,
    /// A variable bound once: Scala's `val`.
    Value,
    Variable,
    /// A variable of the whole program, even set in a function: a shell's.
    Global,
    Property,
    Field,
    Macro,
    /// An `export` around a definition.
    Export,
}

impl Thing {
    /// The word a label prints before the name: `usage in function f`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Function | Self::Signature => "function",
            Self::Class => "class",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Interface => "interface",
            Self::Trait => "trait",
            Self::Protocol => "protocol",
            Self::Type => "type",
            Self::Impl => "impl",
            Self::Object => "object",
            Self::Module => "module",
            Self::Constant | Self::Value => "const",
            Self::Static => "static",
            Self::Variable => "variable",
            Self::Global => "definition",
            Self::Property => "property",
            Self::Field => "field",
            Self::Macro => "macro",
            Self::Export => "export",
        }
    }

    /// How high a definition ranks among those of one name.
    const fn weight(self) -> u16 {
        match self {
            Self::Function
            | Self::Class
            | Self::Struct
            | Self::Enum
            | Self::Interface
            | Self::Trait
            | Self::Protocol
            | Self::Type => 100,
            Self::Impl | Self::Object => 90,
            Self::Constant | Self::Static | Self::Macro => 80,
            Self::Module | Self::Value | Self::Property | Self::Field => 70,
            Self::Global => 60,
            // Below the body that implements it.
            Self::Signature | Self::Export => 50,
            Self::Variable => 40,
        }
    }

    /// Whether it binds a value to a name, which a function's body can do
    /// for itself alone.
    const fn is_binding(self) -> bool {
        match self {
            Self::Constant
            | Self::Static
            | Self::Value
            | Self::Variable
            | Self::Global
            | Self::Property => true,
            Self::Function
            | Self::Signature
            | Self::Class
            | Self::Struct
            | Self::Enum
            | Self::Interface
            | Self::Trait
            | Self::Protocol
            | Self::Type
            | Self::Impl
            | Self::Object
            | Self::Module
            | Self::Field
            | Self::Macro
            | Self::Export => false,
        }
    }
}

/// Who asks what a node defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    /// Symbol search, which finds a definition by its name.
    Search,
    /// The scope of a line, which names the definition around it.
    Scope,
}

impl Reader {
    fn takes(self, row: &Row) -> bool {
        match self {
            // The definition an `export` wraps is found by itself.
            Self::Search => row.thing != Thing::Export && !row.has(Difference::NotInSearch),
            // Code in a field's initializer is in the type.
            Self::Scope => row.thing != Thing::Field && !row.has(Difference::NotInScope),
        }
    }

    /// Whether a definition of `row` is none to this reader when a function
    /// holds it.
    fn leaves_to_function(self, row: &Row) -> bool {
        row.thing.is_binding()
            && !row.has(Difference::NeverLocal)
            // A search finds a global wherever it is set. The code that sets
            // it runs in the function, so that is the code's scope.
            && !(self == Self::Search && row.thing == Thing::Global)
    }
}

/// An answer that does not follow from the thing a row defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Difference {
    /// Symbol search does not find it.
    NotInSearch,
    /// The scope of a line never names it.
    NotInScope,
    /// It ranks at this weight.
    Weight(u16),
    /// It is a definition in a function's body too.
    NeverLocal,
    /// It nests what it holds as a module does (see
    /// [`Definitions::is_module`]).
    NestsAsModule,
    /// At the top of a file it nests nothing, as a statement there.
    FreeAtTop,
    /// It is the owner of the definitions in it, as a type is.
    Owns,
}

/// Reads the name a node defines, given the lines of its file. `None` when
/// the node defines nothing.
pub(crate) type NameReader = fn(Node, &[&str]) -> Option<String>;

/// What the nodes of one kind define. Several rows may share a kind: a node
/// is of the first whose reader gives it a name.
pub struct Row {
    /// The node kind, or what [`Definitions::keyed`] looks a node up by.
    pub kind: &'static str,
    thing: Thing,
    name: NameReader,
    differs: &'static [Difference],
}

impl Row {
    pub(crate) const fn new(kind: &'static str, thing: Thing) -> Self {
        Self {
            kind,
            thing,
            name: extract_definition_name,
            differs: &[],
        }
    }

    /// The row with a name reader of its own.
    pub(crate) const fn named(self, name: NameReader) -> Self {
        Self { name, ..self }
    }

    pub(crate) const fn differs(self, differs: &'static [Difference]) -> Self {
        Self { differs, ..self }
    }

    fn has(&self, difference: Difference) -> bool {
        self.differs.contains(&difference)
    }

    fn weight(&self) -> u16 {
        let own = self.differs.iter().find_map(|difference| match difference {
            Difference::Weight(weight) => Some(*weight),
            _ => None,
        });
        own.unwrap_or_else(|| self.thing.weight())
    }
}

/// What a node defines, to the reader that asked.
pub struct Definition<'t> {
    pub name: String,
    node: Node<'t>,
    row: &'static Row,
    reader: Reader,
}

impl Definition<'_> {
    #[must_use]
    pub fn thing(&self) -> Thing {
        self.row.thing
    }

    /// Its ranking weight.
    #[must_use]
    pub fn weight(&self) -> u16 {
        self.row.weight()
    }

    /// Whether it is local to a function, and so no definition to its
    /// reader. This walks up the tree, which starts at the root for each
    /// step, so a search compares the name first.
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.reader.leaves_to_function(self.row) && in_function(self.node)
    }
}

/// What a node is looked up by, given the lines of its file.
type Key = for<'a> fn(Node<'a>, &[&'a str]) -> &'a str;

/// What a language's nodes define.
pub struct Definitions {
    key: Key,
    pub rows: &'static [Row],
}

impl Definitions {
    /// A language whose nodes define by their kind.
    pub(crate) const fn by_kind(rows: &'static [Row]) -> Self {
        Self::keyed(|node, _| node.kind(), rows)
    }

    /// A language whose nodes are looked up by `key`.
    pub(crate) const fn keyed(key: Key, rows: &'static [Row]) -> Self {
        Self { key, rows }
    }

    fn rows_of<'a>(
        &self,
        node: Node<'a>,
        lines: &[&'a str],
    ) -> impl Iterator<Item = &'static Row> + 'a {
        let key = (self.key)(node, lines);
        self.rows.iter().filter(move |row| row.kind == key)
    }

    /// What `node` defines, and under what name. A definition local to a
    /// function is one too (see [`Definition::is_local`]).
    #[must_use]
    pub fn read<'t>(
        &self,
        node: Node<'t>,
        lines: &[&str],
        reader: Reader,
    ) -> Option<Definition<'t>> {
        self.rows_of(node, lines)
            .filter(|row| reader.takes(row))
            .find_map(|row| {
                (row.name)(node, lines).map(|name| Definition {
                    name,
                    node,
                    row,
                    reader,
                })
            })
    }

    /// The name of `node`, when it owns the definitions in it although its
    /// kind is no type's (see [`Difference::Owns`]).
    pub(crate) fn owner(&self, node: Node, lines: &[&str]) -> Option<String> {
        self.rows_of(node, lines)
            .filter(|row| row.has(Difference::Owns))
            .find_map(|row| (row.name)(node, lines))
    }

    /// Whether `node` is a module, a definition with a name that does not
    /// nest its members the way a type does.
    #[must_use]
    pub fn is_module(&self, node: Node, lines: &[&str]) -> bool {
        self.rows_of(node, lines)
            .any(|row| row.thing == Thing::Module || row.has(Difference::NestsAsModule))
    }

    /// Whether `node` nests what it holds at the top of a file, where a
    /// statement that defines nothing does not.
    #[must_use]
    pub fn nests_at_top(&self, node: Node, lines: &[&str]) -> bool {
        self.rows_of(node, lines)
            .any(|row| !row.has(Difference::FreeAtTop))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::elixir::ELIXIR_FUNCTION_TARGETS;
    use crate::lang::spec::spec;
    use crate::lang::treesitter::{BODILESS_MEMBER_KINDS, NAMESPACE_KINDS};
    use crate::types::Lang;

    /// Each language that looks a node up by its kind, its grammar, and its
    /// rows. Elixir looks up a call by its word.
    fn by_kind() -> impl Iterator<Item = (Lang, tree_sitter::Language, &'static [Row])> {
        Lang::ALL
            .iter()
            .filter(|lang| **lang != Lang::Elixir)
            .filter_map(|&lang| Some((lang, spec(lang).grammar?.into(), spec(lang).defines.rows)))
    }

    fn has_kind(grammar: &tree_sitter::Language, kind: &str) -> bool {
        grammar.id_for_node_kind(kind, true) != 0
    }

    type Kinds = Vec<(Lang, &'static str)>;

    /// The kinds each grammar has of `kinds`.
    fn listed(kinds: &[&'static str]) -> Kinds {
        let of_grammar = |(lang, grammar, _)| {
            let mut found: Kinds = kinds.iter().map(|kind| (lang, *kind)).collect();
            found.retain(|(_, kind)| has_kind(&grammar, kind));
            found
        };
        by_kind().flat_map(of_grammar).collect()
    }

    /// The kinds of the rows that define a `thing`.
    fn defining(thing: Thing) -> Kinds {
        let of_rows = |(lang, _, rows): (_, _, &'static [Row])| {
            let of_thing = rows.iter().filter(move |row| row.thing == thing);
            of_thing.map(move |row| (lang, row.kind))
        };
        by_kind().flat_map(of_rows).collect()
    }

    /// What `kinds` holds and `others` does not.
    fn beyond(mut kinds: Kinds, others: &Kinds) -> Kinds {
        kinds.retain(|kind| !others.contains(kind));
        kinds
    }

    /// A misspelled kind would match no node and fail silently.
    #[test]
    fn every_row_is_of_a_node_kind_of_its_grammar() {
        for (lang, grammar, rows) in by_kind() {
            assert!(!rows.is_empty(), "{lang:?} defines nothing");
            for row in rows {
                assert!(has_kind(&grammar, row.kind), "{lang:?} has no {}", row.kind);
            }
        }
    }

    /// `NAMESPACE_KINDS` serves the outline until it reads the table. It
    /// holds one kind more: Python's `module` is the root of a file.
    #[test]
    fn the_namespace_kinds_are_the_rows_of_a_module() {
        let (listed, modules) = (listed(NAMESPACE_KINDS), defining(Thing::Module));
        assert_eq!(beyond(modules.clone(), &listed), []);
        assert_eq!(beyond(listed, &modules), [(Lang::Python, "module")]);
    }

    #[test]
    fn the_elixir_function_words_are_the_rows_of_a_function() {
        let rows = spec(Lang::Elixir).defines.rows.iter();
        let functions = rows.filter(|row| row.thing == Thing::Function);
        let words: Vec<&str> = functions.map(|row| row.kind).collect();
        assert_eq!(words, ELIXIR_FUNCTION_TARGETS);
    }

    /// `BODILESS_MEMBER_KINDS` holds kinds that are bodiless in every
    /// grammar. These have a body in another grammar, or declare data too.
    #[test]
    fn the_bodiless_member_kinds_are_the_rows_of_a_signature() {
        let (listed, signatures) = (listed(BODILESS_MEMBER_KINDS), defining(Thing::Signature));
        assert_eq!(beyond(listed.clone(), &signatures), []);
        assert_eq!(
            beyond(signatures, &listed),
            [
                (Lang::Scala, "function_declaration"),
                (Lang::Cpp, "field_declaration"),
                (Lang::Cpp, "declaration"),
            ]
        );
    }

    #[test]
    fn only_elixir_looks_a_node_up_by_its_word() {
        let elixir = spec(Lang::Elixir);
        let grammar = elixir.grammar.expect("a grammar").into();
        for row in elixir.defines.rows {
            assert!(!has_kind(&grammar, row.kind), "{} is a node kind", row.kind);
        }
    }

    /// Primary declarations rank first, and a member without a body below the
    /// body that implements it.
    #[test]
    fn a_row_ranks_with_its_counterparts_in_the_other_languages() {
        let rows = |lang, kind| {
            let rows = spec(lang).defines.rows.iter();
            rows.filter(move |row| row.kind == kind)
        };
        for (weight, kinds) in [
            (
                100,
                &[
                    (Lang::Rust, "function_item"),
                    (Lang::Rust, "enum_item"),
                    (Lang::TypeScript, "class_declaration"),
                    (Lang::TypeScript, "interface_declaration"),
                    (Lang::TypeScript, "abstract_class_declaration"),
                    (Lang::JavaScript, "generator_function_declaration"),
                    (Lang::Ruby, "method"),
                    (Lang::Ruby, "singleton_method"),
                    (Lang::Ruby, "class"),
                    (Lang::Cpp, "class_specifier"),
                    (Lang::C, "struct_specifier"),
                    (Lang::C, "union_specifier"),
                    (Lang::C, "enum_specifier"),
                    (Lang::C, "type_definition"),
                    (Lang::Cpp, "alias_declaration"),
                    (Lang::Go, "type_spec"),
                    (Lang::Go, "type_alias"),
                ][..],
            ),
            (
                90,
                &[
                    (Lang::Rust, "impl_item"),
                    (Lang::Kotlin, "object_declaration"),
                ],
            ),
            (
                80,
                &[
                    (Lang::Rust, "const_item"),
                    (Lang::Rust, "static_item"),
                    (Lang::Rust, "macro_definition"),
                    (Lang::C, "preproc_def"),
                    (Lang::Java, "constant_declaration"),
                    (Lang::Go, "const_spec"),
                ],
            ),
            (
                70,
                &[
                    (Lang::Rust, "mod_item"),
                    (Lang::Kotlin, "property_declaration"),
                    (Lang::Java, "field_declaration"),
                    (Lang::JavaScript, "field_definition"),
                    (Lang::TypeScript, "public_field_definition"),
                    (Lang::TypeScript, "property_signature"),
                    (Lang::Swift, "protocol_property_declaration"),
                ],
            ),
            (60, &[(Lang::Bash, "variable_assignment")]),
            (
                50,
                &[
                    (Lang::Rust, "function_signature_item"),
                    (Lang::Go, "method_elem"),
                ],
            ),
            (
                40,
                &[
                    (Lang::JavaScript, "lexical_declaration"),
                    (Lang::CSharp, "variable_declaration"),
                    (Lang::Go, "var_spec"),
                    (Lang::Python, "assignment"),
                    (Lang::Ruby, "assignment"),
                ],
            ),
        ] {
            for &(lang, kind) in kinds {
                let weights: Vec<u16> = rows(lang, kind).map(Row::weight).collect();
                assert_eq!(weights, [weight], "{lang:?} {kind}");
            }
        }
    }
}
