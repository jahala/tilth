//! What a name of a type means in each language, by the imports and packages
//! of its file.

use super::super::Link::{self, ByName, Imports, SamePackage};
use super::super::tests::calls_of;

/// A file that may use the target: its path, its text, and the first line
/// of each use of the target there with the name used and how it is tied.
type Case<'a> = (&'a str, &'a str, &'a [(u32, &'a str, Link)]);

/// Each case holds in one tree with the target, so none may be a
/// dependent for what another says.
fn assert_uses((target, text): (&str, &str), cases: &[Case]) {
    let mut files = vec![(target, text)];
    files.extend(cases.iter().map(|&(path, text, _)| (path, text)));
    let found = calls_of(&files, target);
    for (path, text, expected) in cases {
        let of_file = found.iter().filter(|(file, ..)| file == path);
        let uses: Vec<_> = of_file.map(|(_, l, n, k)| (*l, n.as_str(), *k)).collect();
        assert_eq!(uses, *expected, "{path}:\n{text}");
    }
}

const JAVA: (&str, &str) = (
    "x/y/Till.java",
    "package x.y;\npublic class Till {\n    public static int MAX = 1;\n    \
     public static void open() {}\n}\n",
);

#[test]
fn a_java_type_is_used_wherever_its_name_stands_for_it() {
    let one = |body: &str| format!("package a;\nimport x.y.Till;\n{body}\n");
    let bodies = [
        ("Extends", "class A extends Till {}"),
        ("Implements", "class A implements Till {}"),
        ("Parameter", "class A { void f(Till t) {} }"),
        ("Return", "class A { Till f() { return null; } }"),
        ("Field", "class A { Till t; }"),
        ("Argument", "class A { java.util.List<Till> t; }"),
        ("Bound", "class A<T extends Till> {}"),
        ("Array", "class A { Till[] t; }"),
        ("Throws", "class A { void f() throws Till {} }"),
        ("Catch", "class A { void f() { try {} catch (Till e) {} } }"),
        ("New", "class A { Object f() { return new Till(); } }"),
        (
            "Cast",
            "class A { Object f(Object o) { return (Till) o; } }",
        ),
        (
            "Is",
            "class A { boolean f(Object o) { return o instanceof Till; } }",
        ),
        ("Annotation", "@Till class A {}"),
        ("AnnotationWithValue", "@Till(1) class A {}"),
        ("Constant", "class A { int f = Till.MAX; }"),
        ("Class", "class A { Object f = Till.class; }"),
        ("Method", "class A { Runnable f = Till::open; }"),
    ];
    let texts = bodies.map(|(name, body)| (format!("a/{name}.java"), one(body)));
    let cases: Vec<Case> = texts
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str(), &[(3, "Till", Imports)][..]))
        .collect();
    assert_uses(JAVA, &cases);
}

/// A type of the importer's own package is meant before one that an import
/// of all of another package gives, and of two packages around it the
/// nearer one's. In Scala a type of the package in another file is meant
/// last.
#[test]
fn a_type_of_a_nearer_package_is_meant_before_the_targets() {
    let types = |lang: &str| match lang {
        "java" => (
            "x/Till.java",
            "package x;\npublic class Till {\n  public static void open() {}\n}\n",
        ),
        "kt" => (
            "x/Till.kt",
            "package x\nclass Till {\n  companion object { fun open() {} }\n}\n",
        ),
        "scala" => (
            "x/Till.scala",
            "package x\nobject Till {\n  def open(): Unit = ()\n}\n",
        ),
        _ => (
            "x/Till.cs",
            "namespace X;\npublic class Till {\n  public static void Open() {}\n}\n",
        ),
    };
    let both = |open| {
        let mut found = [(4, "Till", Imports), (4, open, Imports)];
        found.sort_unstable();
        found
    };
    for (lang, own, nested, uses, found) in [
        (
            "java",
            "package y;\nclass Till {}\n",
            "package y;\nclass Rack { static class Till {} }\n",
            "package y;\nimport x.*;\nclass Use {\n  void f() { Till.open(); }\n}\n",
            both("open"),
        ),
        (
            "kt",
            "package y\nclass Till\n",
            "package y\nclass Rack { class Till }\n",
            "package y\nimport x.*\nclass Use {\n  fun f() { Till.open() }\n}\n",
            both("open"),
        ),
        (
            "cs",
            "namespace Y;\nclass Till {}\n",
            "namespace Y;\nclass Rack { class Till {} }\n",
            "using X;\nnamespace Y;\nclass Use {\n  void F() { Till.Open(); }\n}\n",
            both("Open"),
        ),
    ] {
        let (own_file, use_file) = (format!("y/Till.{lang}"), format!("y/Use.{lang}"));
        assert_uses(
            types(lang),
            &[(&own_file, own, &[]), (&use_file, uses, &[])],
        );
        assert_uses(
            types(lang),
            &[(&own_file, nested, &[]), (&use_file, uses, &found)],
        );
    }
    let scala = "package y\nimport x._\nclass Use {\n  def f() = Till.open()\n}\n";
    assert_uses(
        types("scala"),
        &[
            ("y/Till.scala", "package y\nobject Till {}\n", &[]),
            ("y/Use.scala", scala, &both("open")),
        ],
    );
    assert_uses(
        types("cs"),
        &[
            ("a.cs", "namespace X.Y;\nclass Till {}\n", &[]),
            ("b.cs", "namespace X.Y;\nclass Use { Till t; }\n", &[]),
            (
                "c.cs",
                "namespace X.Z;\nclass Use { Till t; }\n",
                &[(2, "Till", SamePackage)],
            ),
        ],
    );
}

