//! The names each language's calls give, and the definitions they are tied
//! to.

use super::*;
use crate::parsed::parse;
use crate::types::Lang;

/// The names called on the lines of `range`, or in all of `parsed`.
fn extract_callee_names(parsed: &Parsed, range: Option<LineRange>) -> Vec<String> {
    let last = parsed.lines().len() as u32 + 1;
    let calls = calls(
        parsed,
        range.unwrap_or_else(|| LineRange::new(1, last).unwrap()),
    );
    let mut names: Vec<String> = calls.iter().map(|call| call.name.to_owned()).collect();
    names.dedup();
    names
}

/// [`callees_of`] the function `run`.
fn callees_of_run(files: &[(&str, &str)]) -> Vec<String> {
    callees_of("run", files)
}

/// The callees of `function` in the first of `files`, a row each as
/// `name file:line`, with those found by name marked, then how many names
/// are left out, and the names nothing defines.
fn callees_of(function: &str, files: &[(&str, &str)]) -> Vec<String> {
    fn lines_of(function: &str, entries: &[OutlineEntry]) -> Option<LineRange> {
        entries.iter().find_map(|entry| {
            if entry.name == function {
                Some(entry.lines())
            } else {
                lines_of(function, &entry.children)
            }
        })
    }
    let tmp = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let path = tmp.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let path = tmp.path().join(files[0].0);
    let source = read_code(&path).unwrap();
    let lines = lines_of(function, &outline_entries(&source)).unwrap();
    let callees = resolve_callees(&path, &source, lines, &BloomFilterCache::new());
    let rows = callees.resolved.iter().map(|row| {
        let file = row.file.strip_prefix(tmp.path()).unwrap();
        let file = file.to_str().unwrap().replace('\\', "/");
        let mark = if row.by_name { " by name" } else { "" };
        format!("{} {file}:{}{mark}", row.name, row.lines.first())
    });
    let left_out = callees.by_name_only;
    let left_out = (left_out > 0).then(|| format!("{left_out} left out"));
    let unresolved = callees.unresolved.iter();
    let unresolved = unresolved.map(|name| format!("{name} extern"));
    rows.chain(left_out).chain(unresolved).collect()
}

/// `c.writer.Header().Set()` and `engine.pool.Get()` are on values of no
/// type here (#514), which only their marks can say: one type that the file
/// names has members of the names.
#[test]
fn a_go_call_is_tied_to_what_it_can_mean() {
    let files = [
        (
            "engine.go",
            r#"package shop

import (
	"net/http"

	"example.com/shop/tax"
)

type Engine struct{ pool sync.Pool }

func (engine *Engine) run(w http.ResponseWriter) {
	c := engine.pool.Get().(*Context)
	c.writer.Header().Set("Allow", "GET")
	c.reset()
	engine.serve(c)
	engine.close()
	helper(tax.Rate())
	http.Error(w)
}

func (engine *Engine) serve(c *Context) {}
func serve() {}
"#,
        ),
        (
            "context.go",
            "package shop\n\ntype Context struct{}\n\nfunc (c *Context) Set(k, v any) {}\nfunc (c *Context) Get(k any) any { return nil }\nfunc (c *Context) reset() {}\nfunc (c *Context) Error() {}\nfunc (c *Context) Rate() {}\nfunc (c *Context) helper() {}\n",
        ),
        (
            "params.go",
            "package shop\n\nfunc (p Params) Get(k string) string { return \"\" }\nfunc (p Params) Set(k string) {}\nfunc (e *Engine) close() {}\nfunc close() {}\nfunc helper(rate int) {}\ntype Context_ struct{}\ntype Params []string\n",
        ),
        (
            "other_test.go",
            "package shop\n\nfunc helper(rate int) {}\n",
        ),
        ("go.mod", "module example.com/shop\n"),
        (
            "tax/tax.go",
            "package tax\n\nfunc Rate() int { return 1 }\n",
        ),
    ];
    assert_eq!(
        callees_of_run(&files),
        [
            "serve engine.go:21",
            "Rate tax/tax.go:3",
            "close params.go:5",
            "helper params.go:7",
            "Set context.go:5 by name",
            "Get context.go:6 by name",
            "reset context.go:7 by name",
            "Error extern",
            "Header extern"
        ]
    );
}

