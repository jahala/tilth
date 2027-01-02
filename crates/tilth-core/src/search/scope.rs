//! Enclosing-scope annotator: given a `(file, line)`, return the nearest
//! enclosing definition, qualified with its containing type or module.
//! Used by the search formatter to annotate usages with their containing
//! function/class/module, and internally by `callers::call_sites_at`
//! when reporting the calling-function context of a call site.

use std::fmt;
use std::path::Path;

use crate::lang::definitions::{Definition, Reader, Thing};
use crate::lang::spec::{LangSpec, ModuleAround, OwnObject};
use crate::lang::table::spec;
use crate::lang::treesitter::{
    DECORATOR_KINDS, NodeTextMode, PASS_THROUGH_KINDS, WRAPPER_KINDS, first_line, node_text_simple,
};
use crate::lines::line_of;
use crate::parsed::Parsed;
use crate::types::Lang;

/// Resolved enclosing-definition context for a (file, line). Used by the
/// search formatter to annotate usages with their containing scope.
#[derive(Debug, PartialEq, Eq)]
pub struct EnclosingScope {
    /// The first line of the definition, which tells it from another of its
    /// path: an overload, or a second `impl` of a type.
    pub line: u32,
    /// Normalized kind label (e.g. `"function"`, `"class"`, `"struct"`).
    pub kind: &'static str,
    /// The definition's owner and name.
    pub path: SymbolPath,
}

/// A definition's path: the type or module that holds it (see
/// [`definition_owner`]), and its own name. It prints as `Owner.name`, or
/// as the name alone when nothing holds it, and pads like a string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SymbolPath {
    /// The owner as its source writes it: `Engine`, or `MyApp.Accounts`.
    pub owner: Option<String>,
    /// Its own name.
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

/// Where a call sits: in a definition, by its path, or at the top level.
/// It prints as the path, or as `<top-level>`, and pads like a string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Caller {
    /// In this definition.
    Definition(SymbolPath),
    /// In no definition.
    TopLevel,
}

impl fmt::Display for Caller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Definition(path) => path.fmt(f),
            Self::TopLevel => f.pad("<top-level>"),
        }
    }
}

/// Walk up the AST from `node` to the nearest definition. Returns its node,
/// the thing it is and its path.
///
/// A variable declared in a function is not a definition here, so a node in
/// its initializer belongs to the function: `const result = target()` inside
/// `outer` is in `outer`.
pub(super) fn walk_to_enclosing_definition<'a>(
    node: tree_sitter::Node<'a>,
    lines: &[&str],
    lang: Lang,
) -> Option<(tree_sitter::Node<'a>, Thing, SymbolPath)> {
    let mut current = Some(node);
    while let Some(n) = current {
        if let Some(definition) = definition(n, lines, lang) {
            let thing = definition.thing();
            let path = SymbolPath {
                owner: definition_owner(n, lines, lang),
                name: definition.name().to_owned(),
            };
            return Some((n, thing, path));
        }
        current = n.parent();
    }
    None
}

/// What `node` defines, if it is a definition a [`SymbolPath`] can name.
pub(super) fn definition<'t>(
    node: tree_sitter::Node<'t>,
    lines: &[&str],
    lang: Lang,
) -> Option<Definition<'t>> {
    spec(lang)
        .defines
        .read(node, lines, Reader::Scope)
        .filter(|definition| !definition.is_local(lines))
}

/// The name of the type or module that owns definition `node`, if any: the
/// nearest enclosing one (a Rust `impl` by its type), a Go method's receiver
/// type, the class a C++ member defined outside it names (`int B::run()`),
/// the object a JavaScript function is set on (`res.send = function () {}`),
/// or a definition whose row says it owns what it holds. This is the owner a
/// qualified name such as `B::run` or `Context.reset` names.
#[must_use]
pub fn definition_owner(node: tree_sitter::Node, lines: &[&str], lang: Lang) -> Option<String> {
    owner_it_names(node, lines).or_else(|| {
        std::iter::successors(node.parent(), tree_sitter::Node::parent)
            .find_map(|around| owner_name(around, lines, lang))
    })
}

/// The owner that definition `node` names itself, wherever it stands.
pub(super) fn owner_it_names(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    receiver_type(node, lines)
        .or_else(|| declarator_scope(node, lines))
        .or_else(|| set_on(node, lines))
}