#[test]
fn a_java_name_means_the_type_its_imports_and_its_package_give_it() {
    assert_uses(
        JAVA,
        &[
            (
                "a/Import.java",
                "package a;\nimport x.y.Till;\nclass A { Till t; }\n",
                &[(3, "Till", Imports)],
            ),
            (
                "a/Wildcard.java",
                "package a;\nimport x.y.*;\nclass A { Till t; }\n",
                &[(3, "Till", Imports)],
            ),
            (
                "test/x/y/Same.java",
                "package x.y;\nclass A { Till t; }\n",
                &[(2, "Till", SamePackage)],
            ),
            (
                "a/WrittenOut.java",
                "package a;\nclass A { x.y.Till t; int m = x.y.Till.MAX; }\n",
                &[(2, "Till", Imports)],
            ),
            (
                "a/OncePerScope.java",
                "package a;\nimport x.y.Till;\nclass A {\n  Till f(Till a) {\n    return new Till();\n  }\n  Till g() { return null; }\n}\n",
                &[(5, "Till", Imports), (7, "Till", Imports)],
            ),
            (
                "a/StaticCall.java",
                "package a;\nimport x.y.Till;\nclass A {\n  void f() { Till.open(); }\n}\n",
                &[(4, "Till", Imports), (4, "open", Imports)],
            ),
            (
                "a/StaticImport.java",
                "package a;\nimport static x.y.Till.open;\nclass A {\n  void f() { open(); }\n}\n",
                &[(4, "open", Imports)],
            ),
            (
                "a/StaticWildcard.java",
                "package a;\nimport static x.y.Till.*;\nclass A {\n  void f() { open(); }\n}\n",
                &[(4, "open", Imports)],
            ),
            (
                "a/StaticImportOfHeir.java",
                "package a;\nimport static z.Heir.open;\nclass A {\n  void f() { open(); }\n}\n",
                &[(4, "open", ByName)],
            ),
            ("a/Nothing.java", "package a;\nclass A { Till t; }\n", &[]),
            (
                "a/NothingCalls.java",
                "package a;\nclass A { void f() { Till.open(); new Till(); } }\n",
                &[],
            ),
            (
                "a/OtherImport.java",
                "package a;\nimport z.Till;\nimport x.y.*;\nclass A { Till t; }\n",
                &[],
            ),
            (
                "x/y/OtherInPackage.java",
                "package x.y;\nimport z.Till;\nclass A { Till t; }\n",
                &[],
            ),
            (
                "a/OtherWrittenOut.java",
                "package a;\nimport x.y.*;\nclass A { z.Till t; }\n",
                &[],
            ),
            (
                "a/Own.java",
                "package a;\nimport x.y.*;\nclass A {\n  class Till {}\n  Till t;\n}\n",
                &[],
            ),
            (
                "a/Parameter.java",
                "package a;\nimport x.y.*;\nclass A<Till> { Till t; }\n",
                &[],
            ),
            (
                "a/Unread.java",
                "package a;\nimport x.y.*;\n// Till\nclass A { String s = \"Till\"; }\n",
                &[],
            ),
        ],
    );
}