#[test]
fn go_dereferenced_value_indexes_do_not_name_callees() {
    let source = r"package main

func run(fns []func(), slots []*int) {
    fns[*new(int)]()
    fns[*slots[0]]()
    f[*int]()
}
";
    let parsed = Parsed::new(source.to_owned(), Lang::Go).unwrap();
    assert_eq!(extract_callee_names(&parsed, None), ["f", "new"]);
}

/// `other.rs`, which the file declares, defines a function for the macro
/// `format!` and for `Vec::new` and `all.len()` (#314).
#[test]
fn a_rust_call_is_tied_to_what_it_can_mean() {
    let files = [
        (
            "src/main.rs",
            r#"mod other;
mod shop;
use other::weigh;
use shop::{pay, Till};
struct App;
impl App {
    fn run(&self, till: Till) {
        let all: Vec<String> = Vec::new();
        format!("{}", all.len());
        self.start(weigh());
        Self::new();
        start();
        shop::close(Till::open());
        till.ring();
        crate::other::tax();
        std::mem::drop(till);
        all.push(1);
        pay();
        ring!();
    }
    fn start(&self) {}
    fn new() {}
}
fn start() {}
macro_rules! ring { () => {} }
"#,
        ),
        (
            "src/other.rs",
            "pub fn format() {}\npub fn len() {}\npub fn new() {}\npub fn drop() {}\npub fn weigh() {}\npub fn tax() {}\npub struct Stack;\nimpl Stack {\n    fn push(&self) {}\n    fn new() {}\n}\n",
        ),
        (
            "src/shop.rs",
            "pub struct Till;\nimpl Till {\n    pub fn open() {}\n    pub fn ring(&self) {}\n    fn pay() {}\n}\npub fn close() {}\npub fn open() {}\npub fn pay() {}\nstruct Heap;\nimpl Heap {\n    fn push(&self) {}\n}\n",
        ),
    ];
    assert_eq!(
        callees_of_run(&files),
        [
            "start src/main.rs:21",
            "new src/main.rs:22",
            "start src/main.rs:24",
            "ring src/main.rs:25",
            "weigh src/other.rs:5",
            "tax src/other.rs:6",
            "open src/shop.rs:3",
            "close src/shop.rs:7",
            "pay src/shop.rs:9",
            "ring src/shop.rs:4 by name",
            "1 left out",
            "drop extern",
            "format extern",
            "len extern"
        ]
    );
}

#[test]
fn a_python_call_is_tied_to_what_it_can_mean() {
    let files = [
        (
            "main.py",
            r"import json
import view
from lib import Till, weigh as size
from shop import pay

class App(Base):
    def run(self, till: Till):
        self.start(size())
        self.stop()
        super().run()
        view.render(Till.open())
        till.ring()
        json.dumps(till)
        pay()
        start()
        print(till.name.get())
        till.send()

    def start(self): pass

class Base:
    def run(self): pass
    def stop(self): pass

def start(): pass
",
        ),
        (
            "view.py",
            "def render(): pass\ndef print(): pass\ndef dumps(): pass\ndef get(): pass\n",
        ),
        (
            "shop.py",
            "class Shop:\n    def pay(self): pass\n    def send(self): pass\n\ndef pay(): pass\ndef open(): pass\n",
        ),
        (
            "lib/__init__.py",
            "from .drawer import Till\nfrom .scale import weigh\n",
        ),
        (
            "lib/drawer.py",
            "class Till:\n    def open(): pass\n    def ring(self): pass\n",
        ),
        (
            "lib/scale.py",
            "class Scale:\n    def weigh(self): pass\n    def send(self): pass\n\ndef weigh(): pass\n",
        ),
    ];
    assert_eq!(
        callees_of_run(&files),
        [
            "start main.py:19",
            "start main.py:25",
            "render view.py:1",
            "open lib/drawer.py:2",
            "size lib/scale.py:5",
            "pay shop.py:5",
            "run main.py:22 by name",
            "stop main.py:23 by name",
            "send shop.py:3 by name",
            "dumps extern",
            "get extern",
            "print extern",
            "ring extern",
            "super extern"
        ]
    );
}

