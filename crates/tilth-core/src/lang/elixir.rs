//! Elixir language spec. Diverges on what defines a name: in Elixir every
//! definition is a `call` node whose `target` identifier is the keyword
//! (`def`, `defmodule`, …), or an attribute around one (`@type`), so its
//! table looks both up by that word. The same shape makes a function's head
//! look like a call, which `callee_is_call` rejects.

use crate::lang::definitions::{Definitions, Difference, Row, Thing};
use crate::lang::entries::header;
use crate::lang::import_rules::{
    Binding, Import, ImportRules, Reference, Statements, compact, join_path, last_name,
    module_by_stem, text,
};
use crate::lang::spec::{
    CallForms, EntryRules, LangSpec, NameRule, OutlineWords, StdlibRule, TestRules,
};
use crate::lang::treesitter::{NodeTextMode, first_line, has_child, node_text_simple};
use crate::types::OutlineKind;

const CALLEE_QUERY: &str = concat!(
    "(call target: (identifier) @callee)\n",
    "(call target: (dot right: (identifier) @callee))\n",
);

/// Drop the `@callee` of a keyword, which only a call through a module
/// (`Repo.import()`) is not, and of a function head. A definition is a `call` whose
/// first argument is the head, and the head of `def build(attrs)` is a
/// `build(attrs)` call, so the query's first pattern matches it although
/// nothing calls `build` there. A guard wraps the head as the left operand
/// of `when`, which is unwrapped the way the definition-name extractor
/// unwraps it. Calls in a guard's right operand, in default arguments and in
/// the body are calls, and pass.
fn callee_is_call(node: &tree_sitter::Node, source: &[u8]) -> bool {
    let Some(call) = node.parent().filter(|p| p.kind() == "call") else {
        return true;
    };
    !node.utf8_text(source).is_ok_and(is_keyword) && !is_function_head(call, source)
}

/// Whether `call` is the head of a function definition.
fn is_function_head(call: tree_sitter::Node, source: &[u8]) -> bool {
    let mut head = call;
    while let Some(guard) = head
        .parent()
        .filter(|p| p.kind() == "binary_operator" && p.child_by_field_name("left") == Some(head))
    {
        head = guard;
    }
    let Some(args) = head.parent().filter(|p| p.kind() == "arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    if args.named_children(&mut cursor).next() != Some(head) {
        return false;
    }
    args.parent()
        .and_then(|definition| definition.child_by_field_name("target"))
        .and_then(|keyword| keyword.utf8_text(source).ok())
        .is_some_and(|keyword| {
            let mut rows = DEFINES.rows.iter();
            rows.any(|row| row.kind == keyword && row.thing == Thing::Function)
        })
}

const TESTS: TestRules = TestRules {
    file_name: |stem, extension| {
        (stem.ends_with("_test") && extension == "exs").then_some("*_test.exs")
    },
    ..TestRules::BY_DIRECTORY
};

/// The directives that name a module, which are `call` nodes too.
const DIRECTIVES: &[&str] = &["alias", "import", "use", "require"];

/// Whether a `call` of `name` defines something or names a module.
fn is_keyword(name: &str) -> bool {
    DEFINES.rows.iter().any(|row| row.kind == name)
        || DIRECTIVES.contains(&name)
        || name == "defoverridable"
}

/// Every definition is a `call` or an attribute, told apart by the word it
/// starts with.
const DEFINES: Definitions = Definitions::keyed(
    word,
    &[
        // A module is Elixir's unit of code, as a class is elsewhere, so it
        // ranks as one.
        Row::new("defmodule", Thing::Module)
            .named(module_name)
            .differs(&[Difference::Weight(100)]),
        Row::new("defprotocol", Thing::Protocol)
            .named(module_name)
            .differs(MODULE),
        Row::new("defimpl", Thing::Impl)
            .named(module_name)
            .differs(MODULE),
        head("def"),
        function("def"),
        head("defp"),
        function("defp"),
        head("defmacro"),
        function("defmacro"),
        head("defmacrop"),
        function("defmacrop"),
        function("defguard"),
        function("defguardp"),
        function("defdelegate"),
        structure("defstruct"),
        structure("defexception"),
        Row::new("@type", Thing::Type).named(type_name),
        Row::new("@typep", Thing::Type).named(type_name),
        Row::new("@opaque", Thing::Type).named(type_name),
        Row::new("@callback", Thing::Signature).named(callback_name),
        Row::new("@macrocallback", Thing::Signature).named(callback_name),
    ],
);

