//! Enclosing-scope annotator: given a `(file, line)`, return the nearest
//! enclosing definition, qualified with its containing type or module.
//! Used by the search formatter to annotate usages with their containing
//! function/class/module, and internally by `callers::find_enclosing_function`
//! when reporting the calling-function context of a call site.

use std::fmt;
use std::path::Path;

use crate::cache::OutlineCache;
use crate::lang::elixir::{extract_elixir_definition_name, is_elixir_definition};
use crate::lang::treesitter::{
    binds_in_function, extract_definition_name, node_text_simple, NodeTextMode, DEFINITION_KINDS,
    TYPE_KINDS,
};
use crate::parsed::Parsed;
use crate::search::callers::Caller;
use crate::types::Lang;

/// Resolved enclosing-definition context for a (file, line). Used by the
/// search formatter to annotate usages with their containing scope.
#[derive(Debug)]
pub struct EnclosingScope {
    /// Normalized kind label (e.g. `"function"`, `"class"`, `"struct"`).
    pub kind: &'static str,
    pub path: SymbolPath,
}

/// A definition's path: the type or module that holds it (see
/// [`definition_owner`]), and its own name. It prints as `Owner.name`, or
/// as the name alone when nothing holds it, and pads like a string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SymbolPath {
    /// The owner as its source writes it: `Engine`, or `MyApp.Accounts`.
    pub owner: Option<String>,
    pub name: String,
}

impl fmt::Display for SymbolPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.owner {
            Some(owner) => f.pad(&format!("{owner}.{}", self.name)),
            None => f.pad(&self.name),
        }
    }
}

/// Walk up the AST from `node` to the nearest definition. Returns the AST
/// node so the caller can read its kind, plus its path and line range.
///
/// A variable declared in a function is not a definition here (see
/// [`binds_in_function`]), so a node in its initializer belongs to the
/// function: `const result = target()` inside `outer` is in `outer`. A
/// JavaScript function value is a definition when it has a name of its own
/// or is bound to one (see [`function_value_name`]); an anonymous callback is
/// part of the function around it.
pub(super) fn walk_to_enclosing_definition<'a>(
    node: tree_sitter::Node<'a>,
    lines: &[&str],
    lang: Lang,
) -> Option<(tree_sitter::Node<'a>, SymbolPath, (u32, u32))> {
    let mut current = Some(node);
    while let Some(n) = current {
        if let Some(name) = definition_name(n, lines, lang) {
            let range = (
                n.start_position().row as u32 + 1,
                n.end_position().row as u32 + 1,
            );
            let path = SymbolPath {
                owner: definition_owner(n, lines, lang),
                name,
            };
            return Some((n, path, range));
        }
        current = n.parent();
    }
    None
}

/// The name `node` defines, if it is a definition a [`SymbolPath`] can
/// name: a definition that is not a local binding, a named or bound
/// JavaScript function value, or an Elixir `def`.
pub(super) fn definition_name(
    node: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
) -> Option<String> {
    if matches!(lang, Lang::JavaScript | Lang::TypeScript | Lang::Tsx)
        && FUNCTION_VALUE_KINDS.contains(&node.kind())
    {
        function_value_name(node, lines)
    } else if DEFINITION_KINDS.contains(&node.kind()) && !binds_in_function(node) {
        extract_definition_name(node, lines)
    } else if lang == Lang::Elixir && is_elixir_definition(node, lines) {
        extract_elixir_definition_name(node, lines)
    } else {
        None
    }
}

/// JavaScript and TypeScript functions written as values.
const FUNCTION_VALUE_KINDS: &[&str] = &[
    "function_expression",
    "function",
    "arrow_function",
    "generator_function",
];

/// The name a function value goes by: its own (`function send() {}`), or
/// the name it is bound to (`const send = () => {}`, `res.send = function
/// () {}`, `{ send() {} }`'s key, a class field). `None` for an anonymous
/// callback.
fn function_value_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let text = |n: tree_sitter::Node| Some(node_text_simple(n, lines, NodeTextMode::Full));
    if let Some(name) = node.child_by_field_name("name") {
        return text(name);
    }
    let parent = node.parent()?;
    let bound = match parent.kind() {
        "variable_declarator" => parent.child_by_field_name("name"),
        "assignment_expression" => parent.child_by_field_name("left").and_then(|left| {
            if left.kind() == "member_expression" {
                left.child_by_field_name("property")
            } else {
                Some(left)
            }
        }),
        "pair" => parent.child_by_field_name("key"),
        "public_field_definition" | "field_definition" => parent
            .child_by_field_name("name")
            .or_else(|| parent.child_by_field_name("property")),
        _ => None,
    }?;
    matches!(
        bound.kind(),
        "identifier" | "property_identifier" | "private_property_identifier"
    )
    .then(|| text(bound))
    .flatten()
}

