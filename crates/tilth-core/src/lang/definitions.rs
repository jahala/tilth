//! What a language's nodes define. Each language lists it once, as the rows
//! of its [`Definitions`], and each [`Reader`] says once which things it
//! takes. An answer that follows from neither is a [`Difference`], written
//! in the row it holds for.

use tree_sitter::Node;

use crate::lang::treesitter::{
    bound_parts, extract_definition_name, first_line, in_function, name_node, name_text,
};
use crate::lines::line_of;
use crate::types::OutlineKind;

/// The thing a definition is.
#[expect(
    missing_docs,
    reason = "by design: a variant without a line of its own is what its name says"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thing {
    Function,
    /// A function declared without a body: a trait's or an interface's
    /// method, an overload.
    Signature,
    /// A function that makes a value of its type, where it has its type's
    /// name: in Java, C# and C++.
    Constructor,
    Class,
    /// A class whose methods run one at a time: Swift's `actor`.
    Actor,
    Struct,
    Union,
    Enum,
    Interface,
    Trait,
    Protocol,
    /// A name given to a type.
    Type,
    Impl,
    /// Members added to a type defined elsewhere: Swift's `extension`.
    Extension,
    Object,
    /// A module or a namespace.
    Module,
    Constant,
    Static,
    Variable,
    /// A variable of the whole program, even set in a function: a shell's.
    Global,
    /// A member read and set as a variable is: a `val` or a `var` of Kotlin
    /// and Scala too, in a type or in a file.
    Property,
    Field,
    /// A macro that takes arguments.
    Macro,
    /// A name a preprocessor replaces with its text: C's `#define LIMIT 1`.
    /// It is a constant, a header's guard or a switch between compilers, and
    /// in a C++ header of 3,000 lines the switches filled 79 of an outline's
    /// first 100 rows. So an outline leaves it out.
    Define,
    /// An `export` around a definition.
    Export,
}