/// A function owns the definitions in it: a `def` that a macro injects is the
/// macro's.
const fn function(word: &'static str) -> Row {
    Row::new(word, Thing::Function)
        .named(head_name)
        .differs(&[Difference::Owns, Difference::FreeAtTop])
}

/// A head alone: a function of a protocol, or the one that gives a function
/// with several clauses its defaults.
const fn head(word: &'static str) -> Row {
    Row::new(word, Thing::Signature)
        .when(is_head_alone)
        .named(head_name)
        .differs(&[Difference::FreeAtTop])
}

/// A struct is the module around it (`%MyModule{}`) and has no name of its
/// own, so it goes by the word that defines it. That word names a macro
/// (`Kernel.defstruct`), whose definition ranks above each use of it.
const fn structure(word: &'static str) -> Row {
    Row::new(word, Thing::Struct)
        .named(keyword)
        .differs(&[Difference::FreeAtTop, Difference::Weight(80)])
}

/// A protocol and an implementation are modules too.
const MODULE: &[Difference] = &[Difference::NestsAsModule];

/// The word a call or an attribute starts with: `def`, `@type`. Any other node
/// has none, and not its kind either: a module's name is an `alias` node.
fn word<'a>(node: tree_sitter::Node<'a>, lines: &[&'a str]) -> &'a str {
    if let Some(name) = attribute_name(node, lines) {
        // `@ type` is one too, so the row spells the word.
        let mut words = DEFINES.rows.iter().map(|row| row.kind);
        return words
            .find(|word| word.strip_prefix('@') == Some(name))
            .unwrap_or_default();
    }
    let target = (node.kind() == "call")
        .then(|| node.child_by_field_name("target"))
        .flatten();
    target.map_or("", |target| first_line(target, lines))
}

/// The call that names an attribute and gives its value: `type t :: atom` in
/// `@type t :: atom`.
fn attribute_call(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let operand = (node.kind() == "unary_operator").then(|| node.child_by_field_name("operand"));
    operand.flatten().filter(|operand| operand.kind() == "call")
}

/// The name of an attribute, without its `@`.
fn attribute_name<'a>(node: tree_sitter::Node<'a>, lines: &[&'a str]) -> Option<&'a str> {
    let target = attribute_call(node)?.child_by_field_name("target")?;
    Some(first_line(target, lines))
}

/// Find the `arguments` child of a `call` node.
/// In tree-sitter-elixir, `arguments` is a node kind, not a named field,
/// so `child_by_field_name("arguments")` doesn't work.
fn arguments(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut cursor = node.walk();
    // Node is Copy (arena index) — the returned node survives cursor drop.

    node.children(&mut cursor).find(|c| c.kind() == "arguments")
}

/// Extract function name from the first argument of a `def`/`defp`/`defmacro` call.
///
/// The first argument can be:
/// - `call` node: `def greet(name)` → target is `greet`
/// - `identifier` node: `def bar, do: :ok` → text is `bar`
/// - `binary_operator` with `when`: `def foo(x) when x > 0` → unwrap left, then recurse
fn name_of_head(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    match node.kind() {
        "call" => node
            .child_by_field_name("target")
            .map(|t| node_text_simple(t, lines, NodeTextMode::Full)),
        "identifier" => Some(node_text_simple(node, lines, NodeTextMode::Full)),
        "binary_operator" => {
            // Guard clause: `foo(x) when x > 0` → left is the function head
            let left = node.child_by_field_name("left")?;
            name_of_head(left, lines)
        }
        _ => None,
    }
}

/// The first argument of the call `node`.
fn first_argument(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    arguments(node)?.named_child(0)
}

/// The name of a module. For `defimpl Printable, for: User` that is the
/// protocol's, so a search for it finds the protocol and each `defimpl`.
fn module_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    first_argument(node).map(|name| first_line(name, lines).to_owned())
}

/// The name a function's head gives it.
fn head_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    first_argument(node).and_then(|head| name_of_head(head, lines))
}

/// Whether function `node` has no body, neither `do ... end` nor `, do: ...`.
fn is_head_alone(node: tree_sitter::Node) -> bool {
    !has_child(node, "do_block") && arguments(node).is_some_and(|a| a.named_child_count() == 1)
}

/// The word of a call that has arguments.
fn keyword(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    arguments(node).map(|_| word(node, lines).to_owned())
}