/// The name of the type or module that owns definition `node`, if any: the
/// nearest enclosing class, struct, trait, interface, module or Rust `impl`
/// (by its type), a Go method's receiver type, or the class a C++ member
/// defined outside it names (`int B::run()`). Elixir's `defmodule` is a
/// `call`, so it is checked apart. This is the owner a qualified name such as
/// `B::run` or `Context.reset` names.
#[must_use]
pub fn definition_owner(node: tree_sitter::Node, lines: &[&str], lang: Lang) -> Option<String> {
    if let Some(owner) = receiver_type(node, lines).or_else(|| declarator_scope(node, lines)) {
        return Some(owner);
    }
    let mut parent = node.parent();
    while let Some(p) = parent {
        if TYPE_KINDS.contains(&p.kind()) {
            let name = if p.kind() == "impl_item" {
                p.child_by_field_name("type")
                    .and_then(|t| base_type_name(t, lines))
            } else {
                extract_definition_name(p, lines)
            };
            if name.is_some() {
                return name;
            }
        }
        if lang == Lang::Elixir && is_elixir_definition(p, lines) {
            if let Some(name) = extract_elixir_definition_name(p, lines) {
                return Some(name);
            }
        }
        parent = p.parent();
    }
    None
}

/// Split a qualified name into its owner and its bare name, at the last `::`
/// or `.`: `B::run` and `B.run` give `(Some("B"), "run")`, and
/// `crate::m::B::run` gives `(Some("B"), "run")` too, since the owner is the
/// type that holds the name. A name without a qualifier, or with an empty
/// segment on either side of the last separator, is returned whole with no
/// owner.
#[must_use]
pub fn split_qualified(name: &str) -> (Option<&str>, &str) {
    let Some(cut) = name.rfind(['.', ':']) else {
        return (None, name);
    };
    let bare = &name[cut + 1..];
    let head = if name[..=cut].ends_with("::") {
        &name[..cut - 1]
    } else if name[..=cut].ends_with('.') {
        &name[..cut]
    } else {
        return (None, name);
    };
    let owner = head.rsplit(['.', ':']).next().unwrap_or(head);
    if is_word(owner) && is_member_name(bare) && !head.ends_with(':') {
        (Some(owner), bare)
    } else {
        (None, name)
    }
}

/// An identifier: letters, digits, `_` and `$`.
fn is_word(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_word_char)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// A name a member can have: an identifier, optionally led by `#` (a JS
/// private member) or `~` (a C++ destructor), and optionally ending in `?`,
/// `!` or `=` (Ruby's `valid?`, `save!` and `name=`).
fn is_member_name(s: &str) -> bool {
    let s = s.strip_prefix(['#', '~']).unwrap_or(s);
    let s = s.strip_suffix(['?', '!', '=']).unwrap_or(s);
    is_word(s)
}

/// Qualifiers that name the type or instance a call is written in, not a
/// type by its name: `Self::new`, `self.run`, `this.handle`, `cls.build`.
const SELF_QUALIFIERS: &[&str] = &["Self", "self", "this", "cls"];

/// The segments of a qualified name, at every `::` and `.`:
/// `crate::m::A::run` gives `crate`, `m`, `A`, `run`. A name
/// [`split_qualified`] does not split is one segment.
fn segments(name: &str) -> Vec<&str> {
    if split_qualified(name).0.is_none() {
        return vec![name];
    }
    name.split("::").flat_map(|s| s.split('.')).collect()
}

/// Whether `query` names the definition called `defined` that `owner`
/// holds (`None` when no type or module holds it). The qualified path of
/// the definition is its owner's segments, then its own: `MyApp.Accounts`
/// holding `get_user` is `MyApp`, `Accounts`, `get_user`, and an Elixir
/// `defmodule MyApp.Accounts` is `MyApp`, `Accounts`. The query names it
/// when the two agree on every segment they both have, counted from the
/// end, so `Accounts.get_user` and `crate::m::A::run` name `A`'s `run`.
/// A bare query takes any owner. A qualified query needs an owner to
/// compare. A qualifier from [`SELF_QUALIFIERS`] stands for whatever type
/// holds the name, so it matches any owner, and never a definition with
/// none.
#[must_use]
pub fn names_definition(query: &str, defined: &str, owner: Option<&str>) -> bool {
    let wanted = segments(query);
    let mut path: Vec<&str> = owner.map(segments).unwrap_or_default();
    path.extend(segments(defined));
    if wanted.len() == 2 && SELF_QUALIFIERS.contains(&wanted[0]) {
        return owner.is_some() && path.last() == wanted.last();
    }
    let shared = wanted.len().min(path.len());
    (wanted.len() == 1 || shared >= 2)
        && wanted[wanted.len() - shared..] == path[path.len() - shared..]
}

/// The separators a member call is written with, each before any it ends
/// with: `::`, `.`, `->`, and the null-safe `?->`, `?.` and `&.`.
const MEMBER_SEPARATORS: &[&str] = &["?->", "->", "::", "?.", "&.", "."];

/// The last name a call of `callee` is written through: `Engine` in
/// `Engine::run()` and `crate::Engine::run()`, `e` in `e.run()`, `$e` in
/// `$e->run()`, `self` in `self.run()`. `None` for a bare call (`run()`)
/// and for one through an expression (`make().run()`, `a[0].run()`).
pub(super) fn call_qualifier(callee: tree_sitter::Node, content: &str) -> Option<String> {
    let last = receiver(callee, content)?
        .rsplit(|c| !is_word_char(c))
        .next()?;
    (!last.is_empty()).then(|| last.to_string())
}