#[test]
fn a_typescript_call_is_tied_to_what_it_can_mean() {
    let files = [
        (
            "main.ts",
            r#"import * as view from "./view";
import { Till, weigh as size } from "./lib";
import { readFile } from "node:fs";

class App {
  run(till: Till) {
    this.start(size());
    view.render(Till.open());
    till.ring();
    readFile();
    start();
    JSON.stringify(till);
    log.send();
  }
  start() {}
}
function start() {}
"#,
        ),
        (
            "view.ts",
            "export function render() {}\nexport function readFile() {}\nexport function stringify() {}\nclass Mail { send() {} }\n",
        ),
        (
            "lib/index.ts",
            "export { Till } from \"./till\";\nexport * from \"./scale\";\n",
        ),
        (
            "lib/till.ts",
            "export class Till {\n  static open() {}\n  ring() {}\n}\n",
        ),
        (
            "lib/scale.ts",
            "class Scale { weigh() {} }\nexport function weigh() {}\n",
        ),
    ];
    assert_eq!(
        callees_of_run(&files),
        [
            "start main.ts:15",
            "start main.ts:17",
            "render view.ts:1",
            "open lib/till.ts:2",
            "size lib/scale.ts:2",
            "send view.ts:4 by name",
            "readFile extern",
            "ring extern",
            "stringify extern"
        ]
    );
}

#[test]
fn a_java_call_is_tied_to_what_it_can_mean() {
    let files = [(
        "App.java",
        r"import java.util.Objects;

class App {
  void run(Till till, App other) {
    start();
    this.stop();
    App.make();
    Objects.hash(till);
    till.ring();
    other.stop();
    till.items.size();
    till.start();
    new Till().ring();
  }
  void start() {}
  void stop() {}
  static void make() {}
}
class Till {
  void ring() {}
  void hash() {}
  void start() {}
  void size() {}
}
class Shop {
  int size() { return 0; }
}
",
    )];
    assert_eq!(
        callees_of_run(&files),
        [
            "start App.java:15",
            "stop App.java:16",
            "make App.java:17",
            "Till App.java:19",
            "ring App.java:20 by name",
            "1 left out",
            "hash extern"
        ]
    );
}

/// An object's member is called through the object's name or `this`.
#[test]
fn a_javascript_call_is_tied_to_the_object_it_is_written_on() {
    let files = [
        (
            "res.js",
            r#"var app = require("./app");
var res = {};
res.run = function run() {
  this.send();
  app.init();
  this.app.get();
  names.slice();
};
res.send = function () {};
res.get = function () {};
var slice = Array.prototype.slice;
"#,
        ),
        (
            "app.js",
            "var app = module.exports = {};\napp.init = function () {};\n",
        ),
    ];
    assert_eq!(
        callees_of_run(&files),
        [
            "send res.js:9",
            "init app.js:2",
            "get extern",
            "slice extern"
        ]
    );
}

/// Kotlin and C# define functions outside the type they are called on.
#[test]
fn an_extension_is_called_on_the_type_it_extends() {
    let kotlin = [(
        "Main.kt",
        r"class Till {
    fun ring() {}
}

fun run(path: Path, till: Till) {
    path.open()
    till.ring()
    path.weigh()
    close()
}
fun Path.open() {}
fun Path.close() {}
fun close() {}
fun weigh() {}
",
    )];
    assert_eq!(
        callees_of_run(&kotlin),
        [
            "close Main.kt:13",
            "ring Main.kt:2 by name",
            "open Main.kt:11 by name",
            "weigh extern"
        ]
    );
    let csharp = [(
        "Main.cs",
        "static class Paths {\n  static void run(Path path) {\n    path.Open();\n    Close(path);\n    path.Weigh();\n  }\n  static void Open(this Path path) {}\n  static void Close(Path path) {}\n  static void Weigh(Path path) {}\n}\n",
    )];
    assert_eq!(
        callees_of_run(&csharp),
        ["Close Main.cs:8", "Open Main.cs:7 by name", "1 left out"]
    );
}

/// `super` and `self` start at the module around the call, which a file can
/// hold as well as be.
#[test]
fn a_path_from_the_module_around_the_call_stays_in_the_file() {
    let files = [(
        "till.rs",
        "fn open() {}\nstruct Till;\nimpl Till {\n    fn new() -> Till { Till }\n}\nmod tests {\n    fn open() {}\n    fn run() {\n        super::open();\n        super::Till::new();\n        self::open();\n        super::super::shut();\n        super::tests::open();\n        super::ring();\n    }\n    fn ring() {}\n}\nfn shut() {}\n",
    )];
    assert_eq!(
        callees_of_run(&files),
        [
            "open till.rs:1",
            "new till.rs:4",
            "open till.rs:7",
            "ring extern",
            "shut extern"
        ]
    );
}