/// The name `node` gives as the owner of the definitions in it.
pub(super) fn owner_name(node: tree_sitter::Node, lines: &[&str], lang: Lang) -> Option<String> {
    // The table names an `impl` by its type as written: `Store<T>`.
    if node.kind() == "impl_item" {
        node.child_by_field_name("type")
            .and_then(|t| base_type_name(t, lines))
    } else {
        spec(lang).defines.owner(node, lines)
    }
}

/// The names of the types and modules around `node`, the nearest first, among
/// them the type a Go method or a C++ member defined outside its class names.
pub(super) fn owners_around<'a>(
    node: tree_sitter::Node<'a>,
    lines: &'a [&'a str],
    lang: Lang,
) -> impl Iterator<Item = String> + 'a {
    std::iter::successors(node.parent(), tree_sitter::Node::parent).flat_map(move |around| {
        let named = receiver_type(around, lines).or_else(|| declarator_scope(around, lines));
        named.into_iter().chain(owner_name(around, lines, lang))
    })
}

/// The one-character separators of a qualified name: `.`, and the `\` of a PHP
/// namespace. The other is `::`.
const NAME_SEPARATORS: [char; 2] = ['.', '\\'];

/// Whether `c` is of what separates the segments of a qualified name.
fn separates(c: char) -> bool {
    c == ':' || NAME_SEPARATORS.contains(&c)
}

/// What follows the last separator in `name`, whatever stands before it.
pub(super) fn after_qualifier(name: &str) -> &str {
    name.rsplit(separates).next().unwrap_or(name)
}

/// Split a qualified name into its owner and its bare name, at the last `::`,
/// `.` or `\`: `B::run` and `B.run` give `(Some("B"), "run")`, and
/// `crate::m::B::run` gives `(Some("B"), "run")` too, since the owner is the
/// type that holds the name. A name without a qualifier, or with an empty
/// segment on either side of the last separator, is returned whole with no
/// owner.
#[must_use]
pub fn split_qualified(name: &str) -> (Option<&str>, &str) {
    let Some(cut) = name.rfind(separates) else {
        return (None, name);
    };
    let bare = &name[cut + 1..];
    let head = if name[..=cut].ends_with("::") {
        &name[..cut - 1]
    } else if name[..=cut].ends_with(NAME_SEPARATORS) {
        &name[..cut]
    } else {
        return (None, name);
    };
    let owner = after_qualifier(head);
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

/// The name `written` starts with. The `r#` that lets a name of Rust be a word
/// of the language is part of it. Empty where it starts with none.
pub(super) fn first_name_in(written: &str) -> &str {
    let mark = if written.starts_with(RAW) {
        RAW.len()
    } else {
        0
    };
    let end = written[mark..].find(|c| !is_word_char(c));
    &written[..end.map_or(written.len(), |end| mark + end)]
}

/// The names `written` holds, whatever marks part them.
pub(super) fn names_in(written: &str) -> impl Iterator<Item = &str> + Clone {
    let mut rest = written;
    std::iter::from_fn(move || {
        rest = rest.trim_start_matches(|c| !is_word_char(c));
        let name = first_name_in(rest);
        rest = &rest[name.len()..];
        (!name.is_empty()).then_some(name)
    })
}

/// What a name of Rust that is a word of the language starts with.
const RAW: &str = "r#";

pub(super) fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// A name a member can have: an identifier, optionally led by `#` (a JS
/// private member) or `~` (a C++ destructor), and optionally ending in `?`,
/// `!` or `=` (Ruby's `valid?`, `save!` and `name=`), or a C++ operator name
/// (`operator==`, `operator[]`, `operator bool`).
fn is_member_name(s: &str) -> bool {
    if is_cpp_operator(s) {
        return true;
    }
    let s = s.strip_prefix(['#', '~']).unwrap_or(s);
    let s = s.strip_suffix(['?', '!', '=']).unwrap_or(s);
    is_word(s)
}

/// Whether `s` is a C++ operator name such as `operator==`, `operator[]`,
/// `operator->` or `operator bool`.
fn is_cpp_operator(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("operator") else {
        return false;
    };
    if rest.is_empty() || rest.contains("::") || rest.contains(NAME_SEPARATORS) {
        return false;
    }
    if let Some(after_space) = rest.strip_prefix(' ') {
        return !after_space.is_empty();
    }
    rest.chars().all(|c| c.is_ascii_punctuation())
}

/// Whether `word` names, in some language, the object or the type the code is
/// in: `Self::new`, `self.run`, `this.handle`, `cls.build`.
fn names_own(word: &str) -> bool {
    let mut languages = Lang::ALL.iter();
    languages.any(|lang| spec(*lang).call_forms.own.contains(&word))
}

/// The segments of a qualified name, at every `::`, `.` and `\`:
/// `crate::m::A::run` gives `crate`, `m`, `A`, `run`. A name
/// [`split_qualified`] does not split is one segment.
fn segments(name: &str) -> Vec<&str> {
    if split_qualified(name).0.is_none() {
        return vec![name];
    }
    name.split("::")
        .flat_map(|part| part.split(NAME_SEPARATORS))
        .collect()
}

/// Whether `query` names the definition called `defined` that `owner`
/// holds (`None` when no type or module holds it). The qualified path of
/// the definition is its owner's segments, then its own: `MyApp.Accounts`
/// holding `get_user` is `MyApp`, `Accounts`, `get_user`, and an Elixir
/// `defmodule MyApp.Accounts` is `MyApp`, `Accounts`. The query names it
/// when the two agree on every segment they both have, counted from the
/// end, so `Accounts.get_user` and `crate::m::A::run` name `A`'s `run`.
/// A bare query takes any owner. A qualified query needs an owner to
/// compare. A qualifier such as `self` stands for whatever type holds the
/// name, so it matches any owner, and never a definition with none.
#[must_use]
pub fn names_definition(query: &str, defined: &str, owner: Option<&str>) -> bool {
    let wanted = segments(query);
    let mut path: Vec<&str> = owner.map(segments).unwrap_or_default();
    path.extend(segments(defined));
    if wanted.len() == 2 && names_own(wanted[0]) {
        return owner.is_some() && path.last() == wanted.last();
    }
    let shared = wanted.len().min(path.len());
    (wanted.len() == 1 || shared >= 2)
        && wanted[wanted.len() - shared..] == path[path.len() - shared..]
}

/// The separators a call is written through, each before any it ends with:
/// `::`, `.`, `->`, the null-safe `?->`, `?.` and `&.`, and PHP's `\`.
const MEMBER_SEPARATORS: &[&str] = &["?->", "->", "::", "?.", "&.", ".", "\\"];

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
        .split(RAW)
        .flat_map(str::chars)
        .all(|c| is_word_char(c) || c.is_whitespace() || ".:->?&\\".contains(c));
    let head = first_name_in(written);
    (names_alone && !head.is_empty()).then(|| head.to_string())
}

