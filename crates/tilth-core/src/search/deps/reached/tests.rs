//! What a file reaches by a package and a name, in each language whose
//! imports name no file.

use std::path::Path;

use super::super::tests::{units_used_by, uses_of, write};
use crate::bloom::BloomFilterCache;
use crate::search::deps::analyze_deps;
use crate::search::walk::WalkConfig;

/// What `target` uses in a tree of `files`: a row per local file with the
/// names it takes (`core/Till.java: Till open`), then the external modules.
fn used(target: &str, files: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
    let tmp = tempfile::tempdir().unwrap();
    for (rel, text) in files {
        write(tmp.path(), rel, text);
    }
    (rows(tmp.path(), target), uses_of(tmp.path(), target).1)
}

fn rows(root: &Path, target: &str) -> Vec<String> {
    let units = units_used_by(root, target).into_iter();
    let rows = units.map(|(unit, names)| format!("{unit}: {}", names.join(" ")));
    rows.map(|row| row.trim_end().to_owned()).collect()
}

/// `Till` is in another source root than the file that imports it, and a
/// second `Till` in a package it does not import.
#[test]
fn a_java_import_leads_to_the_file_of_its_type() {
    let files = [
        (
            "app/src/main/java/com/shop/App.java",
            "package com.shop;\n\nimport java.util.List;\nimport com.shop.till.Till;\nimport com.shop.door.Door;\nimport com.shop.made.Generated;\nimport static com.shop.tax.Rates.rate;\nimport com.shop.coin.*;\n\nclass App {\n    List<Coin> coins;\n    Till till = Till.open(Till.MAX);\n    int due = rate(1);\n    Near near;\n    com.shop.lamp.Lamp lamp;\n}\n",
        ),
        (
            "core/src/main/java/com/shop/till/Till.java",
            "package com.shop.till;\n\npublic class Till {\n    public static final int MAX = 1;\n    public static Till open(int n) { return null; }\n    public void ring() {}\n}\n",
        ),
        (
            "core/src/main/java/com/shop/door/Door.java",
            "package com.shop.door;\npublic class Door {}\n",
        ),
        (
            "core/src/main/java/com/shop/tax/Rates.java",
            "package com.shop.tax;\npublic class Rates { public static int rate(int n) { return n; } }\n",
        ),
        (
            "core/src/main/java/com/shop/coin/Coin.java",
            "package com.shop.coin;\npublic class Coin {}\n",
        ),
        (
            "core/src/main/java/com/shop/coin/Note.java",
            "package com.shop.coin;\npublic class Note {}\n",
        ),
        (
            "app/src/gen/java/com/shop/Near.java",
            "package com.shop;\nclass Near {}\n",
        ),
        (
            "core/src/main/java/com/shop/lamp/Lamp.java",
            "package com.shop.lamp;\npublic class Lamp {}\n",
        ),
        (
            "core/src/main/java/com/other/Till.java",
            "package com.other;\npublic class Till { public static Till open(int n) { return null; } }\n",
        ),
    ];
    let (local, external) = used("app/src/main/java/com/shop/App.java", &files);
    assert_eq!(
        local,
        [
            "app/src/gen/java/com/shop/Near.java: Near",
            "core/src/main/java/com/shop/coin/Coin.java: Coin",
            "core/src/main/java/com/shop/door/Door.java: Door",
            "core/src/main/java/com/shop/lamp/Lamp.java: Lamp",
            "core/src/main/java/com/shop/tax/Rates.java: Rates rate",
            "core/src/main/java/com/shop/till/Till.java: MAX Till open",
        ]
    );
    // A type no file holds, as a generated one, leads to none.
    assert_eq!(external, ["com.shop.made.Generated", "java.util.List"]);
}

/// A type of its own package is meant before one that a wildcard gives.
#[test]
fn a_nearer_type_is_used_in_place_of_a_wildcards() {
    let files = [
        (
            "a/App.java",
            "package com.shop;\nimport com.shop.coin.*;\nclass App { Coin coin; Note note; }\n",
        ),
        ("a/Coin.java", "package com.shop;\nclass Coin {}\n"),
        (
            "b/Coin.java",
            "package com.shop.coin;\npublic class Coin {}\n",
        ),
        (
            "b/Note.java",
            "package com.shop.coin;\npublic class Note {}\n",
        ),
    ];
    let (local, external) = used("a/App.java", &files);
    assert_eq!(local, ["a/Coin.java: Coin", "b/Note.java: Note"]);
    assert_eq!(external, Vec::<String>::new());
}