/// The object around an inner class is called by the name of its type.
#[test]
fn an_outer_object_is_of_the_type_it_names() {
    let java = "class Till {\n  Bell run() {\n    return new Bell() {\n      public void ring() { Till.this.ring(); }\n    };\n  }\n  void ring() {}\n}\n";
    let kotlin = "class Till {\n    fun run(): Bell = object : Bell {\n        override fun ring() = this@Till.ring()\n    }\n    fun ring() {}\n}\n";
    assert_eq!(
        callees_of_run(&[("Till.java", java)]),
        ["ring Till.java:7", "Bell extern"]
    );
    assert_eq!(callees_of_run(&[("Till.kt", kotlin)]), ["ring Till.kt:5"]);
}

/// What a derived type does, the other types of its base do too, so its
/// name has to stand around the call. Python writes no types for its
/// values, so there a missing name says nothing.
#[test]
fn a_member_of_a_derived_type_is_a_row_where_the_code_names_the_type() {
    let sources = [
        (
            "App.java",
            "class App {\n  void run(Shape shape) {\n    shape.draw();\n  }\n  void test() {\n    Shape shape = new Disc();\n    shape.draw();\n  }\n}\nclass Disc extends Shape {\n  void draw() {}\n}\n",
            ["1 left out", "Disc App.java:10, draw App.java:11 by name"],
        ),
        (
            "App.cs",
            "class App {\n  void run(IShape shape) {\n    shape.Draw();\n  }\n  void test() {\n    IShape shape = new Disc();\n    shape.Draw();\n  }\n}\nclass Disc : IShape {\n  void Draw() {}\n}\n",
            ["1 left out", "Disc App.cs:10, Draw App.cs:11 by name"],
        ),
        (
            "main.rs",
            "use shapes::Shape;\nfn run(shape: &dyn Shape) {\n    shape.draw();\n}\nfn test() {\n    let shape = Disc;\n    shape.draw();\n}\nstruct Disc;\nimpl Shape for Disc {\n    fn draw(&self) {}\n}\n",
            ["1 left out", "draw main.rs:11 by name"],
        ),
        (
            "main.ts",
            "function run(shape: Shape) {\n  shape.draw();\n}\nfunction test() {\n  const shape = new Disc();\n  shape.draw();\n}\nclass Disc extends Shape {\n  draw() {}\n}\n",
            ["1 left out", "Disc main.ts:8, draw main.ts:9 by name"],
        ),
        (
            "main.py",
            "def run(shape):\n    shape.draw()\n\ndef test():\n    shape = Disc()\n    shape.draw()\n\nclass Disc(Shape):\n    def draw(self):\n        pass\n",
            [
                "draw main.py:9 by name",
                "Disc main.py:8, draw main.py:9 by name",
            ],
        ),
    ];
    for (file, source, expected) in sources {
        let of = |name| callees_of(name, &[(file, source)]).join(", ");
        assert_eq!([of("run"), of("test")], expected, "{file}");
    }
}

/// Nothing shows that a macro opened a namespace around `format`.
#[test]
fn a_cpp_call_by_a_namespace_finds_what_a_macro_puts_there() {
    let files = [
        (
            "main.cc",
            "#include \"fmt.h\"\nvoid run() {\n  fmt::format(1);\n  detail::grow();\n  detail::write();\n  std::sort();\n}\n",
        ),
        (
            "fmt.h",
            "BEGIN_NAMESPACE\nvoid format(int n) {}\nnamespace detail {\nvoid grow() {}\nstruct Buffer {\n  void write() {}\n  void sort() {}\n};\n}\nEND_NAMESPACE\n",
        ),
    ];
    assert_eq!(
        callees_of_run(&files),
        [
            "grow fmt.h:4",
            "format fmt.h:1 by name",
            "sort extern",
            "write extern"
        ]
    );
}

/// Nothing shows that a macro opened a class around `grow`, and what is
/// called on `this` is always a member of one. On another value it is not
/// said to be the member.
#[test]
fn a_cpp_call_on_this_finds_a_member_whose_class_a_macro_hides() {
    let files = [
        (
            "main.cc",
            "#include \"buffer.h\"\nclass Memory : public Buffer {\n  void run() {\n    this->grow(1);\n    other.shrink(1);\n  }\n};\n",
        ),
        (
            "buffer.h",
            "BEGIN_CLASS(Buffer)\nvoid grow(int n) {}\nvoid shrink(int n) {}\nEND_CLASS\n",
        ),
    ];
    assert_eq!(
        callees_of_run(&files),
        ["grow buffer.h:1 by name", "shrink extern"]
    );
}