/// The first name a call of `callee` is written with: `json` in
/// `json.API.Marshal()`, `Engine` in `Engine::run()`, and the called name
/// itself in a bare call (`run()`). `None` when an expression starts the
/// call (`make().run()`, `a[0].run()`).
pub(super) fn call_head(callee: tree_sitter::Node, content: &str) -> Option<String> {
    let receiver = receiver(callee, content)?;
    let written = match receiver {
        "" => callee.utf8_text(content.as_bytes()).ok()?,
        _ => receiver,
    };
    // Names and the separators between them, and nothing else.
    let names_alone = written
        .chars()
        .all(|c| is_word_char(c) || c.is_whitespace() || ".:->?&".contains(c));
    let head = written.split(|c| !is_word_char(c)).next()?;
    (names_alone && !head.is_empty()).then(|| head.to_string())
}

/// What a call of `callee` is written through, up to its last separator:
/// `crate::Engine` in `crate::Engine::run()`, `make().x` in
/// `make().x.run()`. Empty for a bare call; `None` when no separator comes
/// before the called name.
///
/// In every grammar tilth parses, the node that holds the called name
/// starts with what the call is written through and a separator. Where it
/// starts at the separator (Swift's `navigation_suffix`), the node above
/// it holds the rest. A Rust macro's token tree holds every token before
/// the call, so there [`token_receiver`] reads them.
fn receiver<'a>(callee: tree_sitter::Node, content: &'a str) -> Option<&'a str> {
    let mut holder = callee.parent()?;
    loop {
        let before = content
            .get(holder.start_byte()..callee.start_byte())?
            .trim_end();
        if before.is_empty() {
            return Some(before);
        }
        if holder.kind() == "token_tree" {
            return Some(token_receiver(before));
        }
        let rest = MEMBER_SEPARATORS
            .iter()
            .find_map(|sep| before.strip_suffix(sep))?
            .trim_end();
        if !rest.is_empty() {
            return Some(rest);
        }
        holder = holder.parent()?;
    }
}

/// What a call among a macro's `tokens`, the text before it in its token
/// tree, is written through: nothing when no separator comes before it, the
/// path that ends at the separator, or every token up to the separator when
/// an expression ends there (`make().run()`), as [`receiver`] gives it.
fn token_receiver(tokens: &str) -> &str {
    let Some(rest) = MEMBER_SEPARATORS
        .iter()
        .find_map(|sep| tokens.strip_suffix(sep))
    else {
        return "";
    };
    let lead = rest.trim_end_matches(|c| is_word_char(c) || c == ':' || c == '.');
    let path = &rest[lead.len()..];
    let after_expression = lead.ends_with([')', ']', '}', '?', '"', '\'']);
    if path.starts_with(is_word_char) && !after_expression {
        path
    } else {
        rest
    }
}

/// The owner a call's own syntax names for the definition it calls: its
/// `qualifier` (see [`call_qualifier`]), or, when that is `self`, `Self`,
/// `this` or `cls`, the last segment of the owner of its `caller`.
#[must_use]
pub fn named_owner<'a>(qualifier: Option<&'a str>, caller: &'a Caller) -> Option<&'a str> {
    let qualifier = qualifier?;
    if !SELF_QUALIFIERS.contains(&qualifier) {
        return Some(qualifier);
    }
    match caller {
        Caller::Definition(path) => path.owner.as_deref().map(|owner| split_qualified(owner).1),
        Caller::TopLevel => None,
    }
}

/// Whether a call found by the name of `owner`'s definition may call
/// another definition of that name: its syntax does not name `owner`
/// (`named`, see [`named_owner`]). `e.run()` and `Other::run()` may;
/// `Engine::run()` and, inside `Engine`'s methods, `self.run()` call
/// `Engine`'s. The owner is compared by its last segment (`Order` for
/// `Shop.Order`), the one a call names. With no owner (`None`) there is
/// nothing to compare, so this is false; [`Holder::Module`] judges a
/// top-level definition by its module instead.
#[must_use]
pub fn matched_by_name(owner: Option<&str>, named: Option<&str>) -> bool {
    owner.is_some_and(|owner| named != Some(split_qualified(owner).1))
}

/// What a call's syntax must name to be sure of calling a definition: the
/// owner of a member, or the module of a top-level definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    /// The type or module that holds a member, as a caller label names it
    /// (see [`definition_owner`]): `Engine` for a method in `impl Engine`.
    Owner(String),
    /// The names a top-level definition's module goes by (see
    /// [`module_names`]): `m` for `func New()` in `m.go` or `package m`.
    Module(Vec<String>),
}

impl Holder {
    /// Whether a call found by the definition's name may call another
    /// definition of that name, given the owner its syntax names (`named`,
    /// see [`named_owner`]). A member is judged by [`matched_by_name`]. A
    /// top-level definition is called by its bare name or through its
    /// module; a call through anything else (`errors.New()`, `o.New()`)
    /// names another definition, or this one by an alias syntax cannot see.
    #[must_use]
    pub fn matched_by_name(&self, named: Option<&str>) -> bool {
        match self {
            Self::Owner(owner) => matched_by_name(Some(owner), named),
            Self::Module(names) => named.is_some_and(|named| !names.iter().any(|m| m == named)),
        }
    }
}

