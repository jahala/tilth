//! What in one file defines a name: the declarations of its syntax tree, or
//! the headings of a Markdown text.

use std::path::Path;
use std::time::SystemTime;

use tilth_core::program::definitions::{Definitions, Name, Reader, Thing};
use tilth_core::program::lines::{line_of, lines_between};
use tilth_core::program::markdown::Markdown;
use tilth_core::program::scope::{
    base_type_name, builds_on, definition_owner, names_definition, names_module, split_qualified,
};
use tilth_core::program::table::spec;
use tilth_core::program::treesitter::{
    PASS_THROUGH_KINDS, WRAPPER_KINDS, decorators_start, extract_impl_type, is_body_of,
    is_or_body_of, rebinds,
};
use tilth_core::{FileType, Lang, LineRange, Parsed, detect_file_type_with_content};

use crate::format::contains_identifier;
use crate::types::{Hit, HitKind, OtherOwner};

/// What a symbol query asks for. A qualified query (`B::run`, `B.run`) asks
/// for the definitions of `name` that `owner` holds, and for the usages of
/// its literal text; a bare query has no owner, and `name` is the query.
#[derive(Clone, Copy)]
pub(super) struct Wanted<'a> {
    pub query: &'a str,
    pub name: &'a str,
    pub owner: Option<&'a str>,
}

/// The matches found in one file, definitions first, and the definitions
/// of a qualified query's name that another owner holds.
#[derive(Default)]
pub(super) struct FileDefs {
    pub matches: Vec<Hit>,
    pub others: Vec<OtherOwner>,
    /// How many of `matches` are a type's constructor.
    pub constructors: usize,
    /// The lines of each side of a merge conflict that the parse left out and
    /// that defines the query.
    pub unread_sides: Vec<LineRange>,
}

impl FileDefs {
    pub(super) fn is_empty(&self) -> bool {
        self.matches.is_empty() && self.others.is_empty() && self.unread_sides.is_empty()
    }
}

/// The definitions of `query` in one file's content.
pub(super) fn definitions_in(
    path: &Path,
    wanted: Wanted,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> FileDefs {
    match detect_file_type_with_content(path, content) {
        // A language without a grammar has no tree, and no definitions.
        FileType::Code(lang) => Parsed::new(content.to_owned(), lang)
            .map(|parsed| find_defs_treesitter(path, wanted, &parsed, file_lines, mtime))
            .unwrap_or_default(),
        // A heading has no owner, so the query is matched as written.
        FileType::Markdown => FileDefs {
            matches: headings_naming(wanted.query, path, content, file_lines, mtime),
            ..FileDefs::default()
        },
        _ => FileDefs::default(),
    }
}

/// Tree-sitter structural definition detection.
pub(super) fn find_defs_treesitter(
    path: &Path,
    wanted: Wanted,
    parsed: &Parsed,
    file_lines: u32,
    mtime: SystemTime,
) -> FileDefs {
    let definitions = |parsed: &Parsed| {
        let mut walk = DefinitionWalk {
            wanted,
            path,
            root: parsed.root(),
            text: parsed.text(),
            lines: &parsed.text().lines().collect::<Vec<_>>(),
            lang: parsed.lang(),
            file_lines,
            mtime,
            found: FileDefs::default(),
        };
        walk.visit(parsed.root(), None, 0, None);
        walk.found
    };

    let mut found = definitions(parsed);
    if let Some((other, mut sides)) = parsed.unread_sides() {
        let mut unread = definitions(&other).matches;
        unread.retain(|m| matches!(m.kind, HitKind::Definition { .. }));
        sides.retain(|side| unread.iter().any(|m| side.holds(m.line)));
        found.unread_sides = sides;
    }
    found
}

/// A walk over one file's syntax tree for what defines or implements the
/// wanted name.
struct DefinitionWalk<'a> {
    wanted: Wanted<'a>,
    path: &'a Path,
    root: tree_sitter::Node<'a>,
    text: &'a str,
    lines: &'a [&'a str],
    lang: Lang,
    file_lines: u32,
    mtime: SystemTime,
    found: FileDefs,
}