#[test]
fn a_kotlin_name_means_the_type_its_imports_and_its_package_give_it() {
    let target = (
        "Till.kt",
        "package x.y\n\nclass Till {\n  companion object { val MAX = 1 }\n}\nfun ring() = 1\nfun B.toll() = 1\n",
    );
    let all = "package a\nimport x.y.Till\n\nclass A(val a: Till) : Till() {\n  fun f(b: List<Till>): Till? = null\n  \
               fun g() = Till.MAX\n  fun h() = Till::class\n  fun i(o: Any) = o is Till\n  \
               fun j(o: Any) = o as Till\n  @Till fun k() {}\n}\n";
    assert_uses(
        target,
        &[
            (
                "Uses.kt",
                all,
                &[
                    (4, "Till", Imports),
                    (5, "Till", Imports),
                    (6, "Till", Imports),
                    (7, "Till", Imports),
                    (8, "Till", Imports),
                    (9, "Till", Imports),
                    (10, "Till", Imports),
                ],
            ),
            (
                "Function.kt",
                "package a\nimport x.y.ring\nimport x.y.Till.Companion.MAX\nfun f() = ring() + MAX\n",
                &[(4, "ring", Imports)],
            ),
            (
                "Extension.kt",
                "package a\nimport x.y.toll\nfun B.f() = toll()\n",
                &[(3, "toll", Imports)],
            ),
            (
                "Alias.kt",
                "package a\nimport x.y.Till as T\nfun f(a: T) {}\n",
                &[(3, "Till", Imports)],
            ),
            (
                "AliasOfOther.kt",
                "package x.y\nimport z.Bell as Till\nfun f(a: Till) {}\n",
                &[],
            ),
            (
                "Wildcard.kt",
                "package a\nimport x.y.*\nfun f(a: Till) = ring()\n",
                &[(3, "Till", Imports), (3, "ring", Imports)],
            ),
            (
                "Same.kt",
                "package x.y\nfun f(a: Till) {}\n",
                &[(2, "Till", SamePackage)],
            ),
            (
                "Same.java",
                "package x.y;\nclass J { Till t; }\n",
                &[(2, "Till", SamePackage)],
            ),
            (
                "WrittenOut.kt",
                "package a\nfun f(a: x.y.Till) {}\n",
                &[(2, "Till", Imports)],
            ),
            ("Nothing.kt", "package a\nfun f(a: Till) {}\n", &[]),
            (
                "OtherImport.kt",
                "package a\nimport z.Till\nimport z.ring\nfun f(a: Till) = ring()\n",
                &[],
            ),
            (
                "Own.kt",
                "package own\nimport x.y.*\nclass Till\nfun f(a: Till) {}\n",
                &[],
            ),
            (
                "Parameter.kt",
                "package a\nimport x.y.*\nfun <Till> f(a: Till) {}\n",
                &[],
            ),
        ],
    );
}

/// What one source set `expect`s, another holds the `actual` one of.
#[test]
fn a_kotlin_type_expected_in_one_file_and_actual_in_another_is_one() {
    let target = ("jvm/Till.kt", "package x\nactual class Till\n");
    assert_uses(
        target,
        &[
            (
                "common/Till.kt",
                "package x\nexpect class Till\nfun f(a: Till) {}\n",
                &[(3, "Till", SamePackage)],
            ),
            (
                "other/Till.kt",
                "package x\nclass Till\nfun f(a: Till) {}\n",
                &[],
            ),
        ],
    );
}