impl Thing {
    /// The word a label prints before the name: `usage in function f`.
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Function | Self::Signature | Self::Constructor => "function",
            Self::Class => "class",
            Self::Actor => "actor",
            Self::Struct => "struct",
            Self::Union => "union",
            Self::Enum => "enum",
            Self::Interface => "interface",
            Self::Trait => "trait",
            Self::Protocol => "protocol",
            Self::Type => "type",
            Self::Impl => "impl",
            Self::Extension => "extension",
            Self::Object => "object",
            Self::Module => "module",
            Self::Constant => "const",
            Self::Static => "static",
            Self::Variable | Self::Global => "variable",
            Self::Property => "property",
            Self::Field => "field",
            Self::Macro | Self::Define => "macro",
            Self::Export => "export",
        }
    }

    /// How high a definition ranks among those of one name.
    const fn weight(self) -> u16 {
        match self {
            Self::Function
            | Self::Class
            | Self::Actor
            | Self::Struct
            | Self::Union
            | Self::Enum
            | Self::Interface
            | Self::Trait
            | Self::Protocol
            | Self::Type => 100,
            Self::Impl | Self::Extension | Self::Object => 90,
            Self::Constant | Self::Static | Self::Macro | Self::Define => 80,
            Self::Module | Self::Property | Self::Field => 70,
            // Well below the type it shares a name with, which can be in
            // another file, and above its own declaration.
            Self::Global | Self::Constructor => 60,
            // Below the body that implements it.
            Self::Signature | Self::Export => 50,
            Self::Variable => 40,
        }
    }

    /// The kind of entry it is in an outline. `None` for what an outline
    /// leaves out.
    const fn outlined(self) -> Option<OutlineKind> {
        Some(match self {
            Self::Function | Self::Signature | Self::Constructor | Self::Macro => {
                OutlineKind::Function
            }
            Self::Class => OutlineKind::Class,
            Self::Actor => OutlineKind::Actor,
            Self::Struct => OutlineKind::Struct,
            Self::Union => OutlineKind::Union,
            Self::Enum => OutlineKind::Enum,
            Self::Interface => OutlineKind::Interface,
            Self::Trait => OutlineKind::Trait,
            Self::Protocol => OutlineKind::Protocol,
            Self::Type => OutlineKind::TypeAlias,
            Self::Impl => OutlineKind::Impl,
            Self::Extension => OutlineKind::Extension,
            Self::Object => OutlineKind::Object,
            Self::Module => OutlineKind::Module,
            Self::Constant => OutlineKind::Constant,
            Self::Static => OutlineKind::Static,
            Self::Variable | Self::Global => OutlineKind::Variable,
            Self::Property => OutlineKind::Property,
            // With the fields of its classes, a Python file of data models
            // went from 48 entries to 264. The entry of an `export` is the
            // definition it wraps.
            Self::Field | Self::Define | Self::Export => return None,
        })
    }

    /// Whether its name is one that other files use as a type's: a type's
    /// own, or a module's.
    pub(crate) const fn is_type(self) -> bool {
        match self {
            Self::Impl | Self::Extension => false,
            Self::Type => true,
            _ => self.holds_members(),
        }
    }

    /// Whether it holds other definitions as its members: a type or a module.
    pub(crate) const fn holds_members(self) -> bool {
        match self {
            Self::Class
            | Self::Actor
            | Self::Struct
            | Self::Union
            | Self::Enum
            | Self::Interface
            | Self::Trait
            | Self::Protocol
            | Self::Impl
            | Self::Extension
            | Self::Object
            | Self::Module => true,
            Self::Function
            | Self::Signature
            | Self::Constructor
            | Self::Type
            | Self::Constant
            | Self::Static
            | Self::Variable
            | Self::Global
            | Self::Property
            | Self::Field
            | Self::Macro
            | Self::Define
            | Self::Export => false,
        }
    }

    /// Whether it binds a value to a name, which a function's body can do
    /// for itself alone.
    pub(crate) const fn is_binding(self) -> bool {
        match self {
            Self::Constant | Self::Static | Self::Variable | Self::Global | Self::Property => true,
            Self::Function
            | Self::Signature
            | Self::Constructor
            | Self::Class
            | Self::Actor
            | Self::Struct
            | Self::Union
            | Self::Enum
            | Self::Interface
            | Self::Trait
            | Self::Protocol
            | Self::Type
            | Self::Impl
            | Self::Extension
            | Self::Object
            | Self::Module
            | Self::Field
            | Self::Macro
            | Self::Define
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
    /// The outline, which lists the definitions of a file and their members.
    Outline,
}

impl Reader {
    fn takes(self, row: &Row) -> bool {
        match self {
            // The definition an `export` wraps is found by itself.
            Self::Search => row.thing != Thing::Export && !row.has(Difference::NotInSearch),
            // Code in a field's initializer is in the type.
            Self::Scope => row.thing != Thing::Field && !row.has(Difference::NotInScope),
            Self::Outline => row.outlined().is_some() && !row.has(Difference::NotInOutline),
        }
    }

    /// Whether a definition of `row` is none to this reader when a function
    /// holds it.
    fn leaves_to_function(self, row: &Row) -> bool {
        row.thing.is_binding()
            // A search finds a global wherever it is set. The code that sets
            // it runs in the function, so that is the code's scope.
            && !(self == Self::Search && row.thing == Thing::Global)
    }
}

/// An answer that does not follow from the thing a row defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Difference {
    /// Symbol search does not find it: the name is another row's to define.
    NotInSearch,
    /// The scope of a line never names it: the name is another row's to
    /// define.
    NotInScope,
    /// The outline does not list it: the name is in another row's entry.
    NotInOutline,
    /// The outline lists it as an entry of this kind.
    OutlinedAs(OutlineKind),
    /// It ranks at this weight.
    Weight(u16),
    /// It nests what it holds as a module does (see
    /// [`Definitions::is_module`]).
    NestsAsModule,
    /// At the top of a file it nests nothing, as a statement there. Its node
    /// need not define a name: it is a Ruby assignment, a C++ declaration or
    /// an Elixir call.
    FreeAtTop,
    /// It is the owner of the definitions in it, though its thing holds no
    /// members.
    Owns,
    /// One file holds all of the module, where another language's can go on in
    /// a second file.
    Closed,
}