/// What a call of `callee` is written through, up to its last separator:
/// `crate::Engine` in `crate::Engine::run()`, `make().x` in
/// `make().x.run()`. Empty for a bare call; `None` for an infix one
/// (`a max b`), which is of what stands before it.
///
/// In every grammar tilth parses, the node that holds the called name
/// starts with what the call is written through and a separator. Where it
/// starts at the separator (Swift's `navigation_suffix`), the node above
/// it holds the rest. A bare name can be a call in Ruby, and what holds it
/// is then the code around it: `puts(open)`. A Rust macro's token tree
/// holds every token before the call, so there [`token_receiver`] reads
/// them. A name with its type arguments (`Run<int>`) is one of its own in C#
/// and C++.
pub(super) fn receiver<'a>(callee: tree_sitter::Node, content: &'a str) -> Option<&'a str> {
    let mut holder = callee.parent()?;
    if matches!(
        holder.kind(),
        "generic_name" | "template_method" | "template_function"
    ) {
        holder = holder.parent()?;
    }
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
        let mut separators = MEMBER_SEPARATORS.iter();
        let written = separators.find_map(|sep| Some((*sep, before.strip_suffix(sep)?)));
        let Some((separator, rest)) = written else {
            let is_infix = holder.child_by_field_name("operator") == Some(callee);
            return (!is_infix).then_some("");
        };
        let rest = rest.trim_end();
        if !rest.is_empty() {
            return Some(own_object(rest).unwrap_or(rest));
        }
        // `::run()` and `\run()` start at the root, through nothing.
        if matches!(separator, "::" | "\\") {
            return Some(rest);
        }
        holder = holder.parent()?;
    }
}