/// The definition named `name` around `line` of a file parsed as `tree`:
/// the first node to start on the line, in source order, whose enclosing
/// definition has that name. That finds `run` in a one-line
/// `impl Engine { fn run() {} }` as well as a method under its decorator.
fn definition_at<'t>(
    root: tree_sitter::Node<'t>,
    lines: &[&str],
    lang: Lang,
    line: u32,
    name: &str,
) -> Option<tree_sitter::Node<'t>> {
    let row = line.checked_sub(1)? as usize;
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.start_position().row == row {
            if let Some((def, _, _)) = walk_to_enclosing_definition(node, lines, lang) {
                if definition_name(def, lines, lang).as_deref() == Some(name) {
                    return Some(def);
                }
            }
        }
        // Enter a node that reaches the line; otherwise move past it.
        let reaches = node.start_position().row <= row && row <= node.end_position().row;
        if reaches && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

/// The owner of the definition named `name` around `line` of `parsed`, as
/// a caller label names it (see [`definition_owner`]): `Engine` for a
/// method in `impl Engine`. `None` when no type or module holds it, or no
/// definition of that name is there.
#[must_use]
pub fn definition_owner_at(parsed: &Parsed, line: u32, name: &str) -> Option<String> {
    let lang = parsed.lang();
    let lines: Vec<&str> = parsed.text().lines().collect();
    let def = definition_at(parsed.root(), &lines, lang, line, name)?;
    definition_owner(def, &lines, lang)
}

/// The [`Holder`] of the definition named `name` around `line` of
/// `parsed`, the text of `path`: its owner, or else its module. `None`
/// when no definition of that name is there.
#[must_use]
pub fn definition_holder_at(parsed: &Parsed, path: &Path, line: u32, name: &str) -> Option<Holder> {
    let lang = parsed.lang();
    let lines: Vec<&str> = parsed.text().lines().collect();
    let def = definition_at(parsed.root(), &lines, lang, line, name)?;
    Some(definition_owner(def, &lines, lang).map_or_else(
        || Holder::Module(module_names(path, parsed.root(), &lines)),
        Holder::Owner,
    ))
}

/// The names a qualifier gives the module a top-level definition in `path`
/// belongs to: the file's stem (`symbol` for `symbol.rs`, `gin` for
/// `gin.go`), its directory (`utils` for `utils/mod.rs` or
/// `utils/__init__.py`), and a Go file's package (`gin` in `package gin`).
/// `gin.New`, `crate::search::symbol::search` and `os.path.join` name a
/// function by its module, which is not an owner a definition carries.
#[must_use]
pub fn module_names(path: &Path, root: tree_sitter::Node, lines: &[&str]) -> Vec<String> {
    let file = path.file_stem();
    let dir = path.parent().and_then(Path::file_name);
    let mut names: Vec<String> = [file, dir]
        .into_iter()
        .flatten()
        .filter_map(|s| s.to_str().map(str::to_string))
        .collect();
    let mut cursor = root.walk();
    let package = root
        .named_children(&mut cursor)
        .find(|c| c.kind() == "package_clause");
    if let Some(clause) = package {
        let mut cursor = clause.walk();
        names.extend(
            clause
                .named_children(&mut cursor)
                .map(|n| node_text_simple(n, lines, NodeTextMode::Full)),
        );
    }
    names
}

/// Whether `qualifier` names the module a top-level definition in `path`
/// belongs to (see [`module_names`]).
#[must_use]
pub fn names_module(qualifier: &str, path: &Path, root: tree_sitter::Node, lines: &[&str]) -> bool {
    module_names(path, root, lines)
        .iter()
        .any(|m| m == qualifier)
}

/// A Go method's receiver type: `Context` in `func (c *Context) reset()`.
fn receiver_type(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    if node.kind() != "method_declaration" {
        return None;
    }
    let receiver = node.child_by_field_name("receiver")?;
    let mut cursor = receiver.walk();
    let param = receiver
        .named_children(&mut cursor)
        .find(|c| c.kind() == "parameter_declaration")?;
    base_type_name(param.child_by_field_name("type")?, lines)
}

/// The class a C or C++ function definition names in its declarator, as
/// `B` in `int B::run()` or `int ns::B::run()`.
fn declarator_scope(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    if node.kind() != "function_definition" {
        return None;
    }
    let mut declarator = node.child_by_field_name("declarator");
    while let Some(d) = declarator {
        if d.kind() == "qualified_identifier" {
            let mut qualified = d;
            while let Some(inner) = qualified
                .child_by_field_name("name")
                .filter(|n| n.kind() == "qualified_identifier")
            {
                qualified = inner;
            }
            return base_type_name(qualified.child_by_field_name("scope")?, lines);
        }
        if !d.kind().ends_with("declarator") {
            return None;
        }
        // A reference declarator (`const T& B::name()`) holds its inner
        // declarator as an unnamed child, not in a `declarator` field.
        declarator = d.child_by_field_name("declarator").or_else(|| {
            let mut cursor = d.walk();
            let inner = d
                .named_children(&mut cursor)
                .find(|c| c.kind().ends_with("declarator") || c.kind() == "qualified_identifier");
            inner
        });
    }
    None
}