impl Difference {
    /// Of a row only the outline takes.
    pub(crate) const ONLY_IN_OUTLINE: &'static [Self] = &[Self::NotInSearch, Self::NotInScope];
}

/// Reads the name a node defines, given the lines of its file. `None` when
/// the node defines nothing.
pub(crate) type NameReader = fn(Node, &[&str]) -> Option<String>;

/// Gives the node of the name a node defines, given the lines of its file.
/// `None` when the node defines nothing.
pub(crate) type NameNode = for<'t> fn(Node<'t>, &[&str]) -> Option<Node<'t>>;

/// Gives what a declaration declares, in source order: the node of each name,
/// and of each pattern that takes a value apart.
pub(crate) type TargetReader = for<'t> fn(Node<'t>) -> Vec<Node<'t>>;

/// Whether a target, or a part of one that is a pattern, is a name the
/// declaration binds, given its text.
pub(crate) type IsName = fn(Node, &str) -> bool;

/// Where the nodes of a row have their names.
#[derive(Clone, Copy)]
enum Naming {
    /// One, in a field most grammars keep a name in. A node without it is a
    /// definition without a name: `enum { LEFT }`.
    InField,
    /// One, or none, in the node the row's own reader gives.
    At(NameNode),
    /// One, or none, as the row's own reader says it, whether or not the
    /// source spells it so.
    Read(NameReader),
    /// Any number, in the targets of a declaration.
    Bound(TargetReader, IsName),
}

/// What the nodes of one kind define. Several rows may share a kind: a node
/// is of the first that is for it.
pub struct Row {
    /// The node kind, or in Elixir the word a call or an attribute starts
    /// with.
    pub kind: &'static str,
    pub(crate) thing: Thing,
    /// Which nodes of its kind it is for. `None` for all of them.
    when: Option<fn(Node) -> bool>,
    /// The same, by what the lines of the file say of the node.
    when_marked: Option<fn(Node, &[&str]) -> bool>,
    naming: Naming,
    differs: &'static [Difference],
}

impl Row {
    pub(crate) const fn new(kind: &'static str, thing: Thing) -> Self {
        Self {
            kind,
            thing,
            when: None,
            when_marked: None,
            naming: Naming::InField,
            differs: &[],
        }
    }

    /// The row for those nodes of its kind that `holds` says.
    pub(crate) const fn when(self, holds: fn(Node) -> bool) -> Self {
        Self {
            when: Some(holds),
            ..self
        }
    }

    /// The row for those nodes of its kind that `holds` says, given the lines
    /// of their file.
    pub(crate) const fn when_marked(self, holds: fn(Node, &[&str]) -> bool) -> Self {
        Self {
            when_marked: Some(holds),
            ..self
        }
    }

    fn is_for(&self, node: Node, lines: &[&str]) -> bool {
        self.when.is_none_or(|holds| holds(node))
            && self.when_marked.is_none_or(|holds| holds(node, lines))
    }

    /// The row whose names stand in the nodes `name` gives.
    pub(crate) const fn named_at(self, name: NameNode) -> Self {
        Self {
            naming: Naming::At(name),
            ..self
        }
    }

    /// The row with a name reader of its own.
    pub(crate) const fn named(self, name: NameReader) -> Self {
        Self {
            naming: Naming::Read(name),
            ..self
        }
    }

    /// The row of a declaration that can bind several names: those in its
    /// `targets` that `is_name` says.
    pub(crate) const fn binding(self, targets: TargetReader, is_name: IsName) -> Self {
        Self {
            naming: Naming::Bound(targets, is_name),
            ..self
        }
    }

