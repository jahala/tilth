//! Scala language spec. Diverges on: callee filtering, because Scala calls a
//! method declared without a parameter list without one.

mod imports;

use tree_sitter::Node;

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::entries::DocMarks;
use crate::lang::import_rules::is_under;
use crate::lang::spec::{
    Bases, CallForms, EntryRules, LangSpec, NameRule, OutlineWords, OwnObject, SiblingRules,
    StdlibRule, StripFamily, TestRules,
};
use crate::lang::treesitter::name_fields;
use crate::types::{Lang, OutlineKind};

/// Every name; `callee_is_call` keeps the ones that call a method.
const CALLEE_QUERY: &str = concat!(
    "(identifier) @callee\n",
    // `new Till()`, `new books.Till()`, and each with type arguments.
    "(instance_expression [\n",
    "  (type_identifier) @callee\n",
    "  (stable_type_identifier (type_identifier) @callee .)\n",
    "  (generic_type type: [(type_identifier) @callee (stable_type_identifier (type_identifier) @callee .)])\n",
    "])\n",
);

/// What a name stands for where it is used, as far as its own file shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Referent {
    /// A method a use calls without an argument list: one declared with no
    /// parameter list (`def subtotal: Int`), or with only empty, `using` or
    /// `implicit` ones.
    Method,
    /// Anything a use reads or names without calling it: a `val`, a `var`, a
    /// parameter, a pattern's variable, an object, a class, or a method that
    /// takes arguments (named alone, it is a function value).
    Value,
}

/// Whether the captured identifier `node` calls a method.
///
/// A call with an argument list names its method as the `function` of a
/// `call_expression`, directly, through a selection (`o.f()`) or through
/// type arguments (`f[T]()`); an alphanumeric infix operator (`a max b`)
/// calls its method too. A call without an argument list is a bare
/// `identifier` (`subtotal + 1`) or a `field_expression` (`this.subtotal`),
/// the same nodes a read of a `val` or a parameter makes, so the declaration
/// the name resolves to decides:
///
/// - A bare name resolves by Scala's scoping: the innermost enclosing block,
///   parameter list, pattern or class body that declares it.
/// - `this.name` resolves among the members of the class `this` is.
/// - `super.name` always calls: Scala forbids `super` on a value.
///
/// A use scoping cannot settle (a selection from another value, as in
/// `order.subtotal`, or a member inherited from elsewhere) is a call when
/// the file declares a member of that name, and declares it only as a
/// method a use calls without an argument list. Whether the value's type is
/// the one declaring it is beyond one file's syntax, as it is for every
/// call caller search matches by name.
fn callee_is_call(node: &Node, source: &[u8]) -> bool {
    let id = *node;
    // The query takes a type's name from a `new` alone.
    if id.kind() == "type_identifier" {
        return true;
    }
    let Some(parent) = id.parent() else {
        return false;
    };
    match parent.kind() {
        "infix_expression" if is_under(parent, "operator", id) => return true,
        // Paths name packages and modules. A stable path's every step is a
        // `val`, an object or a package, so none of them calls a method. The
        // `s` of `s"…"` names a method of `StringContext`, never one in scope.
        "interpolated_string_expression"
        | "import_declaration"
        | "export_declaration"
        | "namespace_selectors"
        | "arrow_renamed_identifier"
        | "package_identifier"
        | "stable_identifier"
        | "stable_type_identifier" => return false,
        _ => {}
    }
    let receiver = if parent.kind() == "field_expression" && is_under(parent, "field", id) {
        parent.child_by_field_name("value")
    } else {
        None
    };
    let mut expr = if receiver.is_some() { parent } else { id };
    if let Some(generic) = expr
        .parent()
        .filter(|p| p.kind() == "generic_function" && is_under(*p, "function", expr))
    {
        expr = generic;
    }
    if let Some(p) = expr.parent() {
        match p.kind() {
            "call_expression" if is_under(p, "function", expr) => return true,
            // `x = 1` assigns a `var`, `o.x = 1` calls a setter, and
            // `f(x = 1)` names a parameter: none calls `x`.
            "assignment_expression" if is_under(p, "left", expr) => return false,
            _ => {}
        }
    }
    let name = &source[id.byte_range()];
    let settled = match receiver.map(|r| &source[r.byte_range()]) {
        None => match resolve(id, name, source) {
            Some((_, decl, _)) if decl == id => return false,
            found => found.map(|(_, _, referent)| referent),
        },
        Some(b"super") => return true,
        Some(b"this") => member_of_this(id, name, source),
        Some(_) => None,
    };
    settled.map_or_else(
        || members_are_methods(id, name, source),
        |referent| referent == Referent::Method,
    )
}