/// The bare name of a type node: `Wrap` for `Wrap<T>`, `Foo` for
/// `crate::a::Foo`, `*Foo` or `&Foo`.
fn base_type_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    match node.kind() {
        "type_identifier" | "identifier" | "namespace_identifier" | "constant" => {
            Some(node_text_simple(node, lines, NodeTextMode::Full))
        }
        "generic_type" | "reference_type" => base_type_name(
            node.child_by_field_name("type")
                .or_else(|| node.child_by_field_name("name"))
                .or_else(|| node.named_child(0))?,
            lines,
        ),
        "scoped_type_identifier" | "qualified_type" | "template_type" | "scoped_identifier" => {
            base_type_name(node.child_by_field_name("name")?, lines)
        }
        "pointer_type" => {
            let mut cursor = node.walk();
            let pointee = node.named_children(&mut cursor).last()?;
            base_type_name(pointee, lines)
        }
        _ => None,
    }
}

/// Find the nearest enclosing definition for `(path, line)` by re-parsing
/// the file with tree-sitter (cached on `OutlineCache`). AST-correct across
/// every language tilth supports — replaces parsing the rendered outline
/// string back into structured data.
///
/// Returns `None` if the file isn't a code file, the parse fails, or `line`
/// sits at the top level outside any definition.
#[must_use]
pub fn enclosing_definition_at(
    path: &Path,
    line: u32,
    cache: &OutlineCache,
) -> Option<EnclosingScope> {
    if line == 0 {
        return None;
    }
    let parsed = cache.parsed(path)?;
    let lines: Vec<&str> = parsed.text().lines().collect();
    let row = (line - 1) as usize;
    if row >= lines.len() {
        return None;
    }

    let point = tree_sitter::Point { row, column: 0 };
    let target = parsed.root().descendant_for_point_range(point, point)?;

    let (def_node, path, _range) = walk_to_enclosing_definition(target, &lines, parsed.lang())?;
    Some(EnclosingScope {
        kind: kind_label(def_node, &lines, parsed.lang()),
        path,
    })
}

/// Map a tree-sitter definition node to a short user-facing label. Every kind
/// we handle is enumerated here, so adding a new language grammar is "add the
/// node kind to this match" with no string heuristics elsewhere.
fn kind_label(node: tree_sitter::Node, lines: &[&str], lang: Lang) -> &'static str {
    match node.kind() {
        "function_declaration"
        | "function_definition"
        | "function_item"
        | "generator_function_declaration"
        | "method_definition"
        | "method_declaration"
        | "method"
        | "singleton_method"
        | "function_signature_item"
        | "method_signature"
        | "abstract_method_signature"
        | "function_signature"
        | "protocol_function_declaration"
        | "decorated_definition"
        | "function_expression"
        | "function"
        | "arrow_function"
        | "generator_function" => "function",
        "class_declaration"
        | "class_definition"
        | "abstract_class_declaration"
        | "class"
        | "record_declaration"
        | "annotation_type_declaration" => "class",
        "struct_item" | "struct_declaration" | "union_item" => "struct",
        "interface_declaration" => "interface",
        "trait_declaration" | "trait_item" | "trait_definition" => "trait",
        "protocol_declaration" => "protocol",
        "type_alias_declaration" | "type_item" | "type_declaration" => "type",
        "enum_item" | "enum_declaration" => "enum",
        "lexical_declaration" | "variable_declaration" | "var_definition" => "variable",
        "const_item" | "const_declaration" | "val_definition" => "const",
        "static_item" => "static",
        "property_declaration" => "property",
        "mod_item"
        | "namespace_definition"
        | "namespace_declaration"
        | "file_scoped_namespace_declaration"
        | "internal_module"
        | "module" => "module",
        "macro_definition" => "macro",
        "object_declaration" | "object_definition" => "object",
        "impl_item" => "impl",
        "export_statement" => "export",
        "call" if lang == Lang::Elixir => elixir_kind_label(node, lines),
        _ => "definition",
    }
}