    pub(crate) const fn differs(self, differs: &'static [Difference]) -> Self {
        Self { differs, ..self }
    }

    fn has(&self, difference: Difference) -> bool {
        self.differs.contains(&difference)
    }

    /// The names `node` defines, in source order.
    fn names_of(&self, node: Node, lines: &[&str]) -> Vec<Name> {
        let name = match self.naming {
            Naming::InField => extract_definition_name(node, lines),
            Naming::At(name) => name(node, lines).map(|name| first_line(name, lines).to_owned()),
            Naming::Read(read) => read(node, lines),
            Naming::Bound(..) => {
                let names = self.name_nodes_of(node, lines).into_iter();
                let names = names.map(|part| Name {
                    text: name_text(part, lines),
                    line: line_of(part),
                });
                return names.collect();
            }
        };
        let name = name.map(|text| Name {
            text,
            line: name_line(node),
        });
        name.into_iter().collect()
    }

    /// The nodes that spell the names `node` defines. None for a name the
    /// source does not spell: Swift's `deinit`.
    fn name_nodes_of<'t>(&self, node: Node<'t>, lines: &[&str]) -> Vec<Node<'t>> {
        let name = match self.naming {
            Naming::InField | Naming::Read(_) => name_node(node),
            Naming::At(name) => name(node, lines),
            Naming::Bound(targets, is_name) => {
                let parts = targets(node).into_iter().flat_map(bound_parts);
                return parts
                    .filter(|part| is_name(*part, &name_text(*part, lines)))
                    .collect();
            }
        };
        name.into_iter().collect()
    }

    fn outlined(&self) -> Option<OutlineKind> {
        let own = self.differs.iter().find_map(|difference| match difference {
            Difference::OutlinedAs(kind) => Some(*kind),
            _ => None,
        });
        own.or_else(|| self.thing.outlined())
    }

    fn weight(&self) -> u16 {
        let own = self.differs.iter().find_map(|difference| match difference {
            Difference::Weight(weight) => Some(*weight),
            _ => None,
        });
        own.unwrap_or_else(|| self.thing.weight())
    }
}

/// A name a node defines.
pub struct Name {
    /// The name.
    pub text: String,
    /// The line it stands on: below the first line of its definition when
    /// decorators or annotations open that (`@Injectable()` above `class
    /// Service`), or other names do.
    pub line: u32,
}

/// The line of the name of `node`, or its first line when no field holds one.
fn name_line(node: Node) -> u32 {
    let name = ["name", "identifier", "declarator"]
        .iter()
        .find_map(|field| node.child_by_field_name(field));
    line_of(name.unwrap_or(node))
}

/// What a node defines, to the reader that asked.
pub struct Definition<'t> {
    first: Name,
    /// The names it binds after the first.
    others: Vec<Name>,
    node: Node<'t>,
    defines: &'t Definitions,
    row: &'static Row,
    reader: Reader,
}