/// The object the code is in, `this` or `self`, where `receiver` is that in
/// parentheses, as itself or as another type: `((IFile)this)`, `(self as Shape)`.
fn own_object(receiver: &str) -> Option<&str> {
    let inner = receiver.strip_prefix('(')?.strip_suffix(')')?.trim();
    let is_own = |word: &&str| names_own(word);
    let first = inner.split(|c| !is_word_char(c)).next().filter(is_own);
    let is_as = |after: &str| {
        let mut words = after.split(|c: char| !is_word_char(c));
        after.is_empty() || after.starts_with(':') || words.next() == Some("as")
    };
    let first = first.filter(|own| is_as(inner[own.len()..].trim_start()));
    let last = inner.rsplit(|c| !is_word_char(c)).next().filter(is_own);
    let is_cast = |before: &str| {
        let of_type = before.strip_prefix('(').and_then(|b| b.strip_suffix(')'));
        of_type.is_some_and(|of_type| !of_type.contains([')', ',']))
    };
    let last = last.filter(|own| is_cast(inner[..inner.len() - own.len()].trim_end()));
    first.or(last)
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

/// Whether `receiver`, what the call of `callee` in `parsed` is written
/// through, is the object or the type the call is in: `self`, `$this`, or the
/// name that the Go method around the call gives its receiver.
pub(super) fn is_own(receiver: &str, callee: tree_sitter::Node, parsed: &Parsed) -> bool {
    let LangSpec {
        call_forms,
        siblings,
        ..
    } = spec(parsed.lang());
    let text = parsed.text();
    if call_forms.own.contains(&receiver) {
        let around = call_forms.around;
        return around.is_none_or(|module| module(receiver, callee, text).is_none());
    }
    let Some(OwnObject::Receiver(name)) = siblings.as_ref().map(|rules| &rules.own) else {
        return false;
    };
    let own = std::iter::successors(callee.parent(), tree_sitter::Node::parent).find_map(name);
    own.is_some_and(|name| &text[name.byte_range()] == receiver)
}

/// The owner that the syntax of the call of `callee`, in the file at `path`,
/// names for the definition it calls, by its last name: the type of `caller`,
/// the definition around the call, where that is called on its own object; the
/// module that Rust's `super::` leads to in the file; else the last name the
/// call is written through.
pub(super) fn named_owner(
    callee: tree_sitter::Node,
    path: &Path,
    parsed: &Parsed,
    caller: &Caller,
) -> Option<String> {
    let text = parsed.text();
    let receiver = receiver(callee, text)?;
    if is_own(receiver, callee, parsed) {
        let Caller::Definition(caller) = caller else {
            return None;
        };
        let owner = caller.owner.as_deref()?;
        return Some(split_qualified(owner).1.to_owned());
    }
    let around = spec(parsed.lang()).call_forms.around;
    match around.and_then(|module| module(receiver, callee, text)) {
        Some(ModuleAround::File(name)) => name(path),
        Some(ModuleAround::Inline(name)) => Some(name.to_owned()),
        Some(ModuleAround::Outside) | None => call_qualifier(callee, text),
    }
}

/// Whether a call found by the name of `owner`'s definition may call
/// another definition of that name: its syntax does not name `owner`
/// (`named`, see `CallerMatch::named_owner`). `e.run()` and `Other::run()` may;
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
    /// `module_names`): `m` for `func New()` in `m.go` or `package m`.
    Module(Vec<String>),
}

impl Holder {
    /// Whether a call found by the definition's name may call another
    /// definition of that name, given the owner its syntax names (`named`,
    /// see `CallerMatch::named_owner`). A member is judged by
    /// [`matched_by_name`]. A top-level definition is called by its bare name
    /// or through its module; a call through anything else (`errors.New()`,
    /// `o.New()`) names another definition, or this one by an alias syntax
    /// cannot see.
    #[must_use]
    pub fn matched_by_name(&self, named: Option<&str>) -> bool {
        match self {
            Self::Owner(owner) => matched_by_name(Some(owner), named),
            Self::Module(names) => named.is_some_and(|named| !names.iter().any(|m| m == named)),
        }
    }
}