/// A Kotlin file imports functions, by any name, and a type of Java.
#[test]
fn a_kotlin_import_leads_to_a_type_or_a_function() {
    let files = [
        (
            "app/src/main/kotlin/App.kt",
            "package com.shop\n\nimport com.shop.till.Till\nimport com.shop.tax.rate as vat\nimport com.shop.coin.*\nimport kotlin.math.max\nimport com.shop.Own\n\nclass Own\nfun main() {\n    val till = Till.open()\n    till.ring(max(vat(1), count()))\n    greet()\n    own()\n}\nfun own() {}\n",
        ),
        (
            "core/src/main/java/com/shop/till/Till.java",
            "package com.shop.till;\npublic class Till { public static Till open() { return null; } public void ring(int n) {} }\n",
        ),
        (
            "core/src/main/kotlin/tax/Rates.kt",
            "package com.shop.tax\n\nfun rate(n: Int): Int = n\nfun unused() {}\n",
        ),
        (
            "core/src/main/kotlin/coin/Coins.kt",
            "package com.shop.coin\n\nfun count(): Int = 1\n",
        ),
        (
            "app/src/main/kotlin/Greet.kt",
            "package com.shop\n\nfun greet() {}\nfun ring() {}\n",
        ),
        (
            "other/Own.kt",
            "package com.other\n\nfun own() {}\nfun greet() {}\n",
        ),
    ];
    let (local, external) = used("app/src/main/kotlin/App.kt", &files);
    assert_eq!(
        local,
        [
            "app/src/main/kotlin/Greet.kt: greet",
            "core/src/main/java/com/shop/till/Till.java: Till open",
            "core/src/main/kotlin/coin/Coins.kt: count",
            "core/src/main/kotlin/tax/Rates.kt: rate",
        ]
    );
    // `Own` is the file's own.
    assert_eq!(external, ["kotlin.math.max"]);
}

#[test]
fn a_kotlin_import_leads_to_the_file_of_a_type_alias() {
    let files = [
        ("A.kt", "package a\n\ntypealias Cents = Int\n"),
        (
            "B.kt",
            "package b\n\nimport a.Cents\nimport currency.Dollars\n\nfun fee(d: Dollars): Cents = d.cents\n",
        ),
    ];
    let (local, external) = used("B.kt", &files);
    assert_eq!(local, ["A.kt: Cents"]);
    assert_eq!(external, ["currency.Dollars"]);
}

/// Scala's selectors, a renamed one, a hidden one, and clauses that chain.
#[test]
fn a_scala_import_leads_to_the_file_of_its_type() {
    let files = [
        (
            "app/src/main/scala/App.scala",
            "package com.shop\npackage app\n\nimport com.shop.till.{Till => Drawer, Gone => _}\nimport com.shop.coin._\nimport scala.util.Try\n\nobject App {\n  val till = Drawer.open()\n  val coin = new Coin\n  val near = new Near\n}\n",
        ),
        (
            "core/src/main/scala/Till.scala",
            "package com.shop.till\n\nobject Till { def open(): Int = 1 }\n",
        ),
        (
            "core/src/main/scala/Gone.scala",
            "package com.shop.till\n\nclass Gone\n",
        ),
        (
            "core/src/main/scala/Coin.scala",
            "package com.shop\npackage coin\n\nclass Coin\n",
        ),
        (
            "app/src/main/scala/Near.scala",
            "package com.shop\n\nclass Near\n",
        ),
    ];
    let (local, external) = used("app/src/main/scala/App.scala", &files);
    assert_eq!(
        local,
        [
            "app/src/main/scala/Near.scala: Near",
            "core/src/main/scala/Coin.scala: Coin",
            "core/src/main/scala/Till.scala: Till open",
        ]
    );
    assert_eq!(external, ["scala.util.Try"]);
}

/// A `using` names a namespace, which any file can open, and a part of its
/// name is one too.
#[test]
fn a_csharp_using_leads_to_the_files_it_takes_types_of() {
    let files = [
        (
            "App/App.cs",
            "using System.Text;\nusing Shop;\nusing Shop.Tills;\nusing Rates = Shop.Tax.Rates;\n\nnamespace Shop.App;\n\nclass App {\n    Till till = Till.Open();\n    int due = Rates.Of(1);\n    Near near;\n}\n",
        ),
        (
            "Core/Till.cs",
            "namespace Shop.Tills {\n    public class Till { public static Till Open() => null; }\n}\n",
        ),
        (
            "Core/Coin.cs",
            "namespace Shop.Tills;\npublic class Coin {}\n",
        ),
        (
            "Core/Rates.cs",
            "namespace Shop.Tax;\npublic static class Rates { public static int Of(int n) => n; }\n",
        ),
        ("App/Near.cs", "namespace Shop.App;\nclass Near {}\n"),
        (
            "Other/Till.cs",
            "namespace Other;\npublic class Till { public static Till Open() => null; }\n",
        ),
    ];
    let (local, external) = used("App/App.cs", &files);
    assert_eq!(
        local,
        [
            "App/Near.cs: Near",
            "Core/Rates.cs: Of Rates",
            "Core/Till.cs: Open Till",
        ]
    );
    assert_eq!(external, ["System.Text"]);
}