#[test]
fn a_scala_name_means_the_type_its_imports_and_its_packages_give_it() {
    let target = (
        "Till.scala",
        "package x.y\n\nclass Till\nobject Till { val Max = 1; def ring() = 1 }\n",
    );
    let all = "package a\nimport x.y.Till\n\nclass A(a: Till) extends Till {\n  def f(b: List[Till]): Till = ???\n  \
               def g = Till.Max\n  def h(o: Any) = o match { case t: Till => 1 }\n  def i = new Till\n  \
               def j[T <: Till] = 1\n}\nclass B extends C with Till\n@Till class D\n";
    assert_uses(
        target,
        &[
            (
                "Uses.scala",
                all,
                &[
                    (4, "Till", Imports),
                    (5, "Till", Imports),
                    (6, "Till", Imports),
                    (7, "Till", Imports),
                    (8, "Till", Imports),
                    (9, "Till", Imports),
                    (11, "Till", Imports),
                    (12, "Till", Imports),
                ],
            ),
            (
                "Alias.scala",
                "package a\nimport x.y.{Till => T}\nclass A(a: T)\n",
                &[(3, "Till", Imports)],
            ),
            (
                "Wildcard.scala",
                "package a\nimport x.y._\nclass A(a: Till)\n",
                &[(3, "Till", Imports)],
            ),
            (
                "PackageImport.scala",
                "package a\nimport x.y\nclass A(a: y.Till)\n",
                &[(3, "Till", Imports)],
            ),
            (
                "BothWrittenOut.scala",
                "package a\nobject A {\n  def f = x.y.Till(1)\n  def g = z.Till(1)\n  \
                 def h = x.y.Till.ring()\n  def i = z.Till.ring()\n}\n",
                &[
                    (3, "Till", Imports),
                    (5, "Till", Imports),
                    (5, "ring", Imports),
                ],
            ),
            (
                "Inner.scala",
                "package x.y\npackage z\nclass A(a: Till)\n",
                &[(3, "Till", SamePackage)],
            ),
            (
                "InnerInOneClause.scala",
                "package x.y.z\nclass A(a: Till)\n",
                &[],
            ),
            (
                "Relative.scala",
                "package x\nclass A(a: y.Till)\n",
                &[(2, "Till", SamePackage)],
            ),
            ("Nothing.scala", "package a\nclass A(a: Till)\n", &[]),
            (
                "OtherImport.scala",
                "package a\nimport z.Till\nimport x.y._\nclass A(a: Till)\n",
                &[],
            ),
            (
                "Own.scala",
                "package a\nimport x.y._\ntrait Till\nclass A(a: Till)\n",
                &[],
            ),
            (
                "Parameter.scala",
                "package a\nimport x.y._\nclass A[Till](a: Till)\n",
                &[],
            ),
        ],
    );
}

#[test]
fn a_csharp_name_means_the_type_its_usings_and_its_namespaces_give_it() {
    let target = (
        "Till.cs",
        "namespace X.Y;\n\npublic class Till {\n  public const int Max = 1;\n}\n",
    );
    let all = "using X.Y;\nnamespace A;\n\nclass A : Till {\n  Till F(Till a) => null;\n  \
               int G() => Till.Max;\n  object H() => typeof(Till);\n  object I(List<Till> a) => null;\n  \
               bool J(object o) => o is Till;\n  object K(object o) => o as Till;\n  \
               object L(object o) => (Till)o;\n  void M() { try {} catch (Till e) {} }\n  \
               [Till] void N() {}\n  Till[] O;\n  Till? P { get; set; }\n  object Q() => new Till();\n  \
               string R() => nameof(Till);\n  void S<T>() where T : Till {}\n}\n";
    let lines: Vec<(u32, &str, Link)> = [4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 15, 16, 17, 18]
        .map(|line| (line, "Till", Imports))
        .to_vec();
    assert_uses(
        target,
        &[
            ("Uses.cs", all, &lines),
            (
                "Alias.cs",
                "using T = X.Y.Till;\nclass A { T F() => null; }\n",
                &[(2, "Till", Imports)],
            ),
            (
                "Same.cs",
                "namespace X.Y { class A : Till {} }\n",
                &[(1, "Till", SamePackage)],
            ),
            (
                "Inner.cs",
                "namespace X.Y.Z;\nclass A : Till {}\n",
                &[(2, "Till", SamePackage)],
            ),
            (
                "InnerBlock.cs",
                "namespace X.Y {\n  namespace Z { class A : Till {} }\n}\n",
                &[(2, "Till", SamePackage)],
            ),
            (
                "Relative.cs",
                "namespace X.Z;\nclass A : Y.Till {}\n",
                &[(2, "Till", SamePackage)],
            ),
            (
                "WrittenOut.cs",
                "namespace A;\nclass A : X.Y.Till {}\nclass B : global::X.Y.Till {}\n",
                &[(2, "Till", Imports), (3, "Till", Imports)],
            ),
            (
                "MethodOfThatName.cs",
                "using X.Y;\nclass A { void F(B b) { b.Till(); var m = Till.Max; } }\n",
                &[(2, "Till", Imports)],
            ),
            ("Nothing.cs", "namespace A;\nclass A : Till {}\n", &[]),
            ("Outer.cs", "namespace X;\nclass A : Till {}\n", &[]),
            (
                "AliasOfOther.cs",
                "using X.Y;\nusing Till = Z.Bell;\nclass A : Till {}\n",
                &[],
            ),
            (
                "Own.cs",
                "using X.Y;\nnamespace Own;\nclass Till {}\nclass A : Till {}\n",
                &[],
            ),
            (
                "Parameter.cs",
                "using X.Y;\nnamespace A;\nclass A<Till> { Till F() => default; }\n",
                &[],
            ),
        ],
    );
}