/// The definition of `name` around `line` of a file parsed as `tree`: the
/// first node to start on the line, in source order, whose nearest
/// definition defines it. That finds `run` in a one-line
/// `impl Engine { fn run() {} }` as well as a method under its decorator.
pub(super) fn definition_at<'t>(
    root: tree_sitter::Node<'t>,
    lines: &[&str],
    lang: Lang,
    line: u32,
    name: &str,
) -> Option<tree_sitter::Node<'t>> {
    let row = line.checked_sub(1)? as usize;
    // As a search finds it: the scope of a line passes over a field.
    let defines = &spec(lang).defines;
    let found = |node| {
        let definition = defines.read(node, lines, Reader::Search);
        definition.filter(|definition| !definition.is_local(lines))
    };
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.start_position().row == row
            && let Some((around, found)) =
                std::iter::successors(Some(node), tree_sitter::Node::parent)
                    .find_map(|around| Some((around, found(around)?)))
            && found.defines(name)
        {
            return Some(around);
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

/// When `line` (1-based) of `parsed` holds a decorator or attribute, the
/// line the definition it decorates starts on. A decorator line belongs to
/// its definition, though the definition's own node may start below it.
/// `None` when the line holds no decorator.
#[must_use]
pub fn decorated_definition_line(parsed: &Parsed, line: u32) -> Option<u32> {
    let row = (line as usize).checked_sub(1)?;
    let text = parsed.text().lines().nth(row)?;
    let column = text.len() - text.trim_start().len();
    let point = tree_sitter::Point { row, column };
    let mut node = parsed.root().descendant_for_point_range(point, point);
    while let Some(n) = node {
        if DECORATOR_KINDS.contains(&n.kind()) {
            let mut next = n.next_named_sibling();
            while let Some(sibling) = next {
                if DECORATOR_KINDS.contains(&sibling.kind()) || sibling.kind().contains("comment") {
                    next = sibling.next_named_sibling();
                } else {
                    break;
                }
            }
            return next.map(line_of);
        }
        node = n.parent();
    }
    None
}

/// The [`Holder`] of the definition named `name` around `line` of
/// `parsed`, the text of `path`: its owner, or else its module. `None`
/// when no definition of that name is there.
#[must_use]
pub fn definition_holder_at(parsed: &Parsed, path: &Path, line: u32, name: &str) -> Option<Holder> {
    let lang = parsed.lang();
    let lines = parsed.lines();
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
pub(crate) fn module_names(path: &Path, root: tree_sitter::Node, lines: &[&str]) -> Vec<String> {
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
/// belongs to (see `module_names`).
#[must_use]
pub fn names_module(qualifier: &str, path: &Path, root: tree_sitter::Node, lines: &[&str]) -> bool {
    module_names(path, root, lines)
        .iter()
        .any(|m| m == qualifier)
}

/// A Go method's receiver type: `Context` in `func (c *Context) reset()`.
fn receiver_type(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    base_type_name(
        receiver_parameter(node)?.child_by_field_name("type")?,
        lines,
    )
}

/// The parameter a Go method takes its receiver by.
fn receiver_parameter(method: tree_sitter::Node) -> Option<tree_sitter::Node> {
    if method.kind() != "method_declaration" {
        return None;
    }
    let receiver = method.child_by_field_name("receiver")?;
    let mut cursor = receiver.walk();
    receiver
        .named_children(&mut cursor)
        .find(|c| c.kind() == "parameter_declaration")
}

/// The object that `node`, an assignment or the value of one, sets a member
/// of. What `exports` holds is the module's own, and what `this` does is of the
/// type around it.
fn set_on(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let assignment = std::iter::successors(Some(node), tree_sitter::Node::parent)
        .take(2)
        .find(|around| around.kind() == "assignment_expression")?;
    object_set(assignment, lines).filter(|object| object != "exports" && object != "this")
}

/// The last name of the object that `assignment` sets a member of: `res` of
/// `res.send = function () {}`, `View` of `View.prototype.render = ...`.
pub(super) fn object_set(assignment: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let object = assignment
        .child_by_field_name("left")?
        .child_by_field_name("object")?;
    let object = first_line(object, lines);
    let object = object.strip_suffix(".prototype").unwrap_or(object);
    let (_, name) = split_qualified(object);
    is_word(name).then(|| name.to_owned())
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
            d.named_children(&mut cursor)
                .find(|c| c.kind().ends_with("declarator") || c.kind() == "qualified_identifier")
        });
    }
    None
}