/// The name `@type` gives a type: `t` of `t :: atom`, `pair` of
/// `pair(a) :: {a, a}`.
fn type_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let arguments = arguments(attribute_call(node)?)?;
    let mut cursor = arguments.walk();
    let name = arguments
        .named_children(&mut cursor)
        .find_map(|argument| match argument.kind() {
            "binary_operator" => {
                let left = argument.child_by_field_name("left")?;
                let target = (left.kind() == "call").then(|| left.child_by_field_name("target"));
                Some(target.flatten().unwrap_or(left))
            }
            "identifier" => Some(argument),
            _ => None,
        });
    name.map(|name| first_line(name, lines).to_owned())
}

/// The name of the function a `@callback` declares.
fn callback_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    head_name(attribute_call(node)?, lines)
}

const ENTRIES: EntryRules = EntryRules {
    doc,
    signature,
    ..EntryRules::COMMON
};

/// An attribute reads whole. A function reads to its body: a `do` block
/// stands after its arguments, and `, do: ...` is the last of them.
fn signature(
    node: tree_sitter::Node,
    kind: OutlineKind,
    _: &[&str],
    lines: &[&str],
) -> Option<String> {
    let last = match (node.kind(), kind) {
        ("unary_operator", _) => node,
        (_, OutlineKind::Function) => {
            let arguments = arguments(node)?;
            let mut cursor = arguments.walk();
            let has_body = arguments.named_children(&mut cursor).any(|part| {
                part.kind() == "keywords" && first_line(part, lines).starts_with("do:")
            });
            if has_body {
                first_argument(node)?
            } else {
                arguments
            }
        }
        _ => return None,
    };
    Some(header(node, last.end_position(), lines))
}

/// The text of the `@doc` or `@typedoc` above a definition, past the
/// attributes that say more of it, such as `@spec` and `@impl`. A `@moduledoc`
/// is one right before it alone.
fn doc(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let nearest = node.prev_sibling()?;
    let mut said = nearest;
    loop {
        match attribute_name(said, lines)? {
            "doc" | "typedoc" => break,
            "moduledoc" if said == nearest => break,
            // An attribute that defines nothing itself.
            name if name != "moduledoc" && word(said, lines).is_empty() => {
                said = said.prev_sibling()?;
            }
            _ => return None,
        }
    }
    let arguments = arguments(attribute_call(said)?)?;
    let mut cursor = arguments.walk();
    let text = arguments
        .named_children(&mut cursor)
        .find(|argument| matches!(argument.kind(), "boolean" | "string" | "sigil"))
        // `@doc false` hides the definition from the docs.
        .filter(|argument| argument.kind() != "boolean")?;
    doc_line(text, lines)
}

/// The first line with text in a doc string or sigil, without its quotes.
fn doc_line(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let (first, last) = (node.start_position().row, node.end_position().row);
    if first == last {
        let text = first_line(node, lines);
        // `~s"text"`
        let text = if text.starts_with('~') {
            text.get(2..)?
        } else {
            text
        };
        let text = text.trim_matches('"').trim();
        return (!text.is_empty()).then(|| text.to_owned());
    }
    lines
        .get(first + 1..last.min(lines.len()))?
        .iter()
        .map(|line| line.trim())
        .find(|line| !line.is_empty() && *line != "\"\"\"")
        .map(str::to_owned)
}

pub(crate) const SPEC: LangSpec = LangSpec {
    display: "Elixir",
    extensions: &["ex", "exs"],
    filenames: &[],
    by_content: None,
    compile_target: false,
    grammar: Some(tree_sitter_elixir::LANGUAGE),
    callee_query: Some(CALLEE_QUERY),
    siblings: None,
    stdlib: StdlibRule::None,
    manifests: &["mix.exs"],
    defines: DEFINES,
    entries: ENTRIES,
    imports: IMPORTS,
    names: NameRule {
        letters: &[],
        marks: &['?', '!'],
    },
    line_comment: "#",
    strip_family: None,
    callee_filter: Some(callee_is_call),
    calls_into: &[],
    call_forms: CallForms::PLAIN,
    tests: TESTS,
    words: OutlineWords::COMMON,
};

const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: DIRECTIVES,
        query: "(call target: (identifier)) @statement",
        max_depth: None,
        read: read_directive,
    },
    is_external: |_| true,
    source_in: directive_module,
    resolver: None,
    module_name: module_by_stem,
    package: None,
    names_type: Some(names_module),
    program_wide: None,
    reexports: None,
    private_names: None,
};