/// Of definitions that a call can mean alike, the first is the row, and
/// of the modules around a call the nearest holds what it means.
#[test]
fn the_nearest_and_then_the_first_definition_is_the_row() {
    let files = [(
        "lib.rs",
        "mod a {\n    fn run() {\n        open();\n        shut();\n        weigh();\n    }\n    #[cfg(unix)]\n    fn open() {}\n    #[cfg(windows)]\n    fn open() {}\n}\nfn open() {}\nfn shut() {}\nmod b {\n    fn weigh() {}\n}\n",
    )];
    assert_eq!(
        callees_of_run(&files),
        ["open lib.rs:8", "shut lib.rs:13", "weigh extern"]
    );
}

/// A call runs a body: a name an interface declares and a class defines
/// resolves to the class's method, though the interface comes first. A
/// name only declared resolves to its declaration.
#[test]
fn a_callee_resolves_to_a_body_before_a_declaration() {
    let ts = "interface Store {
  save(): void;
}
interface Log {
  write(): void;
}
class Mem implements Store {
  save(): void {}
}
function run(s: Store, l: Log) {
  s.save();
  l.write();
}
";
    let ts = parse(ts, Lang::TypeScript);
    let bloom = BloomFilterCache::new();
    let callees = resolve_callees(
        Path::new("store.ts"),
        &ts,
        LineRange::new(10, 13).unwrap(),
        &bloom,
    );
    let resolved: Vec<(String, u32)> = callees
        .resolved
        .into_iter()
        .map(|c| (c.name, c.lines.first()))
        .collect();
    assert_eq!(
        resolved,
        [("write".to_string(), 5), ("save".to_string(), 8)]
    );
}

#[test]
fn extract_kotlin_callee_names() {
    let kotlin = r#"fun example() {
    println("hello")
    val x = listOf(1, 2, 3)
    x.forEach { it.toString() }
}
"#;
    let names = extract_callee_names(&parse(kotlin, crate::types::Lang::Kotlin), None);

    assert!(
        names.contains(&"println".to_string()),
        "expected println, got: {names:?}"
    );
    assert!(
        names.contains(&"listOf".to_string()),
        "expected listOf, got: {names:?}"
    );
    assert!(
        names.contains(&"forEach".to_string()),
        "expected forEach, got: {names:?}"
    );
    assert!(
        names.contains(&"toString".to_string()),
        "expected toString, got: {names:?}"
    );
}

/// tree-sitter parses a macro invocation's arguments as a `token_tree` of
/// raw tokens, so `alpha` has no `call_expression` node. The three names
/// that must NOT appear pin the two halves that keep the pattern honest:
/// `beta` needs `callee_filter` (only an anonymous comma stands between it
/// and the tuple), `idx` and `Lit` need the `"("` child, their trees being
/// `[..]` and `{..}`.
#[test]
fn extract_rust_callee_names_inside_macro_arguments() {
    let rust = r#"fn uses(v: u32, out: &mut String) {
    let _ = write!(out, "{}", alpha(1));
    assert_eq!(beta, (1, 2));
    println!("{:?}", idx[1]);
    let _ = vec![Lit { a: 1 }];
    gamma(v);
}
"#;
    let names = extract_callee_names(&parse(rust, Lang::Rust), None);

    assert!(
        names.contains(&"alpha".to_string()),
        "expected alpha called inside a macro argument, got: {names:?}"
    );
    assert!(
        names.contains(&"gamma".to_string()),
        "plain calls must still be found, got: {names:?}"
    );
    assert!(
        !names.contains(&"beta".to_string()),
        "a bare token before a tuple is not a call, got: {names:?}"
    );
    assert!(
        !names.contains(&"idx".to_string()),
        "indexing is not a call, got: {names:?}"
    );
    assert!(
        !names.contains(&"Lit".to_string()),
        "a braced literal is not a call, got: {names:?}"
    );
}