/// Elixir definitions are all `call` nodes; the keyword (`def`, `defmodule`,
/// …) lives in the call's `target` field. Map it to the same vocabulary
/// `kind_label` produces for other languages.
fn elixir_kind_label(node: tree_sitter::Node, lines: &[&str]) -> &'static str {
    let Some(target) = node.child_by_field_name("target") else {
        return "definition";
    };
    match node_text_simple(target, lines, NodeTextMode::Full).as_str() {
        "defmodule" => "module",
        "defprotocol" => "protocol",
        "defimpl" => "impl",
        "def" | "defp" | "defmacro" | "defmacrop" | "defguard" | "defguardp" | "defdelegate" => {
            "function"
        }
        "defstruct" | "defexception" => "struct",
        _ => "definition",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsed::parse;
    use std::fs;
    use std::path::PathBuf;

    fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, content).unwrap();
        p
    }

    fn path(owner: Option<&str>, name: &str) -> SymbolPath {
        SymbolPath {
            owner: owner.map(str::to_string),
            name: name.to_string(),
        }
    }

    #[test]
    fn a_qualified_query_names_the_definition_its_owner_path_ends_with() {
        // (query, defined, owner, named)
        let cases: &[(&str, &str, Option<&str>, bool)] = &[
            ("run", "run", None, true),
            ("run", "run", Some("A"), true),
            ("B::run", "run", Some("B"), true),
            ("B.run", "run", Some("B"), true),
            ("B::run", "run", Some("A"), false),
            ("B::run", "run", None, false),
            ("crate::m::A::run", "run", Some("A"), true),
            ("crate::m::A::run", "run", Some("B"), false),
            (
                "Accounts.get_user",
                "get_user",
                Some("MyApp.Accounts"),
                true,
            ),
            (
                "Shop.Accounts.get_user",
                "get_user",
                Some("MyApp.Accounts"),
                false,
            ),
            ("MyApp.Accounts", "MyApp.Accounts", None, true),
            ("Self::new", "new", Some("Runner"), true),
            ("self.run", "run", Some("Runner"), true),
            ("this.handle", "handle", Some("S"), true),
            ("Self::new", "new", None, false),
        ];
        for &(query, defined, owner, named) in cases {
            assert_eq!(
                names_definition(query, defined, owner),
                named,
                "{query} naming {defined} held by {owner:?}"
            );
        }
    }

    #[test]
    fn split_qualified_takes_the_last_segment_and_its_owner() {
        for (name, owner, bare) in [
            ("Type::method", Some("Type"), "method"),
            ("Type.method", Some("Type"), "method"),
            ("a::b::method", Some("b"), "method"),
            ("a.b::method", Some("b"), "method"),
            ("a::b.method", Some("b"), "method"),
            ("café::méthode", Some("café"), "méthode"),
            ("类型.方法", Some("类型"), "方法"),
            ("method", None, "method"),
            ("メソッド", None, "メソッド"),
            ("Type::", None, "Type::"),
            ("Type.", None, "Type."),
            ("::method", None, "::method"),
            ("a:b", None, "a:b"),
            ("a:::b", None, "a:::b"),
            ("a..b", None, "a..b"),
        ] {
            assert_eq!(split_qualified(name), (owner, bare), "{name}");
        }
    }

    #[test]
    fn enclosing_at_rust_top_level_function() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), "a.rs", "fn foo() {\n    let x = 1;\n}\n");
        let cache = OutlineCache::new();
        let scope = enclosing_definition_at(&p, 2, &cache).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(None, "foo"));
    }

    #[test]
    fn enclosing_at_rust_method_inside_mod() {
        // mod_item has a name field; impl_item does not, so the qualifier path
        // exercised here is mod-name → method-name.
        let tmp = tempfile::tempdir().unwrap();
        let p = write(
            tmp.path(),
            "a.rs",
            "mod outer {\n    fn helper() {\n        let x = 1;\n    }\n}\n",
        );
        let cache = OutlineCache::new();
        let scope = enclosing_definition_at(&p, 3, &cache).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("outer"), "helper"));
    }

    #[test]
    fn enclosing_at_typescript_method_qualifies_with_class() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(
            tmp.path(),
            "a.ts",
            "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n",
        );
        let cache = OutlineCache::new();
        let scope = enclosing_definition_at(&p, 3, &cache).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("Foo"), "bar"));
    }

    #[test]
    fn enclosing_at_python_method_qualifies_with_class() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(
            tmp.path(),
            "a.py",
            "class Foo:\n    def bar(self):\n        x = 1\n",
        );
        let cache = OutlineCache::new();
        let scope = enclosing_definition_at(&p, 3, &cache).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("Foo"), "bar"));
    }

    #[test]
    fn enclosing_at_elixir_def_qualifies_with_module() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(
            tmp.path(),
            "a.ex",
            "defmodule Foo do\n  def bar do\n    :ok\n  end\nend\n",
        );
        let cache = OutlineCache::new();
        let scope = enclosing_definition_at(&p, 3, &cache).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("Foo"), "bar"));
    }

    #[test]
    fn enclosing_at_elixir_defmodule_kind_is_module() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(
            tmp.path(),
            "a.ex",
            "defmodule Foo do\n  @moduledoc \"hi\"\nend\n",
        );
        let cache = OutlineCache::new();
        let scope = enclosing_definition_at(&p, 2, &cache).unwrap();
        assert_eq!(scope.kind, "module");
        assert_eq!(scope.path, path(None, "Foo"));
    }

    #[test]
    fn enclosing_at_top_level_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), "a.rs", "// just a comment\nfn foo() {}\n");
        let cache = OutlineCache::new();
        assert!(enclosing_definition_at(&p, 1, &cache).is_none());
    }

    #[test]
    fn enclosing_at_zero_line_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), "a.rs", "fn foo() {}\n");
        let cache = OutlineCache::new();
        assert!(enclosing_definition_at(&p, 0, &cache).is_none());
    }

    #[test]
    fn enclosing_at_non_code_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), "a.md", "# heading\n\nsome text\n");
        let cache = OutlineCache::new();
        assert!(enclosing_definition_at(&p, 3, &cache).is_none());
    }

    #[test]
    fn enclosing_at_caches_parse_across_calls() {
        // Two calls into the same file should reuse the cached parse —
        // observable indirectly by mutating the file between calls without
        // touching mtime: the first parse wins, the second sees stale data
        // because the mtime didn't change. (Test only asserts the cache hit
        // path returns the first-parse result.)
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), "a.rs", "fn foo() { let x = 1; }\n");
        let cache = OutlineCache::new();
        let a = enclosing_definition_at(&p, 1, &cache).unwrap();
        let b = enclosing_definition_at(&p, 1, &cache).unwrap();
        assert_eq!(a.path, b.path);
        assert_eq!(a.kind, b.kind);
    }

    #[test]
    fn enclosing_at_kind_labels_for_common_definition_kinds() {
        // One case per kind_label match arm beyond `function`/`module`,
        // so a regression that miscategorizes (e.g.) a Rust `struct` as
        // `definition` would surface here.
        let cases: &[(&str, &str, u32, &str, &str)] = &[
            ("a.rs", "struct Foo { x: u32 }\n", 1, "struct", "Foo"),
            ("b.rs", "enum Color { Red, Blue }\n", 1, "enum", "Color"),
            (
                "c.rs",
                "trait Greeter { fn hi(&self); }\n",
                1,
                "trait",
                "Greeter",
            ),
            (
                "d.ts",
                "interface Shape { area(): number; }\n",
                1,
                "interface",
                "Shape",
            ),
            ("e.ts", "class Widget { x = 1; }\n", 1, "class", "Widget"),
        ];
        let cache = OutlineCache::new();
        for (filename, content, line, kind, name) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let p = write(tmp.path(), filename, content);
            let scope = enclosing_definition_at(&p, *line, &cache)
                .unwrap_or_else(|| panic!("no scope returned for {filename}"));
            assert_eq!(scope.kind, *kind, "kind mismatch for {filename}");
            assert_eq!(scope.path, path(None, name), "name mismatch for {filename}");
        }
    }

    #[test]
    fn enclosing_at_rust_impl_block_qualifies_with_its_type() {
        // tree-sitter-rust's `impl_item` names its type in a `type` field, not
        // a `name`. A method inside `impl Foo {...}` is still `Foo.bar`, the
        // way a TypeScript method is `Class.method`, so a label can be passed
        // back to grok as a qualified name.
        let tmp = tempfile::tempdir().unwrap();
        let p = write(
            tmp.path(),
            "a.rs",
            "struct Foo;\nimpl Foo {\n    fn bar(&self) {\n        let x = 1;\n    }\n}\n",
        );
        let cache = OutlineCache::new();
        let scope = enclosing_definition_at(&p, 4, &cache).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("Foo"), "bar"));
    }

    #[test]
    fn enclosing_at_c_function_is_its_bare_name() {
        // Line 12 sits in the body of `int add(int a, int b)`.
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), "a.c", crate::lang::c::C_DEFINITIONS_FIXTURE);
        let cache = OutlineCache::new();
        let scope = enclosing_definition_at(&p, 12, &cache).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(None, "add"));
    }

    #[test]
    fn enclosing_at_cpp_method_qualifies_with_class() {
        // A method body inside a class, and inside a struct in a namespace,
        // is qualified with its type, the same way a TypeScript method is.
        let tmp = tempfile::tempdir().unwrap();
        let p = write(
            tmp.path(),
            "a.cpp",
            "class Shape {\n  int area() {\n    return 0;\n  }\n};\nnamespace geo {\nstruct Box {\n  int volume() {\n    return 1;\n  }\n};\n}\n",
        );
        let cache = OutlineCache::new();
        for (line, owner, name) in [(3, "Shape", "area"), (9, "Box", "volume")] {
            let scope = enclosing_definition_at(&p, line, &cache).unwrap();
            assert_eq!(scope.kind, "function", "line {line}");
            assert_eq!(scope.path, path(Some(owner), name), "line {line}");
        }
    }

    #[test]
    fn a_cpp_member_returning_a_reference_names_its_class() {
        // `const std::string& B::name()` wraps the qualified name in a
        // reference declarator, as `int* B::ptr()` wraps it in a pointer one.
        let tmp = tempfile::tempdir().unwrap();
        let p = write(
            tmp.path(),
            "b.cpp",
            "const std::string& B::name() {\n  return s;\n}\nint* B::ptr() {\n  return 0;\n}\n",
        );
        let cache = OutlineCache::new();
        for (line, name) in [(2, "name"), (5, "ptr")] {
            let scope = enclosing_definition_at(&p, line, &cache).unwrap();
            assert_eq!(scope.path, path(Some("B"), name), "line {line}");
        }
    }

    #[test]
    fn split_qualified_splits_member_names_with_marks() {
        // Ruby's `?`, `!` and `=` methods, a JS private member and a C++
        // destructor are member names a label can carry.
        for (name, owner, bare) in [
            ("User.save!", Some("User"), "save!"),
            ("Cart.valid?", Some("Cart"), "valid?"),
            ("User.name=", Some("User"), "name="),
            ("Counter.#count", Some("Counter"), "#count"),
            ("Shape::~Shape", Some("Shape"), "~Shape"),
            ("User.!", None, "User.!"),
            ("User.#", None, "User.#"),
        ] {
            assert_eq!(split_qualified(name), (owner, bare), "{name}");
        }
    }

    /// A call may be of another owner's definition unless its syntax names
    /// the owner, compared by the owner's last segment. A definition no
    /// owner holds has nothing to compare.
    #[test]
    fn a_call_is_matched_by_name_unless_it_names_the_owner() {
        for (owner, named, by_name) in [
            (Some("Engine"), Some("Engine"), false),
            (Some("Shop.Order"), Some("Order"), false),
            (Some("Engine"), Some("e"), true),
            (Some("Engine"), Some("Other"), true),
            (Some("Engine"), None, true),
            (None, Some("e"), false),
            (None, None, false),
        ] {
            assert_eq!(
                matched_by_name(owner, named),
                by_name,
                "{owner:?} {named:?}"
            );
        }
    }

    /// The owner of a definition is the one its callers' labels name, found
    /// from the line the definition starts on, however it is indented.
    #[test]
    fn definition_owner_at_names_the_owner_a_label_names() {
        for (source, lang, line, name, owner) in [
            (
                "struct E;\nimpl E {\n    pub fn run(&self) {}\n}\nfn run() {}\n",
                Lang::Rust,
                3,
                "run",
                Some("E"),
            ),
            (
                "struct E;\nimpl E {\n    pub fn run(&self) {}\n}\nfn run() {}\n",
                Lang::Rust,
                5,
                "run",
                None,
            ),
            (
                "class Cache:\n    @cached\n    def get(self, key):\n        return key\n",
                Lang::Python,
                3,
                "get",
                Some("Cache"),
            ),
            (
                "package m\n\nfunc (e *Engine) Run() {}\n",
                Lang::Go,
                3,
                "Run",
                Some("Engine"),
            ),
            (
                "defmodule Shop.Order do\n  def show(id), do: id\nend\n",
                Lang::Elixir,
                2,
                "show",
                Some("Shop.Order"),
            ),
            (
                "struct E;\nimpl E {\n    pub fn run(&self) {}\n}\n",
                Lang::Rust,
                3,
                "walk",
                None,
            ),
            (
                "pub struct E;\nimpl E { pub fn run(&self) -> u32 { 1 } }\n",
                Lang::Rust,
                2,
                "run",
                Some("E"),
            ),
        ] {
            assert_eq!(
                definition_owner_at(&parse(source, lang), line, name).as_deref(),
                owner,
                "{name} at {line}"
            );
        }
    }

    /// A member is called for certain through its owner, a top-level
    /// definition by its bare name or through its module. Any other
    /// qualifier may name another definition of the name.
    #[test]
    fn a_call_is_matched_by_name_unless_it_names_the_holder() {
        let owner = Holder::Owner("Shop.Order".to_string());
        let module = Holder::Module(vec!["core".to_string(), "lib".to_string(), "m".to_string()]);
        for (holder, named, by_name) in [
            (&owner, Some("Order"), false),
            (&owner, Some("o"), true),
            (&owner, None, true),
            (&module, None, false),
            (&module, Some("m"), false),
            (&module, Some("lib"), false),
            (&module, Some("errors"), true),
            (&module, Some("o"), true),
        ] {
            assert_eq!(
                holder.matched_by_name(named),
                by_name,
                "{holder:?} {named:?}"
            );
        }
    }

    /// A member's holder is its owner. A top-level definition's is its
    /// module: the file's stem, its directory, and a Go package clause.
    #[test]
    fn definition_holder_at_names_the_owner_or_else_the_module() {
        let owner = |o: &str| Some(Holder::Owner(o.to_string()));
        let module = |names: &[&str]| {
            Some(Holder::Module(
                names.iter().map(|n| (*n).to_string()).collect(),
            ))
        };
        for (path, source, lang, line, name, holder) in [
            (
                "src/lib.rs",
                "pub struct E;\nimpl E { pub fn run(&self) -> u32 { 1 } }\n",
                Lang::Rust,
                2,
                "run",
                owner("E"),
            ),
            (
                "src/util.rs",
                "pub fn helper() -> u32 { 1 }\n",
                Lang::Rust,
                1,
                "helper",
                module(&["util", "src"]),
            ),
            (
                "lib/core.go",
                "package m\n\nfunc New() int { return 1 }\n",
                Lang::Go,
                3,
                "New",
                module(&["core", "lib", "m"]),
            ),
            (
                "pkg/cache.py",
                "def lookup(key):\n    return key\n",
                Lang::Python,
                1,
                "lookup",
                module(&["cache", "pkg"]),
            ),
            (
                "src/util.rs",
                "pub fn helper() -> u32 { 1 }\n",
                Lang::Rust,
                1,
                "walk",
                None,
            ),
        ] {
            assert_eq!(
                definition_holder_at(&parse(source, lang), Path::new(path), line, name),
                holder,
                "{name} in {path}"
            );
        }
    }
}