/// The bare name of a type node: `Wrap` for `Wrap<T>`, `Foo` for
/// `crate::a::Foo`, `*Foo` or `&Foo`.
#[must_use]
pub fn base_type_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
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

/// Whether the type `node` names `wanted` among the types it builds on: an
/// interface it implements, or a class it extends.
#[must_use]
pub fn builds_on(node: tree_sitter::Node, text: &str, lang: Lang, wanted: &str) -> bool {
    let kinds = spec(lang).call_forms.bases.kinds();
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| kinds.contains(&child.kind()) && names_type(child, text, wanted))
}

/// Whether `bases`, a node that names types, has `wanted` as the last name of
/// one: `Store` in `x.Store<Item>`, where neither `x` nor `Item` is.
fn names_type(bases: tree_sitter::Node, text: &str, wanted: &str) -> bool {
    let mut cursor = bases.walk();
    for (place, child) in bases.children(&mut cursor).enumerate() {
        let source = &text[child.byte_range()];
        let opens = source.starts_with(['(', '[', '<', '{']);
        // What follows is no base: an index, or the object of Kotlin's `by`.
        if child.kind() == "by" || (opens && !child.is_named() && place > 0) {
            return false;
        }
        // The arguments of a type, and what is worked out when the code runs.
        let is_other = (opens && child.is_named())
            || matches!(
                child.kind(),
                "call" | "call_expression" | "keyword_argument"
            )
            || child.kind().ends_with("annotation");
        if is_other {
            continue;
        }
        let is_found = if child.child_count() == 0 {
            let after = text[child.end_byte()..].trim_start();
            child.is_named()
                && source == wanted
                && ![".", "::", "\\"].iter().any(|part| after.starts_with(part))
        } else {
            names_type(child, text, wanted)
        };
        if is_found {
            return true;
        }
    }
    false
}

/// The definition that starts on `row` in `wrapper`, a node that defines
/// nothing itself and stands for what it holds: `var x = 1` in Go, `export
/// X=1` in Bash, `template <...>`. `None` for any other node.
fn wrapped_on<'t>(
    row: usize,
    wrapper: tree_sitter::Node<'t>,
    lines: &[&str],
    lang: Lang,
) -> Option<tree_sitter::Node<'t>> {
    let wraps = [WRAPPER_KINDS, PASS_THROUGH_KINDS, spec(lang).entries.groups];
    if !wraps.iter().any(|kinds| kinds.contains(&wrapper.kind()))
        || definition(wrapper, lines, lang).is_some()
    {
        return None;
    }
    let mut cursor = wrapper.walk();
    let mut on_row = wrapper
        .named_children(&mut cursor)
        .filter(|child| child.start_position().row == row);
    on_row.find_map(|child| match definition(child, lines, lang) {
        Some(_) => Some(child),
        None => wrapped_on(row, child, lines, lang),
    })
}