/// A call that passes type arguments calls its function as plainly as one
/// without them (#444), and a generic function named without a call
/// (`held`) is a value, not a callee. Go's `fns[0]()` calls an element of
/// `fns`, not `fns`.
#[test]
fn calls_with_type_arguments_are_callees() {
    for (lang, source, want) in [
        (
            Lang::Rust,
            "fn run(b: L) { fzz::<u8>(); b.gzz::<u8>(); L::make::<u8>(); let f = held::<u8>; }",
            &["fzz", "gzz", "make"][..],
        ),
        (
            Lang::Go,
            "package main\nfunc run() { fzz[int](); pkg.Gzz[int](1); fns[0](); f := held[int] }",
            &["Gzz", "fzz"],
        ),
        (
            Lang::CSharp,
            "class L { void Run(L b) { Fzz<int>(); b.Gzz<int>(); b?.Hzz(); System.Action f = Held; } }",
            &["Fzz", "Gzz", "Hzz"],
        ),
        (
            Lang::Scala,
            "object M { def run() = { fzz[Int](); o.gzz[Int](); val f = held } }",
            &["fzz", "gzz"],
        ),
    ] {
        assert_eq!(
            extract_callee_names(&parse(source, lang), None),
            want,
            "{lang:?}"
        );
    }
}

/// A definition's head is a `call` node to tree-sitter-elixir, so the
/// function a range defines once counted among the functions it calls
/// (#377). A recursive call in the body still counts.
#[test]
fn an_elixir_definition_head_is_not_its_own_callee() {
    let elixir = "defmodule M do\n\
                  \x20 def run(x) when is_map(x) do\n\
                  \x20   x |> build() |> run()\n\
                  \x20 end\n\
                  \x20 def build(x), do: x\n\
                  end\n";
    assert_eq!(
        extract_callee_names(&parse(elixir, Lang::Elixir), LineRange::new(2, 4)),
        ["build", "is_map", "run"]
    );
    assert_eq!(
        extract_callee_names(&parse(elixir, Lang::Elixir), LineRange::new(5, 5)),
        Vec::<String>::new()
    );
}

/// An attribute's argument list is a `token_tree` as well, and the
/// expressions in one do run — thiserror compiles `#[error(..)]` arguments
/// into `Display`. Reaching them is deliberate; the cost is that `cfg`
/// predicates, which are not calls, have the same shape.
#[test]
fn extract_rust_callee_names_inside_attribute_arguments() {
    let rust = r#"#[derive(Debug)]
#[cfg(not(any(unix, windows)))]
#[error("{}: {reason}", path.display())]
struct Failure;
"#;
    let names = extract_callee_names(&parse(rust, Lang::Rust), None);

    assert!(
        names.contains(&"display".to_string()),
        "an expression inside an attribute is a real call, got: {names:?}"
    );
}

#[test]
fn extract_php_callee_names() {
    let php = r"<?php
function run($svc): void {
    local_helper();
    Foo\Bar::staticCall();
    $svc->methodCall();
    $svc?->nullableCall();
}
";

    let names = extract_callee_names(&parse(php, Lang::Php), None);

    assert!(names.contains(&"local_helper".to_string()));
    assert!(names.contains(&"staticCall".to_string()));
    assert!(names.contains(&"methodCall".to_string()));
    assert!(names.contains(&"nullableCall".to_string()));
}

#[test]
fn extract_elixir_callee_names() {
    let elixir = r#"defmodule Example do
  def run(conn) do
    result = query(conn, "SELECT 1")
    Enum.map(result, &to_string/1)
    IO.puts("done")
    local_func()
  end
end
"#;
    let names = extract_callee_names(&parse(elixir, Lang::Elixir), None);

    assert!(
        names.contains(&"query".to_string()),
        "expected query, got: {names:?}"
    );
    assert!(
        names.contains(&"map".to_string()),
        "expected map (from Enum.map), got: {names:?}"
    );
    assert!(
        names.contains(&"puts".to_string()),
        "expected puts (from IO.puts), got: {names:?}"
    );
    assert!(
        names.contains(&"local_func".to_string()),
        "expected local_func, got: {names:?}"
    );

    // Definition keywords must NOT appear as callees
    assert!(
        !names.contains(&"def".to_string()),
        "definition keyword 'def' should be filtered, got: {names:?}"
    );
    assert!(
        !names.contains(&"defmodule".to_string()),
        "definition keyword 'defmodule' should be filtered, got: {names:?}"
    );
}