/// Whether the file around `id` declares a member `name`, and every member
/// it declares by that name is a method a use calls without an argument
/// list. A member is what a selection can reach: a declaration in a class,
/// object or trait body or at the top of the file, or a class parameter. A
/// local and a method's parameter are not. Each whole-word occurrence of the
/// name is a declaration when it resolves to itself.
fn members_are_methods(id: Node, name: &[u8], source: &[u8]) -> bool {
    let mut root = id;
    while let Some(parent) = root.parent() {
        root = parent;
    }
    let mut declarations = memchr::memmem::find_iter(source, name).filter_map(|at| {
        let range = at..at + name.len();
        let whole_word = !source[..range.start].last().is_some_and(|&b| name_byte(b))
            && !source.get(range.end).is_some_and(|&b| name_byte(b));
        let occurrence = root
            .named_descendant_for_byte_range(range.start, range.end)
            .filter(|n| {
                whole_word
                    && n.kind() == "identifier"
                    && n.byte_range() == range
                    && n.parent().is_some_and(|p| may_name_a_member(p.kind()))
            })?;
        resolve(occurrence, name, source)
            .filter(|&(scope, decl, _)| decl == occurrence && MEMBER_SCOPES.contains(&scope.kind()))
            .map(|(_, _, referent)| referent)
    });
    declarations
        .next()
        .is_some_and(|first| first == Referent::Method)
        && declarations.all(|referent| referent == Referent::Method)
}

/// Whether an identifier whose parent is a `kind` node may be the name a
/// member declares: a definition's or declaration's name, a variable in a
/// `val`'s pattern, or a class parameter. Most occurrences of a name are
/// uses, and this spares resolving each of them.
fn may_name_a_member(kind: &str) -> bool {
    matches!(
        kind,
        "function_definition"
            | "function_declaration"
            | "val_definition"
            | "var_definition"
            | "val_declaration"
            | "var_declaration"
            | "class_definition"
            | "object_definition"
            | "trait_definition"
            | "enum_definition"
            | "given_definition"
            | "type_definition"
            | "class_parameter"
    ) || kind.ends_with("_pattern")
}

/// Whether Scala reads `b` as part of an alphanumeric name: ASCII letters,
/// digits, `_` and `$`, and every byte of a non-ASCII character.
fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii()
}

/// Scopes whose declarations are members, which a selection can reach.
const MEMBER_SCOPES: &[&str] = &[
    "compilation_unit",
    "template_body",
    "class_definition",
    "trait_definition",
    "enum_definition",
];

/// The declaration a bare `name` at `id` resolves to: the first of `id`'s
/// enclosing scopes that declares the name, the identifier that declares it
/// there, and what it declares. A declaration's own name resolves to itself.
fn resolve<'t>(id: Node<'t>, name: &[u8], source: &[u8]) -> Option<(Node<'t>, Node<'t>, Referent)> {
    std::iter::successors(id.parent(), Node::parent).find_map(|scope| {
        declared_in(scope, name, source).map(|(decl, referent)| (scope, decl, referent))
    })
}

/// What `name` stands for as a member of the class, object or trait that
/// `this` at `id` refers to: the innermost class body around `id`, with the
/// class's own parameters.
fn member_of_this(id: Node, name: &[u8], source: &[u8]) -> Option<Referent> {
    let body =
        std::iter::successors(id.parent(), Node::parent).find(|n| n.kind() == "template_body")?;
    declared_in(body, name, source)
        .or_else(|| declared_in(body.parent()?, name, source))
        .map(|(_, referent)| referent)
}

/// The identifier that declares `name` directly in `scope`, if any, and what
/// it declares. A block, a class body or a file declares its members; a
/// method, class, lambda or extension its parameters; a `case` its pattern's
/// variables; a `for` its generators' variables.
fn declared_in<'t>(scope: Node<'t>, name: &[u8], source: &[u8]) -> Option<(Node<'t>, Referent)> {
    let mut cursor = scope.walk();
    let value = |decl: Option<Node<'t>>| decl.map(|d| (d, Referent::Value));
    match scope.kind() {
        "compilation_unit" | "template_body" | "block" | "indented_block" => scope
            .named_children(&mut cursor)
            .find_map(|member| member_named(member, name, source)),
        "function_definition"
        | "function_declaration"
        | "class_definition"
        | "trait_definition"
        | "enum_definition"
        | "given_definition"
        | "extension_definition" => value(
            scope
                .children(&mut cursor)
                .filter(|c| {
                    matches!(
                        c.kind(),
                        "parameters" | "class_parameters" | "type_parameters"
                    )
                })
                .find_map(|list| parameter_named(list, name, source)),
        ),
        "lambda_expression" => value(
            scope
                .child_by_field_name("parameters")
                .and_then(|list| parameter_named(list, name, source)),
        ),
        "colon_argument" => value(
            scope
                .children_by_field_name("lambda_start", &mut cursor)
                .find_map(|list| parameter_named(list, name, source)),
        ),
        "case_clause" => value(
            scope
                .child_by_field_name("pattern")
                .and_then(|pattern| pattern_binding(pattern, name, source)),
        ),
        "for_expression" => value(
            scope
                .children_by_field_name("enumerators", &mut cursor)
                .find_map(|list| generator_binding(list, name, source)),
        ),
        _ => None,
    }
}

