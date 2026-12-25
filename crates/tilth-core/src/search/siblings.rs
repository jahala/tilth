//! Sibling members: the fields and methods of a definition's own type that
//! the definition reaches through `self`, `this` or its Go receiver.

use streaming_iterator::StreamingIterator;
use tree_sitter::Node;

use super::scope::{definition_at, definition_owner};
use crate::lang::definitions::{Definition, Reader};
use crate::lang::outline_language;
use crate::lang::spec::OwnObject;
use crate::lang::table::spec;
use crate::lang::treesitter::{compiled_query, nodes};
use crate::lines::{LineRange, line_of, lines_of};
use crate::parsed::Parsed;
use crate::types::OutlineKind;

/// A field or a method of the type that holds a definition.
#[derive(Debug, Clone)]
pub struct ResolvedSibling {
    /// The name it is declared with.
    pub name: String,
    is_method: bool,
    /// Its declaration as far as its body or its value, or its name when it
    /// has no header.
    pub signature: String,
    /// The lines of its definition.
    pub lines: LineRange,
}

/// The members of its own type that the definition `name` on `line` of
/// `parsed` reaches in the lines of `range`, methods first, then by name:
/// those the file holds, wherever they stand in it. Empty when nothing owns
/// the definition.
#[must_use]
pub fn resolve_siblings(
    parsed: &Parsed,
    name: &str,
    line: u32,
    range: LineRange,
) -> Vec<ResolvedSibling> {
    let (lines, lang) = (parsed.lines(), parsed.lang());
    let member = definition_at(parsed.root(), &lines, lang, line, name);
    let owner = member.and_then(|member| Some((member, definition_owner(member, &lines, lang)?)));
    let Some((member, owner)) = owner else {
        return Vec::new();
    };
    let mut wanted = references(parsed, member, range);
    let mut found = Vec::new();
    for node in nodes(parsed.root()) {
        if wanted.is_empty() {
            break;
        }
        let Some(definition) = spec(lang).defines.read(node, &lines, Reader::Search) else {
            continue;
        };
        let defined = definition.names().map(|name| name.text.as_str());
        let named: Vec<&str> = defined.filter(|name| wanted.contains(name)).collect();
        if named.is_empty()
            || definition.is_local(&lines)
            || definition_owner(node, &lines, lang).as_ref() != Some(&owner)
        {
            continue;
        }
        wanted.retain(|name| !named.contains(name));
        found.extend(
            named
                .iter()
                .map(|name| sibling(name, node, &definition, parsed, &lines)),
        );
    }
    found.sort_by(|a, b| (!a.is_method, &a.name).cmp(&(!b.is_method, &b.name)));
    found
}

/// The member `name` that `definition`, the node `node`, declares.
fn sibling(
    name: &str,
    node: Node,
    definition: &Definition,
    parsed: &Parsed,
    lines: &[&str],
) -> ResolvedSibling {
    let rules = &spec(parsed.lang()).entries;
    // An outline lists no field, whose header is a property's.
    let kind = definition.outlined().unwrap_or(OutlineKind::Property);
    let header_end = (rules.header_end)(node, kind, rules.bodies, lines);
    let signature = header_end.map(|end| (rules.signature)(node, end, lines));
    ResolvedSibling {
        name: name.to_owned(),
        is_method: kind == OutlineKind::Function,
        signature: signature.unwrap_or_else(|| name.to_owned()),
        lines: lines_of(node),
    }
}