impl<'t> Definition<'t> {
    /// The name it defines, or the first of several.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.first.text
    }

    /// Each name it defines, in source order.
    pub fn names(&self) -> impl Iterator<Item = &Name> {
        std::iter::once(&self.first).chain(&self.others)
    }

    /// The nodes that spell its names, in source order.
    pub(crate) fn name_nodes(&self, lines: &[&str]) -> Vec<Node<'t>> {
        self.row.name_nodes_of(self.node, lines)
    }

    /// Whether `name` is one it defines.
    #[must_use]
    pub fn defines(&self, name: &str) -> bool {
        self.names().any(|defined| defined.text == name)
    }

    /// The names and patterns a declaration that can bind several holds, but
    /// for those that bind nothing. Empty for any other definition.
    pub(crate) fn targets(&self, lines: &[&str]) -> Vec<Node<'t>> {
        let Naming::Bound(targets, is_name) = self.row.naming else {
            return Vec::new();
        };
        let mut targets = targets(self.node);
        targets.retain(|target| {
            let mut parts = bound_parts(*target).into_iter();
            parts.any(|part| is_name(part, &name_text(part, lines)))
        });
        targets
    }

    /// The thing it is.
    #[must_use]
    pub fn thing(&self) -> Thing {
        self.row.thing
    }

    /// Whether it is a module that other files can hold more of.
    pub(crate) fn is_open_module(&self) -> bool {
        self.row.thing == Thing::Module && !self.row.has(Difference::Closed)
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
    pub fn is_local(&self, lines: &[&str]) -> bool {
        self.reader.leaves_to_function(self.row)
            && in_function(self.node, |node| self.defines.is_type(node, lines))
    }

    /// The kind of its outline entry.
    pub(crate) fn outlined(&self) -> Option<OutlineKind> {
        self.row.outlined()
    }

    /// Whether the outline lists the types in it with their members, as it
    /// does those of a file.
    pub(crate) fn lists_as_module(&self) -> bool {
        self.row.thing == Thing::Module
    }

    /// Whether it declares a function without a body, so a call that names
    /// it runs another definition.
    pub(crate) fn is_bodiless(&self) -> bool {
        self.row.thing == Thing::Signature
    }
}