/// `global using` gives a namespace to every file of a project, and no
/// file says which project it is of.
#[test]
fn a_csharp_global_using_leaves_a_name_nothing_ties_by_name() {
    let target = ("lib/Till.cs", "namespace X.Y;\npublic class Till {}\n");
    let uses = (
        "app/A.cs",
        "namespace A;\nclass A : Till {}\n",
        &[(2, "Till", ByName)][..],
    );
    let own = (
        "app/B.cs",
        "namespace A;\nclass Till {}\nclass B : Till {}\n",
        &[][..],
    );
    let global = ("app/GlobalUsings.cs", "global using X.Y;\n", &[][..]);
    assert_uses(target, &[uses, own, global]);
    let other = ("app/GlobalUsings.cs", "global using X.Z;\n", &[][..]);
    assert_uses(target, &[(uses.0, uses.1, &[]), other]);
}

/// A `partial` type is one type, whichever files its parts are in.
#[test]
fn a_csharp_partial_type_is_the_targets_in_its_other_file() {
    let target = ("Till.cs", "namespace X;\npartial class Till {}\n");
    assert_uses(
        target,
        &[
            (
                "Till.Part.cs",
                "namespace X;\npartial class Till { static Till One; }\n",
                &[(2, "Till", SamePackage)],
            ),
            (
                "other/Till.cs",
                "namespace X;\nclass Till { static Till One; }\n",
                &[],
            ),
        ],
    );
}

#[test]
fn a_php_name_means_the_type_its_uses_and_its_namespace_give_it() {
    let target = (
        "Till.php",
        "<?php\nnamespace X\\Y;\n\nclass Till {\n  const MAX = 1;\n  static function open() {}\n}\n",
    );
    let all = "<?php\nnamespace A;\nuse X\\Y\\Till;\n\nclass A extends Till {\n  function f(Till $a) {}\n  \
               function g(): ?Till {}\n  function h() { return Till::MAX; }\n  \
               function i() { return Till::class; }\n  function j($o) { return $o instanceof Till; }\n  \
               function k() { try {} catch (Till $e) {} }\n  function l() { return new Till; }\n  \
               #[Till] function m() {}\n  function n() { return Till::$rate; }\n}\nclass B implements Till {}\n\
               class C { use Till; }\n";
    let lines: Vec<(u32, &str, Link)> = [5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 16, 17]
        .map(|line| (line, "Till", Imports))
        .to_vec();
    assert_uses(
        target,
        &[
            ("Uses.php", all, &lines),
            (
                "Alias.php",
                "<?php\nnamespace A;\nuse X\\Y\\Till as T;\nfunction f(T $a) {}\n",
                &[(4, "Till", Imports)],
            ),
            (
                "AliasOfOther.php",
                "<?php\nnamespace X\\Y;\nuse Z\\Bell as Till;\nfunction f(Till $a) {}\n",
                &[],
            ),
            (
                "NamespaceImport.php",
                "<?php\nnamespace A;\nuse X\\Y;\nfunction f(Y\\Till $a) {}\n",
                &[(4, "Till", Imports)],
            ),
            (
                "Same.php",
                "<?php\nnamespace X\\Y;\nfunction f(Till $a) {}\n",
                &[(3, "Till", SamePackage)],
            ),
            (
                "Relative.php",
                "<?php\nnamespace X;\nfunction f(Y\\Till $a) {}\n",
                &[(3, "Till", SamePackage)],
            ),
            (
                "WrittenOut.php",
                "<?php\nnamespace A;\nfunction f(\\X\\Y\\Till $a) {}\n",
                &[(3, "Till", Imports)],
            ),
            (
                "NotWrittenOut.php",
                "<?php\nnamespace A;\nfunction f(X\\Y\\Till $a) {}\n",
                &[],
            ),
            (
                "Nothing.php",
                "<?php\nnamespace A;\nfunction f(Till $a) { Till::open(); }\n",
                &[],
            ),
            (
                "Root.php",
                "<?php\nnamespace X\\Y;\nfunction f(\\Till $a) {}\n",
                &[],
            ),
            (
                "OtherImport.php",
                "<?php\nnamespace X\\Y;\nuse Z\\Till;\nfunction f(Till $a) {}\n",
                &[],
            ),
        ],
    );
}