impl DefinitionWalk<'_> {
    /// Read `node` and what is in it.
    ///
    /// `depth` counts nesting levels, and the walk stops below three: a
    /// declaration nested deeper is a local, not a definition. Only levels that
    /// nest count, so wrappers, namespaces and type bodies are free (see
    /// [`adds_nesting`]). `parent` is `node`'s parent, passed down because
    /// tree-sitter finds a parent by walking from the root. `wrapper_start` is
    /// the start of the `export` or `declare` wrapper around `node`, which a
    /// definition's range covers.
    fn visit(
        &mut self,
        node: tree_sitter::Node,
        parent: Option<tree_sitter::Node>,
        depth: usize,
        wrapper_start: Option<tree_sitter::Point>,
    ) {
        if depth > 3 {
            return;
        }

        // A wrapper is not a definition of its own: the declaration it wraps is,
        // at the same depth. An `export` or `declare` keyword shares the
        // declaration's line, and the range starts at it. A Python decorator is
        // beside the `def` inside its wrapper, so `range` takes it in.
        if WRAPPER_KINDS.contains(&node.kind()) {
            let start = if node.kind() == "decorated_definition" {
                wrapper_start
            } else {
                Some(wrapper_start.unwrap_or_else(|| node.start_position()))
            };
            self.visit_children(node, depth, start);
            return;
        }

        self.add_definition(node, wrapper_start);
        // A qualified query names a member, not a trait.
        if self.wanted.owner.is_none() {
            self.add_implementation(node, wrapper_start);
        }

        let nests = adds_nesting(
            node,
            (parent, self.root),
            self.lines,
            &spec(self.lang).defines,
        );
        self.visit_children(node, depth + usize::from(nests), None);
    }

    fn visit_children(
        &mut self,
        node: tree_sitter::Node,
        depth: usize,
        wrapper_start: Option<tree_sitter::Point>,
    ) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.visit(child, Some(node), depth, wrapper_start);
        }
    }

    /// Record `node` when it defines the wanted name.
    fn add_definition(
        &mut self,
        node: tree_sitter::Node,
        wrapper_start: Option<tree_sitter::Point>,
    ) {
        let lines = self.lines;
        let defines = &spec(self.lang).defines;
        let query = self.wanted.name;
        let Some(definition) = defines.read(node, lines, Reader::Search) else {
            return;
        };
        let mut names = definition.names();
        let Some(name) = names.find(|name| last_segment(&name.text) == query) else {
            return;
        };
        let binds = |n: tree_sitter::Node| {
            let definition = defines.read(n, lines, Reader::Search);
            definition.is_some_and(|definition| definition.defines(&name.text))
        };
        let is_type = |n: tree_sitter::Node| defines.is_type(n, lines);
        if definition.is_local(lines)
            || rebinds(node, &name.text, lines, binds, is_type)
            || !self.owned_as_wanted(node, name)
        {
            return;
        }
        let kind = HitKind::Definition {
            name: query.to_string(),
            range: range(node, wrapper_start),
            weight: definition.weight(),
        };
        self.found.matches.push(self.hit(name.line, kind));
        self.found.constructors += usize::from(definition.thing() == Thing::Constructor);
    }

    /// Record `node` when it implements the wanted trait or type: an `impl
    /// Trait for Type`, or a type that builds on it.
    fn add_implementation(
        &mut self,
        node: tree_sitter::Node,
        wrapper_start: Option<tree_sitter::Point>,
    ) {
        let query = self.wanted.name;
        let defines = &spec(self.lang).defines;
        let (line, label) = if node.kind() == "impl_item" {
            let implemented = node
                .child_by_field_name("trait")
                .and_then(|path| base_type_name(path, self.lines));
            if implemented.as_deref() != Some(query) {
                return;
            }
            let implementor = extract_impl_type(node, self.lines);
            let implementor = implementor.as_deref().unwrap_or("<unknown>");
            (line_of(node), format!("impl {query} for {implementor}"))
        } else if builds_on(node, self.text, self.lang, query) && defines.is_type(node, self.lines)
        {
            let class = defines.read(node, self.lines, Reader::Search);
            let class = class.as_ref().and_then(|class| class.names().next());
            class.map_or_else(
                || (line_of(node), format!("<anonymous> implements {query}")),
                |class| (class.line, format!("{} implements {query}", class.text)),
            )
        } else {
            return;
        };
        let kind = HitKind::Impl {
            label,
            target: query.to_string(),
            range: range(node, wrapper_start),
        };
        self.found.matches.push(self.hit(line, kind));
    }

    /// A hit of `kind` on `line`.
    fn hit(&self, line: u32, kind: HitKind) -> Hit {
        Hit::new(
            self.path,
            line,
            self.lines.get(line as usize - 1).unwrap_or(&""),
            self.file_lines,
            self.mtime,
            kind,
        )
    }

    /// Whether definition `node`, which gives the name `defined`, is the one a
    /// qualified query names: by its owner (see [`names_definition`]), or, for a
    /// definition no type holds, by the module its file is (see
    /// [`names_module`]). A bare query takes any owner. A definition another
    /// owner holds is recorded in `found.others`, so a search that matches none
    /// can say where the name is.
    fn owned_as_wanted(&mut self, node: tree_sitter::Node, defined: &Name) -> bool {
        let Some(want) = self.wanted.owner else {
            return true;
        };
        let owner = definition_owner(node, self.lines, self.lang);
        if names_definition(self.wanted.query, &defined.text, owner.as_deref()) {
            return true;
        }
        if owner.is_none()
            && split_qualified(&defined.text).0.is_none()
            && names_module(want, self.path, self.root, self.lines)
        {
            return true;
        }
        self.found.others.push(OtherOwner {
            path: self.path.to_path_buf(),
            line: defined.line,
            owner,
        });
        false
    }
}