/// A `use` beside a `require`, and a class of no namespace.
#[test]
fn a_php_use_leads_to_the_file_of_its_class() {
    let files = [
        (
            "app/src/App.php",
            "<?php\nnamespace Shop;\n\nrequire __DIR__ . '/helper.php';\n\nuse Psr\\Log\\LoggerInterface;\nuse Shop\\Till\\{Till, Coin as Money};\nuse Old;\nuse Shop\\Vendored;\nuse function Shop\\Tax\\rate;\n\nclass App {\n    function run(LoggerInterface $log) {\n        $till = Till::open(Till::MAX);\n        return rate(new Money(), new Old(), new Near());\n    }\n}\n",
        ),
        ("app/src/helper.php", "<?php\nfunction help() {}\n"),
        (
            "app/src/Other.php",
            "<?php\nnamespace Shop;\nuse Shop\\Vendored;\nclass Other { function run() { Vendored\\go(); } }\n",
        ),
        (
            "app/src/Near.php",
            "<?php\nnamespace Shop;\nclass Near {}\n",
        ),
        (
            "core/src/Till.php",
            "<?php\nnamespace Shop\\Till;\nclass Till {\n    const MAX = 1;\n    static function open($n) {}\n}\n",
        ),
        (
            "core/src/Coin.php",
            "<?php\nnamespace Shop\\Till;\nclass Coin {}\n",
        ),
        (
            "core/src/tax.php",
            "<?php\nnamespace Shop\\Tax;\nfunction rate() {}\n",
        ),
        ("core/old.php", "<?php\nclass Old {}\n"),
    ];
    let (local, external) = used("app/src/App.php", &files);
    assert_eq!(
        local,
        [
            "app/src/Near.php: Near",
            "app/src/helper.php:",
            "core/old.php: Old",
            "core/src/Coin.php: Coin",
            "core/src/Till.php: MAX Till open",
            "core/src/tax.php: rate",
        ]
    );
    // A package that is installed can be named as if inside the project's.
    assert_eq!(external, ["Psr\\Log\\LoggerInterface", "Shop\\Vendored"]);
}

/// A module's name says where it is, with an `alias` or without.
#[test]
fn an_elixir_module_is_reached_by_its_name() {
    let files = [
        (
            "apps/web/lib/app.ex",
            "defmodule Shop.App do\n  use GenServer\n  alias Shop.{Till, Coin}\n  import Shop.Tax\n  require Logger\n\n  def run do\n    Till.open(rate(1))\n    Shop.Door.close()\n    Own.go()\n  end\nend\n",
        ),
        (
            "apps/core/lib/till.ex",
            "defmodule Shop.Till do\n  def open(n), do: n\n  def ring(n), do: n\nend\n",
        ),
        (
            "apps/core/lib/coin.ex",
            "defmodule Shop.Coin do\n  defstruct [:n]\nend\n",
        ),
        (
            "apps/core/lib/tax.ex",
            "defmodule Shop.Tax do\n  def rate(n), do: n\nend\n",
        ),
        (
            "apps/core/lib/door.ex",
            "defmodule Shop.Door do\n  def close, do: :ok\nend\n",
        ),
        (
            "apps/core/lib/other.ex",
            "defmodule Other.Till do\n  def open(n), do: n\nend\n",
        ),
    ];
    let (local, external) = used("apps/web/lib/app.ex", &files);
    assert_eq!(
        local,
        [
            "apps/core/lib/coin.ex: Shop.Coin",
            "apps/core/lib/door.ex: Shop.Door close",
            "apps/core/lib/tax.ex: Shop.Tax rate",
            "apps/core/lib/till.ex: Shop.Till open",
        ]
    );
    assert_eq!(external, ["GenServer", "Logger"]);
}

/// A scope narrower than the repository hides no file that an import leads
/// to: it says whose uses are looked for, and not what the file uses.
#[test]
fn an_import_is_looked_for_in_the_whole_repository() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    write(
        tmp.path(),
        "app/App.java",
        "package com.shop;\nimport com.till.Till;\nclass App { Till till; }\n",
    );
    write(
        tmp.path(),
        "core/Till.java",
        "package com.till;\npublic class Till {}\n",
    );
    let app = tmp.path().join("app");
    let bloom = BloomFilterCache::new();
    let result = analyze_deps(&app.join("App.java"), &app, &bloom, WalkConfig::default()).unwrap();
    let [till] = result.uses_local.as_slice() else {
        panic!("{:?}", result.uses_local);
    };
    assert!(till.unit.path().ends_with("core/Till.java"));
    assert_eq!(result.uses_external, Vec::<String>::new());
}