#[test]
fn a_swift_name_is_the_types_by_its_name_alone() {
    let target = ("Till.swift", "struct Till {\n  static let max = 1\n}\n");
    let all = "class A: Till {}\nfunc f(a: Till) {}\nfunc g() -> [Till] { [] }\nlet h = Till.max\n\
               func i(o: Any) -> Bool { o is Till }\nfunc j(o: Any) { let a = o as? Till }\n\
               func k() { _ = Till.self }\nextension Till {}\nfunc l<T: Till>(a: T) {}\n\
               func m() { _ = Till() }\n";
    let lines: Vec<(u32, &str, Link)> = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
        .map(|line| (line, "Till", ByName))
        .to_vec();
    assert_uses(
        target,
        &[
            ("Uses.swift", all, &lines),
            (
                "Own.swift",
                "enum Till {}\nfunc f(a: Till) { _ = Till.max }\n",
                &[],
            ),
            ("Parameter.swift", "func f<Till>(a: Till) {}\n", &[]),
            (
                "ParameterOfAnother.swift",
                "class A<Till> {\n  var a: Till?\n}\nfunc f(a: Till) {}\n",
                &[(4, "Till", ByName)],
            ),
            (
                "Unread.swift",
                "// Till\nlet a = \"Till\"\nfunc f() { b.Tills() }\n",
                &[],
            ),
        ],
    );
}

#[test]
fn an_elixir_name_means_the_module_its_aliases_give_it() {
    let target = (
        "till.ex",
        "defmodule X.Till do\n  defstruct [:a]\n  def open, do: 1\nend\n",
    );
    let all = "defmodule A do\n  alias X.Till\n  def f(%Till{}), do: 1\n  \
               def g, do: Till\n  @spec h(Till.t()) :: 1\n  def h(_), do: 1\nend\n";
    assert_uses(
        target,
        &[
            (
                "uses.ex",
                all,
                &[
                    (3, "X.Till", Imports),
                    (4, "X.Till", Imports),
                    (5, "X.Till", Imports),
                ],
            ),
            (
                "written_out.ex",
                "defmodule B do\n  def f(%X.Till{}), do: 1\nend\n",
                &[(2, "X.Till", Imports)],
            ),
            (
                "alias_as.ex",
                "defmodule C do\n  alias X.Till, as: T\n  def f(%T{}), do: 1\nend\n",
                &[(3, "X.Till", Imports)],
            ),
            (
                "alias_of_outer.ex",
                "defmodule D do\n  alias X\n  def f(%X.Till{}), do: 1\nend\n",
                &[(3, "X.Till", Imports)],
            ),
            (
                "nothing.ex",
                "defmodule E do\n  def f(%Till{}), do: 1\nend\n",
                &[],
            ),
            (
                "other.ex",
                "defmodule F do\n  alias Z.Till\n  def f(%Till{}), do: Till.open()\nend\n",
                &[],
            ),
            (
                "submodule.ex",
                "defmodule G do\n  def f(%X.Till.Other{}), do: 1\nend\n",
                &[],
            ),
        ],
    );
}