/// The identifier that declares `name` as the member `member` of a block,
/// class body or file, and what it declares.
fn member_named<'t>(member: Node<'t>, name: &[u8], source: &[u8]) -> Option<(Node<'t>, Referent)> {
    let is_name = |n: &Node| &source[n.byte_range()] == name;
    match member.kind() {
        "function_definition" | "function_declaration" => {
            let decl = member.child_by_field_name("name").filter(is_name)?;
            let referent = if takes_no_arguments(member) {
                Referent::Method
            } else {
                Referent::Value
            };
            Some((decl, referent))
        }
        "val_definition" | "var_definition" | "val_declaration" | "var_declaration" => member
            .child_by_field_name("pattern")
            .or_else(|| member.child_by_field_name("name"))
            .and_then(|pattern| pattern_binding(pattern, name, source))
            .map(|decl| (decl, Referent::Value)),
        "class_definition" | "object_definition" | "trait_definition" | "enum_definition"
        | "given_definition" | "type_definition" => member
            .child_by_field_name("name")
            .filter(is_name)
            .map(|decl| (decl, Referent::Value)),
        // An extension's methods take their receiver from the extension.
        "extension_definition" => {
            let body = member.child_by_field_name("body")?;
            member_named(body, name, source).or_else(|| {
                let mut cursor = body.walk();
                body.named_children(&mut cursor)
                    .find_map(|m| member_named(m, name, source))
            })
        }
        _ => None,
    }
}

/// Whether a method is called without an argument list: every parameter
/// list it declares is empty, supplied by the compiler (`using`,
/// `implicit`), or a list of type parameters.
fn takes_no_arguments(def: Node) -> bool {
    let mut cursor = def.walk();
    def.children_by_field_name("parameters", &mut cursor)
        .all(|list| {
            let mut tokens = list.walk();
            list.kind() == "type_parameters"
                || list.named_child_count() == 0
                || list
                    .children(&mut tokens)
                    .any(|t| matches!(t.kind(), "using" | "implicit"))
        })
}

/// The identifier in a parameter list that names a parameter `name`: a
/// method's or class's `parameters`, a lambda's `bindings`, a lambda's lone
/// parameter, or a list of type parameters.
fn parameter_named<'t>(list: Node<'t>, name: &[u8], source: &[u8]) -> Option<Node<'t>> {
    let is_name = |n: &Node| &source[n.byte_range()] == name;
    if list.kind() == "identifier" {
        return Some(list).filter(is_name);
    }
    let mut cursor = list.walk();
    list.named_children(&mut cursor).find_map(|param| {
        if param.kind() == "identifier" {
            Some(param).filter(is_name)
        } else {
            param.child_by_field_name("name").filter(is_name)
        }
    })
}

/// The variable a pattern binds as `name`, if it binds one: a plain
/// identifier, at any depth inside tuple, constructor, typed, `@` and other
/// patterns. A name that starts with an upper-case letter refers to a stable
/// value (`case None`), and so does a back-quoted one, so neither binds.
fn pattern_binding<'t>(pattern: Node<'t>, name: &[u8], source: &[u8]) -> Option<Node<'t>> {
    match pattern.kind() {
        "identifier" => Some(pattern).filter(|p| {
            let text = &source[p.byte_range()];
            text == name && !is_stable(text)
        }),
        kind if kind.ends_with("_pattern") => {
            let mut cursor = pattern.walk();
            pattern
                .named_children(&mut cursor)
                .find_map(|part| pattern_binding(part, name, source))
        }
        _ => None,
    }
}