/// What a node is looked up by, given the lines of its file.
type Key = for<'a> fn(Node<'a>, &[&'a str]) -> &'a str;

/// What a language's nodes define.
pub struct Definitions {
    key: Key,
    /// What each kind of node defines.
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

    /// What `node` is looked up by.
    pub(crate) fn key_of<'a>(&self, node: Node<'a>, lines: &[&'a str]) -> &'a str {
        (self.key)(node, lines)
    }

    fn row_of(&self, node: Node, lines: &[&str]) -> Option<&'static Row> {
        let key = self.key_of(node, lines);
        let mut rows = self.rows.iter().filter(|row| row.kind == key);
        rows.find(|row| row.is_for(node, lines))
    }

    /// The row of `node`, if `fits` holds for it. Most nodes are ruled out
    /// before a condition of a row, which can climb the tree, is asked.
    fn row_that(
        &self,
        node: Node,
        lines: &[&str],
        fits: impl Fn(&Row) -> bool,
    ) -> Option<&'static Row> {
        let key = self.key_of(node, lines);
        let mut rows = self.rows.iter().filter(|row| row.kind == key);
        if !rows.any(&fits) {
            return None;
        }
        self.row_of(node, lines).filter(|row| fits(row))
    }

    /// What `node` defines, and under what names. A definition local to a
    /// function is one too (see [`Definition::is_local`]).
    #[must_use]
    pub fn read<'t>(
        &'t self,
        node: Node<'t>,
        lines: &[&str],
        reader: Reader,
    ) -> Option<Definition<'t>> {
        self.read_or(node, lines, reader, || None)
    }

    /// [`Self::read`], where `unnamed` names a definition the source gives no
    /// name.
    pub(crate) fn read_or<'t>(
        &'t self,
        node: Node<'t>,
        lines: &[&str],
        reader: Reader,
        unnamed: impl Fn() -> Option<String>,
    ) -> Option<Definition<'t>> {
        let row = self.row_of(node, lines).filter(|row| reader.takes(row))?;
        let mut names = row.names_of(node, lines).into_iter();
        let in_field = matches!(row.naming, Naming::InField);
        let first = names.next().or_else(|| {
            let text = in_field.then(unnamed).flatten()?;
            let line = line_of(node);
            Some(Name { text, line })
        })?;
        Some(Definition {
            first,
            others: names.collect(),
            node,
            defines: self,
            row,
            reader,
        })
    }

    /// The name of `node`, when it owns the definitions in it: a type, a
    /// module, or a definition whose row says so.
    pub(crate) fn owner(&self, node: Node, lines: &[&str]) -> Option<String> {
        let owns = |row: &Row| row.thing.holds_members() || row.has(Difference::Owns);
        self.row_that(node, lines, owns)
            .and_then(|row| row.names_of(node, lines).into_iter().next())
            .map(|name| name.text)
    }

    /// Whether `node` is a type or a module, whose members are definitions of
    /// their own and sit no level deeper than it.
    #[must_use]
    pub fn is_type(&self, node: Node, lines: &[&str]) -> bool {
        self.row_that(node, lines, |row| row.thing.holds_members())
            .is_some()
    }

    /// Whether `node` is a module, a definition with a name that does not
    /// nest its members the way a type does.
    #[must_use]
    pub fn is_module(&self, node: Node, lines: &[&str]) -> bool {
        let nests = |row: &Row| row.thing == Thing::Module || row.has(Difference::NestsAsModule);
        self.row_that(node, lines, nests).is_some()
    }

    /// Whether `node` nests what it holds at the top of a file, where a
    /// statement that defines nothing does not.
    #[must_use]
    pub fn nests_at_top(&self, node: Node, lines: &[&str]) -> bool {
        self.row_of(node, lines)
            .is_some_and(|row| !row.has(Difference::FreeAtTop))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::table::spec;
    use crate::parsed::parse;
    use crate::types::Lang;

    /// Each language that looks a node up by its kind, its grammar, and its
    /// rows. Elixir looks up a call by its word.
    fn by_kind() -> impl Iterator<Item = (Lang, tree_sitter::Language, &'static [Row])> {
        Lang::ALL
            .iter()
            .filter(|lang| **lang != Lang::Elixir)
            .filter_map(|&lang| Some((lang, spec(lang).grammar?.into(), spec(lang).defines.rows)))
    }

    /// A name set again, or set on something else, is another definition's.
    #[test]
    fn a_declaration_defines_each_name_it_binds() {
        for (lang, source, kind, expected) in [
            (
                Lang::TypeScript,
                "const total = 42, { left, at: [right] } = pair;\n",
                "lexical_declaration",
                &["total", "left", "right"][..],
            ),
            (Lang::Python, "MAX = 1\n", "assignment", &["MAX"]),
            (
                Lang::Cpp,
                "template <typename T>\nstruct Till<\n    T,  // what it holds\n    void> {};\n",
                "struct_specifier",
                &["Till<T, void>"],
            ),
            (Lang::Python, "self.x = 2\n", "assignment", &[]),
            (
                Lang::Python,
                "a, (self.x, *b) = c = 3, 4\n",
                "assignment",
                &["a", "b", "c"],
            ),
            (Lang::Ruby, "LIMIT = 1\n", "assignment", &["LIMIT"]),
            (Lang::Ruby, "local = 2\n", "assignment", &[]),
            (
                Lang::Php,
                "<?php\nclass A { private $count = 1, $sum; }\n",
                "property_declaration",
                &["count", "sum"],
            ),
            (
                Lang::Swift,
                "let limit: Int = 1\n",
                "property_declaration",
                &["limit"],
            ),
            (
                Lang::Java,
                "class A { int a, b[]; }\n",
                "field_declaration",
                &["a", "b"],
            ),
            (Lang::Go, "package p\nvar _ = 1\n", "var_spec", &[]),
            (
                Lang::Kotlin,
                "val (left: Int, _) = pair\n",
                "property_declaration",
                &["left"],
            ),
        ] {
            let parsed = parse(source, lang);
            let lines = parsed.lines();
            let node = first_of(parsed.root(), kind);
            let read = spec(lang).defines.read(node, &lines, Reader::Search);
            let names = read.iter().flat_map(Definition::names);
            let names: Vec<&str> = names.map(|name| name.text.as_str()).collect();
            assert_eq!(names, expected, "{source}");
        }
    }

    /// The node of a name is the one that defines it, marked `|` here, wherever
    /// else in the definition the same word stands.
    #[test]
    fn a_name_stands_in_the_node_that_defines_it() {
        for (lang, kind, marked) in [
            (
                Lang::Go,
                "method_declaration",
                "package p\nfunc (run *T) |run() {}\n",
            ),
            (Lang::Go, "var_spec", "package p\nvar |a, |b int\n"),
            (
                Lang::C,
                "function_definition",
                "struct point |point(void) {}\n",
            ),
            (Lang::Rust, "impl_item", "impl<Foo> |Foo {}\n"),
            (Lang::Elixir, "call", "def |def(a), do: a\n"),
            (Lang::Elixir, "unary_operator", "@type |t(a) :: a\n"),
            (
                Lang::JavaScript,
                "assignment_expression",
                "send.|send = function () {};\n",
            ),
            (Lang::Bash, "variable_assignment", "|RATE=RATE\n"),
            (Lang::Swift, "deinit_declaration", "class A { deinit {} }\n"),
        ] {
            let source = marked.replace('|', "");
            let marks = marked.match_indices('|').enumerate();
            let expected: Vec<usize> = marks.map(|(before, (at, _))| at - before).collect();
            let parsed = parse(&source, lang);
            let lines = parsed.lines();
            let node = first_of(parsed.root(), kind);
            let read = spec(lang).defines.read(node, &lines, Reader::Outline);
            let names = read.expect("a definition").name_nodes(&lines);
            let starts: Vec<usize> = names.iter().map(Node::start_byte).collect();
            assert_eq!(starts, expected, "{marked}");
        }
    }

    /// The first node of `kind` in the tree under `root`.
    fn first_of<'t>(root: Node<'t>, kind: &str) -> Node<'t> {
        let mut nodes = vec![root];
        loop {
            let node = nodes.pop().expect("a node of the kind");
            if node.kind() == kind {
                break node;
            }
            nodes.extend(node.children(&mut node.walk()));
        }
    }

    fn has_kind(grammar: &tree_sitter::Language, kind: &str) -> bool {
        grammar.id_for_node_kind(kind, true) != 0
    }

    /// A misspelled kind would match no node and fail silently.
    #[test]
    fn every_row_and_body_is_of_a_node_kind_of_its_grammar() {
        for (lang, grammar, rows) in by_kind() {
            assert!(!rows.is_empty(), "{lang:?} defines nothing");
            for row in rows {
                assert!(has_kind(&grammar, row.kind), "{lang:?} has no {}", row.kind);
            }
            for body in spec(lang).entries.bodies {
                assert!(has_kind(&grammar, body), "{lang:?} has no {body}");
            }
        }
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
            rows.filter(move |row| row.kind == kind && row.when_marked.is_none())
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
                    (Lang::TypeScript, "type_alias_declaration"),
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
                    (Lang::Elixir, "defimpl"),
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
                    (Lang::Ruby, "assignment"),
                ],
            ),
            (
                70,
                &[
                    (Lang::Rust, "mod_item"),
                    (Lang::Kotlin, "property_declaration"),
                    (Lang::Scala, "val_definition"),
                    (Lang::Scala, "var_definition"),
                    (Lang::Java, "field_declaration"),
                    (Lang::JavaScript, "field_definition"),
                    (Lang::TypeScript, "public_field_definition"),
                    (Lang::TypeScript, "property_signature"),
                    (Lang::Swift, "protocol_property_declaration"),
                ],
            ),
            (
                60,
                &[
                    (Lang::Bash, "variable_assignment"),
                    (Lang::Java, "constructor_declaration"),
                    (Lang::CSharp, "constructor_declaration"),
                ],
            ),
            (
                50,
                &[
                    (Lang::Rust, "function_signature_item"),
                    (Lang::Go, "method_elem"),
                    (Lang::Scala, "function_declaration"),
                ],
            ),
            (
                40,
                &[
                    (Lang::JavaScript, "variable_declaration"),
                    (Lang::Go, "var_spec"),
                ],
            ),
        ] {
            for &(lang, kind) in kinds {
                let mut weights: Vec<u16> = rows(lang, kind).map(Row::weight).collect();
                weights.dedup();
                assert_eq!(weights, [weight], "{lang:?} {kind}");
            }
        }
    }
}