#[test]
fn a_ruby_constant_is_looked_up_through_the_modules_around_it() {
    let target = (
        "till.rb",
        "module X\n  class Till\n    MAX = 1\n    def open; end\n  end\nend\n",
    );
    let all = "module X\n  class A < Till\n    def f; Till::MAX; end\n    def g; Till; end\n    \
               def h; rescue Till; end\n    include Till\n  end\nend\n";
    assert_uses(
        target,
        &[
            (
                "uses.rb",
                all,
                &[
                    (2, "Till", ByName),
                    (3, "Till", ByName),
                    (4, "Till", ByName),
                    (5, "Till", ByName),
                ],
            ),
            (
                "written_out.rb",
                "class A < X::Till; end\nclass B < ::X::Till; end\n",
                &[(1, "Till", ByName), (2, "Till", ByName)],
            ),
            (
                "required.rb",
                "require_relative 'till'\nclass C < X::Till; end\n",
                &[(2, "Till", Imports)],
            ),
            ("nothing.rb", "class D < Till; end\n", &[]),
            (
                "one_name.rb",
                "module X::Y\n  class E < Till; end\nend\n",
                &[],
            ),
            ("other.rb", "class F < Z::Till; end\n", &[]),
            (
                "reopened.rb",
                "module X\n  class Till\n    def f; Till; end\n  end\nend\n",
                &[(3, "Till", ByName)],
            ),
            (
                "own.rb",
                "module Z\n  class Till; end\n  class G < Till; end\nend\n",
                &[],
            ),
        ],
    );
}

#[test]
fn a_go_type_is_used_through_its_package_and_in_it() {
    let target = ("till/till.go", "package till\n\ntype Till struct{}\n");
    assert_uses(
        target,
        &[
            ("go.mod", "module m\n", &[]),
            (
                "till/same.go",
                "package till\n\nfunc f(a *Till) {}\n",
                &[(3, "Till", SamePackage)],
            ),
            (
                "a/a.go",
                "package a\n\nimport \"m/till\"\n\nfunc f(a till.Till) {}\n",
                &[(5, "Till", Imports)],
            ),
            (
                "b/b.go",
                "package b\n\nimport t \"m/till\"\n\ntype B struct{ t.Till }\n",
                &[(5, "Till", Imports)],
            ),
            (
                "c/c.go",
                "package c\n\nimport \"m/other/till\"\n\nfunc f(a till.Till) {}\n",
                &[],
            ),
            (
                "dot/dot.go",
                "package dot\n\nimport . \"m/till\"\n\nfunc f(a Till) {}\n",
                &[(5, "Till", Imports)],
            ),
            ("d/d.go", "package till\n\nfunc f(a Till) {}\n", &[]),
            (
                "e/e.go",
                "package e\n\nimport \"m/till\"\n\nvar _ any = (*till.Till)(nil)\n",
                &[(5, "Till", Imports)],
            ),
        ],
    );
}

/// A Go type often has the name its values get too.
#[test]
fn a_go_variable_with_the_name_of_a_type_hides_it_where_it_is_in_scope() {
    let target = (
        "till/till.go",
        "package till\n\ntype till struct{ next *till }\n",
    );
    let uses = [
        "func f() { g := (*till).run; till := 1; _ = till }",
        "func f() { { till := 1; _ = till }; g := (*till).run }",
        "func f(till till) { till.run() }",
        "func f() { for _, till := range xs { till.run() }; till.run(nil) }",
        "var _ any = (*till)(nil)",
    ];
    let others = [
        "func f() { till := g(); till.next = nil }",
        "func f() { var a, till = g(); a(*till) }",
        "func f() { var ( till = g() ); till.run() }",
        "func f() { const till = 1; till.run() }",
        "func f() { for _, till := range xs { till.run() } }",
        "func f() { for till := g(); till.ok; { h(till.next) } }",
        "func f() { if till, ok := g(); ok { till.run() } }",
        "func f() { switch till := x.(type) { case int: till.run() } }",
        "func f() { select { case till := <-c: till.run() } }",
        "func f() { till := g(); h(func() { till.run() }) }",
        "func f() (till int) { till.run(); return }",
    ];
    let text = |line: &&str| format!("package till\n\n{line}\n");
    let files = |lines: &[&str], stem: &str| -> Vec<(String, String)> {
        let files = lines.iter().enumerate();
        files
            .map(|(i, line)| (format!("till/{stem}{i}.go"), text(line)))
            .collect()
    };
    let (uses, others) = (files(&uses, "use"), files(&others, "other"));
    let expected: &[_] = &[(3, "till", SamePackage)];
    let uses = uses.iter().map(|(p, t)| (p.as_str(), t.as_str(), expected));
    let others = others
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str(), &[][..]));
    assert_uses(target, &uses.chain(others).collect::<Vec<_>>());
}