/// What defines something or names a module in Elixir is a `call` too,
/// and no callee of the code around it.
#[test]
fn an_elixir_keyword_is_not_a_callee() {
    let elixir = "defmodule A do\n  use B\n  import C\n  alias D.E\n  require F\n  defoverridable run: 1\n  defstruct [:a]\n  setup()\nend\n";
    let names = extract_callee_names(&parse(elixir, Lang::Elixir), None);
    assert_eq!(names, ["setup"]);
}

/// A Go file reaches the functions of the other files of its directory
/// without an import. The package is not built from its tests, nor from
/// a file of another kind or one the go tool ignores.
#[test]
fn go_callees_are_found_in_the_files_the_package_is_built_from() {
    let tmp = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| std::fs::write(tmp.path().join(name), text).unwrap();
    let source = "package p\n\nfunc run() {\n\tbuilt()\n\ttested()\n\tnoted()\n\tidle()\n}\n";
    write("a.go", source);
    write("b.go", "package p\n\nfunc built() {}\n");
    write("b_test.go", "package p\n\nfunc tested() {}\n");
    write("b.txt", "package p\n\nfunc noted() {}\n");
    write("_b.go", "package p\n\nfunc idle() {}\n");
    let parsed = parse(source, Lang::Go);
    let bloom = BloomFilterCache::new();
    let found = resolve_callees(
        &tmp.path().join("a.go"),
        &parsed,
        LineRange::new(1, 8).unwrap(),
        &bloom,
    );
    let built: Vec<&str> = found.resolved.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(built, ["built"]);
    assert_eq!(found.unresolved, ["idle", "noted", "tested"]);
}

#[test]
fn extract_elixir_callee_names_pipes() {
    let elixir = r#"defmodule Pipes do
  def run(conn) do
    conn
    |> prepare("sql")
    |> execute()
    |> Enum.map(&transform/1)
  end
end
"#;
    let names = extract_callee_names(&parse(elixir, Lang::Elixir), None);

    // Pipe targets are regular call nodes — the callee query should find them
    assert!(
        names.contains(&"prepare".to_string()),
        "expected prepare from pipe, got: {names:?}"
    );
    assert!(
        names.contains(&"execute".to_string()),
        "expected execute from pipe, got: {names:?}"
    );
    assert!(
        names.contains(&"map".to_string()),
        "expected map from Enum.map pipe, got: {names:?}"
    );
}

/// A bare Ruby name calls a method unless something earlier in its scope
/// binds it, in any of the ways Ruby binds a local. A block's own
/// bindings end with the block, a name read before its assignment is
/// still a call, and a block's implicit `it` and `_1` are not (#376).
#[test]
fn extract_ruby_callee_names_without_parentheses() {
    let ruby = r"def report(rows, limit = page_size, *rest, key:, **opts, &blk)
  title = heading
  rows.each { |row; seen| seen = row; format row }
  fmt = ->(cell) { cell.to_s + suffix }
  first, (second, third) = rows
  begin
    risky
  rescue => error
    log error
  end
  for item in rows do item end
  case rows
  in [head, *tail] then head
  in {name:} then name
  in Integer => count then count
  end
  rows => {size:}
  total = total
  rows.map { it.to_s + _1 }
  it
  [title, limit, rest, key, opts, blk, fmt, first, second, third, tail, size, seen, row, cell, later]
  later = 1
end
";
    assert_eq!(
        extract_callee_names(&parse(ruby, Lang::Ruby), None),
        [
            "cell",
            "each",
            "format",
            "heading",
            "it",
            "later",
            "log",
            "map",
            "page_size",
            "risky",
            "row",
            "seen",
            "suffix",
            "to_s"
        ]
    );
}

/// A Scala method declared without a parameter list, or with only a
/// `using` clause, is called by its bare name and through `this`. A class
/// parameter, a local `val` and a lambda's parameter are read, not
/// called, and a method that takes arguments, named without them, is a
/// function value (#406).
#[test]
fn extract_scala_callee_names_without_parentheses() {
    let scala = "class Order(price: Int) {
  def subtotal: Int = price
  def tax(using rate: Rate): Int = rate.of(subtotal)
  def scaled(k: Int): Int = k
  def total: Int = {
    val local = 1
    val f = scaled
    List(1).map(n => n + local) ; subtotal + tax + price + this.subtotal
  }
}
";
    assert_eq!(
        extract_callee_names(&parse(scala, Lang::Scala), LineRange::new(5, 9)),
        ["List", "map", "subtotal", "tax"]
    );
}