/// Find the nearest definition of `parsed` that encloses `line`.
///
/// A line that starts a definition is in it, one a wrapper opens too: Go's
/// `var app = make()`, C++'s `template <class T> class Crate {`.
///
/// Returns `None` if `line` sits at the top level outside any definition.
#[must_use]
pub fn enclosing_definition_at(parsed: &Parsed, line: u32) -> Option<EnclosingScope> {
    if line == 0 {
        return None;
    }
    let lines = parsed.lines();
    let row = (line - 1) as usize;
    if row >= lines.len() {
        return None;
    }

    // The node of the line's first character. At a point alone, Scala and
    // Swift answer the empty semicolon that ends the statement before it.
    let [start, end] = [0, 1].map(|column| tree_sitter::Point { row, column });
    let target = parsed.root().descendant_for_point_range(start, end)?;
    let lang = parsed.lang();
    let node = target
        .parent()
        .and_then(|wrapper| wrapped_on(row, wrapper, &lines, lang))
        .unwrap_or(target);

    let (definition, thing, path) = walk_to_enclosing_definition(node, &lines, lang)?;
    Some(EnclosingScope {
        line: line_of(definition),
        kind: thing.label(),
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsed::parse;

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
            ("Till.Drawer", "Drawer", Some(r"Books\Till"), true),
            (r"Books\Till\Drawer", "Drawer", Some(r"Books\Till"), true),
            (r"Banks\Till\Drawer", "Drawer", Some(r"Books\Till"), false),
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
            (r"a\b\method", Some("b"), "method"),
            (r"a\b.method", Some("b"), "method"),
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
            (r"\method", None, r"\method"),
            (r"a\", None, r"a\"),
        ] {
            assert_eq!(split_qualified(name), (owner, bare), "{name}");
        }
    }

    #[test]
    fn enclosing_at_rust_top_level_function() {
        let parsed = parse("fn foo() {\n    let x = 1;\n}\n", Lang::Rust);
        let scope = enclosing_definition_at(&parsed, 2).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(None, "foo"));
    }

    #[test]
    fn enclosing_at_rust_method_inside_mod() {
        // mod_item has a name field; impl_item does not, so the qualifier path
        // exercised here is mod-name → method-name.
        let parsed = parse(
            "mod outer {\n    fn helper() {\n        let x = 1;\n    }\n}\n",
            Lang::Rust,
        );
        let scope = enclosing_definition_at(&parsed, 3).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("outer"), "helper"));
    }

    #[test]
    fn enclosing_at_typescript_method_qualifies_with_class() {
        let parsed = parse(
            "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n",
            Lang::TypeScript,
        );
        let scope = enclosing_definition_at(&parsed, 3).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("Foo"), "bar"));
    }

    #[test]
    fn enclosing_at_python_method_qualifies_with_class() {
        let parsed = parse(
            "class Foo:\n    def bar(self):\n        x = 1\n",
            Lang::Python,
        );
        let scope = enclosing_definition_at(&parsed, 3).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("Foo"), "bar"));
    }

    #[test]
    fn enclosing_at_elixir_def_qualifies_with_module() {
        let parsed = parse(
            "defmodule Foo do\n  def bar do\n    :ok\n  end\nend\n",
            Lang::Elixir,
        );
        let scope = enclosing_definition_at(&parsed, 3).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("Foo"), "bar"));
    }

    #[test]
    fn enclosing_at_elixir_defmodule_kind_is_module() {
        let parsed = parse("defmodule Foo do\n  @moduledoc \"hi\"\nend\n", Lang::Elixir);
        let scope = enclosing_definition_at(&parsed, 2).unwrap();
        assert_eq!(scope.kind, "module");
        assert_eq!(scope.path, path(None, "Foo"));
    }

    #[test]
    fn enclosing_at_top_level_returns_none() {
        let parsed = parse("// just a comment\nfn foo() {}\n", Lang::Rust);
        assert!(enclosing_definition_at(&parsed, 1).is_none());
    }

    #[test]
    fn enclosing_at_zero_line_returns_none() {
        let parsed = parse("fn foo() {}\n", Lang::Rust);
        assert!(enclosing_definition_at(&parsed, 0).is_none());
    }

    #[test]
    fn enclosing_at_kind_labels_for_common_definition_kinds() {
        // The labels beyond `function` and `module` that most code meets.
        let cases: &[(Lang, &str, u32, &str, &str)] = &[
            (Lang::Rust, "struct Foo { x: u32 }\n", 1, "struct", "Foo"),
            (Lang::Rust, "enum Color { Red, Blue }\n", 1, "enum", "Color"),
            (
                Lang::Rust,
                "trait Greeter { fn hi(&self); }\n",
                1,
                "trait",
                "Greeter",
            ),
            (
                Lang::TypeScript,
                "interface Shape { area(): number; }\n",
                1,
                "interface",
                "Shape",
            ),
            (
                Lang::TypeScript,
                "class Widget { x = 1; }\n",
                1,
                "class",
                "Widget",
            ),
        ];
        for (lang, content, line, kind, name) in cases {
            let parsed = parse(content, *lang);
            let scope = enclosing_definition_at(&parsed, *line)
                .unwrap_or_else(|| panic!("no scope returned for {lang:?}"));
            assert_eq!(scope.kind, *kind, "kind mismatch for {lang:?}");
            assert_eq!(scope.path, path(None, name), "name mismatch for {lang:?}");
        }
    }

    #[test]
    fn enclosing_at_rust_impl_block_qualifies_with_its_type() {
        // tree-sitter-rust's `impl_item` names its type in a `type` field, not
        // a `name`. A method inside `impl Foo {...}` is still `Foo.bar`, the
        // way a TypeScript method is `Class.method`, so a label can be passed
        // back to grok as a qualified name.
        let parsed = parse(
            "struct Foo;\nimpl Foo {\n    fn bar(&self) {\n        let x = 1;\n    }\n}\n",
            Lang::Rust,
        );
        let scope = enclosing_definition_at(&parsed, 4).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(Some("Foo"), "bar"));
    }

    #[test]
    fn enclosing_at_c_function_is_its_bare_name() {
        // Line 12 sits in the body of `int add(int a, int b)`.
        let parsed = parse(crate::lang::c::C_DEFINITIONS_FIXTURE, Lang::C);
        let scope = enclosing_definition_at(&parsed, 12).unwrap();
        assert_eq!(scope.kind, "function");
        assert_eq!(scope.path, path(None, "add"));
    }

    #[test]
    fn enclosing_at_cpp_method_qualifies_with_class() {
        // A method body inside a class, and inside a struct in a namespace,
        // is qualified with its type, the same way a TypeScript method is.
        let parsed = parse(
            "class Shape {\n  int area() {\n    return 0;\n  }\n};\nnamespace geo {\nstruct Box {\n  int volume() {\n    return 1;\n  }\n};\n}\n",
            Lang::Cpp,
        );
        for (line, owner, name) in [(3, "Shape", "area"), (9, "Box", "volume")] {
            let scope = enclosing_definition_at(&parsed, line).unwrap();
            assert_eq!(scope.kind, "function", "line {line}");
            assert_eq!(scope.path, path(Some(owner), name), "line {line}");
        }
    }

    #[test]
    fn a_cpp_member_returning_a_reference_names_its_class() {
        // `const std::string& B::name()` wraps the qualified name in a
        // reference declarator, as `int* B::ptr()` wraps it in a pointer one.
        let parsed = parse(
            "const std::string& B::name() {\n  return s;\n}\nint* B::ptr() {\n  return 0;\n}\n",
            Lang::Cpp,
        );
        for (line, name) in [(2, "name"), (5, "ptr")] {
            let scope = enclosing_definition_at(&parsed, line).unwrap();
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
    fn a_member_is_held_by_the_owner_a_label_names() {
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
            (
                "res.send = function () {};\n",
                Lang::JavaScript,
                1,
                "send",
                Some("res"),
            ),
            (
                "app.View.prototype.draw = function draw() {};\n",
                Lang::JavaScript,
                1,
                "draw",
                Some("View"),
            ),
            (
                "module.exports.close = () => {};\n",
                Lang::JavaScript,
                1,
                "close",
                None,
            ),
            (
                "class Till {\n  constructor() {\n    this.ring = () => {};\n  }\n}\n",
                Lang::JavaScript,
                3,
                "ring",
                Some("Till"),
            ),
        ] {
            let parsed = parse(source, lang);
            let held_by = match definition_holder_at(&parsed, Path::new("a"), line, name) {
                Some(Holder::Owner(owner)) => Some(owner),
                Some(Holder::Module(_)) | None => None,
            };
            assert_eq!(held_by.as_deref(), owner, "{name} at {line}");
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
                "src/types.rs",
                "pub enum Kind { Symbol, Callers }\n",
                Lang::Rust,
                1,
                "Callers",
                owner("Kind"),
            ),
            (
                "src/desk.ts",
                "class Desk {\n  width = 1;\n}\n",
                Lang::TypeScript,
                2,
                "width",
                owner("Desk"),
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

    /// A name can be a call with no node of its own to hold it, and be written
    /// through the code before it only where it is an operator.
    #[test]
    fn a_bare_name_among_other_code_is_written_through_nothing() {
        for (source, lang, written_through) in [
            ("foo(brew)\n", Lang::Ruby, Some("")),
            ("foo 1, brew\n", Lang::Ruby, Some("")),
            ("x = 1 + brew\n", Lang::Ruby, Some("")),
            ("foo(1, till.brew)\n", Lang::Ruby, Some("till")),
            ("object A { till brew 1 }\n", Lang::Scala, None),
        ] {
            let parsed = parse(source, lang);
            let at = source.find("brew").unwrap();
            let name = parsed.root().descendant_for_byte_range(at, at + 1).unwrap();
            assert_eq!(receiver(name, source), written_through, "{source}");
        }
    }
}