/// Whether `node` is the name of a module, where no `defmodule` or
/// `defprotocol` gives it to one. A `defimpl` adds to modules defined
/// elsewhere.
fn names_module(node: tree_sitter::Node, src: &str) -> bool {
    let defines = |arguments: tree_sitter::Node| {
        let word = arguments
            .parent()
            .and_then(|call| call.child_by_field_name("target"));
        arguments.named_child(0) == Some(node)
            && word.is_some_and(|word| matches!(text(word, src), "defmodule" | "defprotocol"))
    };
    node.kind() == "alias" && !node.parent().is_some_and(defines)
}

/// `alias`, `import`, `use` and `require` name the module in their first
/// argument; `alias A.{B, C}` names `A.B` and `A.C`. Any other call names
/// none. An `alias` binds the module's last name or its `as:`, and an
/// `import` every public function, unless `only:` or `except:` picks some;
/// `require` and `use` bind no name.
fn read_directive(node: tree_sitter::Node, src: &str, out: &mut Vec<Reference>) {
    let Some(target) = node.child_by_field_name("target") else {
        return;
    };
    let directive = text(target, src);
    if target.kind() != "identifier" || !DIRECTIVES.contains(&directive) {
        return;
    }
    let mut cursor = node.walk();
    let Some(arguments) = node.children(&mut cursor).find(|c| c.kind() == "arguments") else {
        return;
    };
    let mut args = arguments.walk();
    let Some(first) = arguments
        .named_children(&mut args)
        .find(|c| !c.kind().ends_with("comment"))
    else {
        return;
    };
    let option = |key: &str| {
        let mut args = arguments.walk();
        let keywords = arguments
            .named_children(&mut args)
            .find(|c| c.kind() == "keywords")?;
        let mut pairs = keywords.walk();
        let pair = keywords.named_children(&mut pairs).find(|pair| {
            pair.child_by_field_name("key")
                .is_some_and(|k| text(k, src).trim_end().trim_end_matches(':') == key)
        })?;
        pair.child_by_field_name("value")
    };
    let bindings = |module: &str| match directive {
        "alias" => vec![option("as").map_or_else(
            || last_name(module, "."),
            |alias| Binding::source(text(alias, src)),
        )],
        "import" if option("only").is_none() && option("except").is_none() => {
            vec![Binding::Glob]
        }
        _ => Vec::new(),
    };
    let group = (first.kind() == "dot")
        .then(|| first.child_by_field_name("right"))
        .flatten()
        .filter(|right| right.kind() == "tuple");
    let modules: Vec<(String, tree_sitter::Node)> =
        if let (Some(tuple), Some(left)) = (group, first.child_by_field_name("left")) {
            let stem = compact(left, src);
            let mut members = tuple.walk();
            tuple
                .named_children(&mut members)
                .filter(|member| !member.kind().ends_with("comment"))
                .map(|member| (join_path(&stem, &compact(member, src), "."), member))
                .collect()
        } else {
            vec![(compact(first, src), first)]
        };
    out.extend(modules.into_iter().map(|(source, at)| {
        let bound = bindings(&source);
        Import::new(node, at, source, bound).into()
    }));
}

/// The module a directive names, without its options.
fn directive_module(statement: &str) -> String {
    DIRECTIVES
        .iter()
        .find_map(|directive| statement.strip_prefix(directive)?.strip_prefix(' '))
        .map_or(statement, |rest| {
            rest.split_once(',')
                .map_or(rest, |(module, _)| module)
                .trim()
        })
        .to_string()
}

#[cfg(test)]
mod tests {
    use crate::lang::import_rules::Binding;
    use crate::test_imports::{assert_binds, whole};
    use crate::types::Lang;

    #[test]
    fn elixir_alias_binds_its_last_name_and_import_everything() {
        let elixir = "alias A.B\nalias A.C, as: D\nalias A.{E, F}\nimport G\n\
                      import H, only: [f: 1]\nrequire I\nuse J\nimport K, except: [f: 1]\n";
        assert_binds(
            elixir,
            Lang::Elixir,
            &[
                ("A.B", vec![whole("B")]),
                ("A.C", vec![whole("D")]),
                ("A.E", vec![whole("E")]),
                ("A.F", vec![whole("F")]),
                ("G", vec![Binding::Glob]),
                ("H", vec![]),
                ("I", vec![]),
                ("J", vec![]),
                ("K", vec![]),
            ],
        );
    }
}