/// The names of the members that the lines of `range` in `member` reach
/// through the language's own object, each once.
fn references<'t>(parsed: &'t Parsed, member: Node, range: LineRange) -> Vec<&'t str> {
    let lang = parsed.lang();
    let (Some(grammar), Some(rules)) = (outline_language(lang), &spec(lang).siblings) else {
        return Vec::new();
    };
    let Some(query) = compiled_query(&grammar, rules.query) else {
        return Vec::new();
    };
    let Some(ref_idx) = query.capture_index_for_name("ref") else {
        return Vec::new();
    };
    // Where the query captures the `@obj` a member is accessed on, only the
    // language's own object counts: `self.x`, not `other.x`.
    let own = match rules.own {
        OwnObject::InQuery => None,
        OwnObject::Named(name) => Some(name),
        OwnObject::Receiver(name) => match name(member) {
            // A method can leave its receiver without a name.
            None => return Vec::new(),
            Some(receiver) => Some(&parsed.text()[receiver.byte_range()]),
        },
    };
    let obj_idx = query.capture_index_for_name("obj");

    let text = |node: Node| &parsed.text()[node.byte_range()];
    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(query, member, parsed.text().as_bytes());
    let mut names = Vec::new();
    while let Some(m) = matches.next() {
        if let (Some(own), Some(obj_idx)) = (own, obj_idx) {
            let mut objects = m.captures().iter().filter(|c| c.index == obj_idx);
            if !objects.any(|c| text(c.node) == own) {
                continue;
            }
        }
        let refs = m.captures().iter().filter(|c| c.index == ref_idx);
        names.extend(
            refs.filter(|c| range.holds(line_of(c.node)))
                .map(|c| text(c.node)),
        );
    }
    names.sort_unstable();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outline::outline_entries;
    use crate::types::Lang;

    /// The siblings of the method `method` in `src`, found as a search hit
    /// finds them: by the method's name, first line and range.
    fn siblings(src: &str, lang: Lang, method: &str) -> Vec<ResolvedSibling> {
        let parsed = Parsed::new(src.to_owned(), lang).unwrap();
        let entries = outline_entries(&parsed);
        let def = entries
            .iter()
            .flat_map(|e| std::iter::once(e).chain(&e.children))
            .find(|e| e.name == method)
            .unwrap();
        resolve_siblings(&parsed, method, def.start_line, def.lines())
    }

    fn siblings_of(src: &str, lang: Lang, method: &str) -> Vec<String> {
        let siblings = siblings(src, lang, method).into_iter();
        siblings.map(|s| s.name).collect()
    }

    /// The members stand in a struct, in another `impl` of it, or in a class,
    /// and only those on the method's own object count.
    #[test]
    fn siblings_are_the_own_members_a_method_uses_in_each_language() {
        let cases = [
            (
                Lang::Rust,
                "struct S { a: u32, b: u32 }\nimpl S {\n    fn helper(&self) {}\n}\nimpl Run for S {\n    fn run(&self, other: S) {\n        self.a;\n        self.helper();\n        other.b;\n    }\n}\n",
                &["helper", "a"][..],
            ),
            (
                Lang::Go,
                "package p\n\ntype T struct{ a int }\n\ntype S struct {\n\ta int\n\tb int\n}\n\nfunc (t *T) Open() {}\n\nfunc (s *S) run(o *S) {\n\ts.step()\n\ts.a = o.b\n}\n\nfunc (s *S) step() {}\n",
                &["step", "a"],
            ),
            (
                Lang::TypeScript,
                "class S {\n  a = 1;\n  b = 2;\n  run(other: S) {\n    this.step(this.a, other.b);\n  }\n  step() {}\n}\n",
                &["step", "a"],
            ),
            (
                Lang::JavaScript,
                "class S {\n  #a = 1;\n  #b = 2;\n  run(other) {\n    this.#step(this.#a, other.#b);\n  }\n  #step() {}\n}\n",
                &["#step", "#a"],
            ),
            (
                Lang::Java,
                "class S {\n  private int a;\n  int b;\n  void run(S other) {\n    this.step(this.a, other.b);\n  }\n  void step() {}\n}\n",
                &["step", "a"],
            ),
            (
                Lang::Python,
                "class S:\n    a = 1\n    b = 2\n    def run(self, other):\n        self.step(self.a)\n        other.b\n\n    def step(self):\n        pass\n",
                &["step", "a"],
            ),
            // `this` is no keyword to the Scala grammar, so the rule compares it.
            (
                Lang::Scala,
                "class S {\n  val a = 1\n  val b = 2\n  def run(other: S): Unit = {\n    this.step(this.a)\n    other.b\n  }\n\n  def step(): Unit = {}\n}\n",
                &["step", "a"],
            ),
            (
                Lang::Swift,
                "class S {\n  var a = 1\n  var b = 2\n  func run(other: S) {\n    self.step(self.a)\n    other.b\n  }\n  func step() {}\n}\n",
                &["step", "a"],
            ),
            (
                Lang::CSharp,
                "class S {\n  int a;\n  int b;\n  void run(S other) {\n    this.step(this.a, other.b);\n  }\n  void step() {}\n}\n",
                &["step", "a"],
            ),
            (
                Lang::Php,
                "<?php\nclass S {\n  private int $a = 1;\n  public $b;\n  function run(S $other) {\n    $this->step($this->a, $other->b);\n  }\n  function step() {}\n}\n",
                &["step", "a"],
            ),
            (
                Lang::Cpp,
                "class S {\n  int a = 1;\n  int b;\n  void run(S* other) {\n    this->step(this->a, other->b);\n  }\n  void step(int x, int y) {}\n};\n",
                &["step", "a"],
            ),
            (
                Lang::Kotlin,
                "class S {\n  val a = 1\n  val b = 2\n  fun run(other: S) {\n    this.step(this.a, other.b)\n  }\n  fun step(x: Int, y: Int) {}\n}\n",
                &["step", "a"],
            ),
        ];
        for (lang, src, expected) in cases {
            assert_eq!(siblings_of(src, lang, "run"), expected, "{lang:?}");
        }
        for lang in Lang::ALL
            .iter()
            .filter(|lang| spec(**lang).siblings.is_some())
        {
            let is_shared = *lang == Lang::Tsx;
            let is_tried = cases.iter().any(|(tried, ..)| tried == lang);
            assert!(is_tried || is_shared, "no case for {lang:?}");
        }
    }

    #[test]
    fn a_top_level_function_has_no_siblings() {
        let src = "fn free() -> u32 {\n    1\n}\n\nstruct S;\n\nimpl S {\n    fn m(&self) -> u32 {\n        free()\n    }\n}\n";
        assert_eq!(siblings_of(src, Lang::Rust, "free"), Vec::<String>::new());
    }

    #[test]
    fn a_method_resolves_against_its_own_type_only() {
        let src = "struct A;\nstruct B;\n\nimpl A {\n    fn shared(&self) {}\n}\n\nimpl B {\n    fn run(&self) {\n        self.shared();\n    }\n}\n";
        assert_eq!(siblings_of(src, Lang::Rust, "run"), Vec::<String>::new());
    }

    /// A field shows its type, and a method its header, each with its lines.
    #[test]
    fn a_sibling_says_how_it_is_declared_and_where() {
        let src = "struct S {\n    /// Kept.\n    a: Vec<u32>,\n}\nimpl S {\n    fn run(&self) {\n        self.step(self.a);\n    }\n    fn step(\n        &self,\n    ) -> u8 {\n        1\n    }\n}\n";
        let siblings = siblings(src, Lang::Rust, "run");
        let shown: Vec<_> = siblings
            .iter()
            .map(|s| (s.signature.as_str(), s.lines.first(), s.lines.last()))
            .collect();
        assert_eq!(
            shown,
            [("fn step(&self) -> u8", 9, 13), ("a: Vec<u32>", 3, 3)]
        );
    }

    /// Methods come first, each kind by name, and none is left out: the
    /// footer counts what it does not show.
    #[test]
    fn siblings_are_methods_first_and_then_by_name() {
        let src = "class S {\n  z = 1;\n  run() {\n    this.zeta(this.z, this.gone);\n    this.mid();\n    this.alpha();\n    this.b();\n    this.c();\n    this.d();\n    this.e();\n    this.f();\n  }\n  zeta() {}\n  mid() {}\n  alpha() {}\n  b() {}\n  c() {}\n  d() {}\n  e() {}\n  f() {}\n}\n";
        assert_eq!(
            siblings_of(src, Lang::TypeScript, "run"),
            ["alpha", "b", "c", "d", "e", "f", "mid", "zeta", "z"]
        );
    }
}