/// The variable a `for`'s enumerators bind as `name`: the pattern before a
/// generator's `<-` or a definition's `=`. A guard (`if ...`) binds nothing.
fn generator_binding<'t>(enumerators: Node<'t>, name: &[u8], source: &[u8]) -> Option<Node<'t>> {
    let mut cursor = enumerators.walk();
    enumerators
        .named_children(&mut cursor)
        .filter(|e| e.kind() == "enumerator")
        .find_map(|enumerator| {
            let mut tokens = enumerator.walk();
            let binds = enumerator
                .children(&mut tokens)
                .any(|t| matches!(t.kind(), "<-" | "="));
            binds
                .then(|| enumerator.named_child(0))
                .flatten()
                .and_then(|pattern| pattern_binding(pattern, name, source))
        })
}

const SIBLING_QUERY: &str = concat!(
    "(field_expression (identifier) @obj (identifier) @ref)\n",
    "(call_expression function: (field_expression (identifier) @obj (identifier) @ref))\n",
);

const DEFINES: Definitions = Definitions::by_kind(&[
    Row::new("function_definition", Thing::Function),
    Row::new("function_declaration", Thing::Signature),
    Row::new("class_definition", Thing::Class),
    Row::new("trait_definition", Thing::Trait),
    Row::new("enum_definition", Thing::Enum),
    Row::new("type_definition", Thing::Type),
    Row::new("object_definition", Thing::Object),
    // `case Left, Right` and `case Note(size: Int)`.
    Row::new("simple_enum_case", Thing::Field),
    Row::new("full_enum_case", Thing::Field),
    // An outline says which of the two it is, in Scala's own word.
    Row::new("val_definition", Thing::Property)
        .binding(bound, binds)
        .differs(&[Difference::OutlinedAs(OutlineKind::ImmutableVariable)]),
    Row::new("var_definition", Thing::Property)
        .binding(bound, binds)
        .differs(&[Difference::OutlinedAs(OutlineKind::Variable)]),
    // Those a trait leaves to what extends it: `val left, right: Int`.
    Row::new("val_declaration", Thing::Property)
        .binding(name_fields, |_, _| true)
        .differs(&[Difference::OutlinedAs(OutlineKind::ImmutableVariable)]),
    Row::new("var_declaration", Thing::Property)
        .binding(name_fields, |_, _| true)
        .differs(&[Difference::OutlinedAs(OutlineKind::Variable)]),
]);

fn bound(definition: Node) -> Vec<Node> {
    let pattern = definition.child_by_field_name("pattern");
    pattern.into_iter().collect()
}

/// Whether part of what a `val` or a `var` is bound to is a name it binds. In
/// `val Limit = 1` and `val First, Second = 1` each name is one; in a pattern
/// an upper-case one refers to a stable value (see [`is_stable`]).
fn binds(part: Node, name: &str) -> bool {
    let in_pattern = |p: Node| p.kind().ends_with("_pattern");
    part.kind() == "identifier"
        && !(is_stable(name.as_bytes()) && part.parent().is_some_and(in_pattern))
}

/// Whether `name` in a pattern refers to a value defined elsewhere, as in
/// `case None`, and binds nothing.
fn is_stable(name: &[u8]) -> bool {
    name.first().is_some_and(u8::is_ascii_uppercase)
}

/// sbt's folder of integration tests has a name that says so only by its
/// place: `it` opens many a package too (`it.unibo`).
const TESTS: TestRules = TestRules {
    directory: |dir| {
        if dir.ends_with("src/it/scala") {
            return Some("src/it/scala/");
        }
        (TestRules::BY_SOURCE_SET.directory)(dir)
    },
    ..TestRules::BY_SOURCE_SET
};

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Scala",
    // The build files of sbt and Mill are Scala.
    extensions: &["scala", "sc", "sbt", "mill"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_scala::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: Some(SiblingRules {
        query: SIBLING_QUERY,
        own: OwnObject::Named("this"),
    }),
    stdlib: StdlibRule::None,
    manifests: &["build.sbt"],
    defines: DEFINES,
    entries: EntryRules {
        doc_marks: DocMarks::BLOCK,
        ..EntryRules::COMMON
    },
    imports: imports::IMPORTS,
    names: NameRule {
        signs: &[],
        letters: &['$'],
        marks: &[],
    },
    line_comment: "//",
    strip_family: Some(StripFamily::JavaKotlinCSharp),
    callee_filter: Some(callee_is_call),
    calls_into: &[Lang::Java, Lang::Kotlin],
    call_forms: CallForms {
        own: &["this"],
        members_bare: true,
        bases: Bases::Typed(&["extends_clause"]),
        type_mark: Some("new"),
        ..CallForms::PLAIN
    },
    tests: TESTS,
    words: OutlineWords {
        function: "def",
        ..OutlineWords::COMMON
    },
};