/// The lines of what `node` defines, from its wrapper or from the decorators
/// beside it, whichever is first: an expanded result shows a route's
/// decorator.
fn range(node: tree_sitter::Node, wrapper_start: Option<tree_sitter::Point>) -> LineRange {
    let own = wrapper_start.unwrap_or_else(|| node.start_position());
    let start = decorators_start(node).map_or(own, |start| start.min(own));
    lines_between(start, node.end_position())
}

/// Whether the children of `node` sit one nesting level deeper than `node`,
/// in a file whose language `defines` what it says. The file's root nests its
/// top-level declarations. A statement at the top that defines nothing (`if`,
/// `try`, `with`) opens no scope, so it adds no nesting. Nor do namespaces,
/// modules, pass-through wrappers (`#ifdef`, `extern "C"`, `template <...>`)
/// or a type's body: a method of a class in a namespace, or of a class nested
/// in another class, is found like one in a top-level class, while a
/// declaration in a function body stays a level deeper.
fn adds_nesting(
    node: tree_sitter::Node,
    (parent, root): (Option<tree_sitter::Node>, tree_sitter::Node),
    lines: &[&str],
    defines: &Definitions,
) -> bool {
    let Some(parent) = parent else {
        return true;
    };
    // The parent of `parent` would say so too, but it is found from the root.
    let at_top = parent == root;
    let free = (at_top && !defines.nests_at_top(node, lines))
        || is_file_wrapper(node, root)
        || defines.is_module(node, lines)
        || (defines.is_module(parent, lines) && is_body_of(node, parent))
        || is_or_body_of(node, Some(parent), PASS_THROUGH_KINDS)
        || defines.is_type(parent, lines);
    !free
}

/// Whether `node` is part of a top-level immediately invoked function
/// expression (IIFE) wrapping a JavaScript/TypeScript file, such as
/// `(function () { ... })();`, `(function () { ... }());`, `(() => { ... })();`
/// or `!function () { ... }();`. Declarations inside its body stand at the
/// file's top level rather than buried below the nesting cap.
fn is_file_wrapper(node: tree_sitter::Node, root: tree_sitter::Node) -> bool {
    if !matches!(
        node.kind(),
        "call_expression"
            | "parenthesized_expression"
            | "unary_expression"
            | "function_expression"
            | "arrow_function"
            | "statement_block"
    ) {
        return false;
    }
    let mut cur = node;
    let mut saw_iife_call = is_iife_call(cur);
    while let Some(parent) = cur.parent() {
        if parent == root {
            return cur.kind() == "expression_statement" && saw_iife_call;
        }
        match parent.kind() {
            "call_expression" => {
                if !is_iife_call(parent) {
                    return false;
                }
                saw_iife_call = true;
            }
            "parenthesized_expression"
            | "unary_expression"
            | "function_expression"
            | "arrow_function"
            | "expression_statement" => {}
            _ => return false,
        }
        cur = parent;
    }
    false
}

/// Whether `node` is a `call_expression` whose callee (through parentheses) is
/// a `function_expression` or `arrow_function`.
fn is_iife_call(node: tree_sitter::Node) -> bool {
    if node.kind() != "call_expression" {
        return false;
    }
    let Some(mut callee) = node.child_by_field_name("function") else {
        return false;
    };
    while callee.kind() == "parenthesized_expression" {
        let Some(inner) = callee.named_child(0) else {
            return false;
        };
        callee = inner;
    }
    matches!(callee.kind(), "function_expression" | "arrow_function")
}

/// The last segment of a name a definition carries: `User` for Ruby's
/// `class Admin::User`, `Accounts` for Elixir's `defmodule MyApp.Accounts`.
fn last_segment(name: &str) -> &str {
    split_qualified(name).1
}

/// The headings of a Markdown text that hold `query` as a whole word, each a
/// definition of what its section is about.
pub(super) fn headings_naming(
    query: &str,
    path: &Path,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Hit> {
    let Some(markdown) = Markdown::of(content) else {
        return Vec::new();
    };
    let lines: Vec<&str> = content.lines().collect();
    let naming = markdown.headings.iter();
    naming
        .filter(|heading| contains_identifier(&heading.text, query))
        .map(|heading| {
            let line = heading.line();
            let kind = HitKind::Heading {
                name: query.to_string(),
                section: without_trailing_blanks(heading.section, &lines),
            };
            let text = lines.get(line as usize - 1).unwrap_or(&"");
            Hit::new(path, line, text, file_lines, mtime, kind)
        })
        .collect()
}

/// The lines of `section` up to its last one with text, or its first alone.
fn without_trailing_blanks(section: LineRange, lines: &[&str]) -> LineRange {
    let blank = |line: &&&str| line.trim().is_empty();
    let trailing = section.of(lines).iter().rev().take_while(blank).count();
    let last = section.last().saturating_sub(trailing as u32);
    LineRange::new(section.first(), last).unwrap_or_else(|| LineRange::one(section.first()))
}
