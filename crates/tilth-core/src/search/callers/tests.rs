//! What a call site says, and which files a walk for them reads.

use super::*;
use crate::canonical;
use crate::conflict::UNREAD_THEIRS_FIXTURE;
use crate::search::scope::SymbolPath;
use crate::search::walk::{ROUND, WalkConfig};
use std::collections::{BTreeMap, HashMap};

fn path(owner: Option<&str>, name: &str) -> SymbolPath {
    SymbolPath {
        owner: owner.map(str::to_string),
        name: name.to_string(),
    }
}

/// A call site's caller is data: the definition around it, its owner
/// and its name apart, or the top level when no definition holds it.
#[test]
fn a_call_sites_caller_holds_its_owner_and_name_apart_or_is_the_top_level() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("m.py"),
        "class Service:\n    def run(self):\n        helper()\n\n\
         def main():\n    helper()\n\nhelper()\n",
    )
    .unwrap();
    let bloom = crate::bloom::BloomFilterCache::new();
    let targets: HashSet<String> = std::iter::once("helper".to_string()).collect();
    let found = find_callers_batch(
        &targets,
        Walk::new(dir.path(), WalkConfig::default()),
        &bloom,
        None,
        |sites| {
            sites
                .into_iter()
                .map(|(_, m)| (m.line, m.caller))
                .collect::<Vec<_>>()
        },
    )
    .unwrap();
    let callers: Vec<(u32, Caller)> = found.per_file.into_iter().flatten().collect();
    assert_eq!(
        callers,
        [
            (3, Caller::Definition(path(Some("Service"), "run"))),
            (6, Caller::Definition(path(None, "main"))),
            (8, Caller::TopLevel),
        ]
    );
}

/// A caller prints as the label it stood for as text, and pads like one.
#[test]
fn a_caller_prints_as_owner_dot_name_or_top_level_and_pads_like_a_string() {
    let printed = [
        Caller::Definition(path(Some("Engine"), "run")),
        Caller::Definition(path(None, "run")),
        Caller::TopLevel,
    ]
    .map(|c| format!("{c}|{c:<12}|{c:.3}"));
    assert_eq!(
        printed,
        [
            "Engine.run|Engine.run  |Eng",
            "run|run         |run",
            "<top-level>|<top-level> |<to",
        ]
    );
}

/// The bloom pre-filter must never hide a file that holds a call site. A
/// quote inside a triple-quoted string, or an apostrophe in a `#` comment,
/// once made the scanner read the rest of the file as a string, so the
/// names after it never reached the filter and their call sites vanished.
#[test]
fn call_sites_after_a_triple_quoted_string_or_hash_comment_are_found() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.py"), "def helper_after():\n    pass\n").unwrap();
    std::fs::write(
        dir.path().join("uses_docstring.py"),
        "FIXTURE = \"\"\"\n{\"prompt\": \"count ripgrep's lines\"}\n\"\"\"\n\n\
         def docstring_caller():\n    helper_after()\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("uses_comment.py"),
        "# don't call this twice\ndef comment_caller():\n    helper_after()\n",
    )
    .unwrap();

    let bloom = crate::bloom::BloomFilterCache::new();
    let targets: HashSet<String> = std::iter::once("helper_after".to_string()).collect();
    let found = find_callers_batch(
        &targets,
        Walk::new(dir.path(), WalkConfig::default()),
        &bloom,
        None,
        |sites| {
            sites
                .into_iter()
                .map(|(_, m)| m.caller.to_string())
                .collect::<Vec<_>>()
        },
    )
    .unwrap();
    let callers: Vec<&str> = found
        .per_file
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    assert_eq!(callers, ["comment_caller", "docstring_caller"]);
}

/// A literal the pre-filter misread once hid every name after it, so
/// the call after it was never parsed and the search found no call site
/// (#467). Each case holds the callee in one file and, in another, one
/// call after a literal that holds a quote or an apostrophe.
#[test]
fn a_call_after_a_raw_string_a_heredoc_or_a_quote_in_text_is_found() {
    let cases = [
        (
            "rs",
            "pub fn fzz() {}\n",
            "fn main() {\n    let s = r#\"a \" b\"#;\n    fzz();\n}\n",
        ),
        (
            "sh",
            "fzz() {\n  echo hi\n}\n",
            "cat <<EOF\ndon't\nEOF\nfzz\n",
        ),
        ("rb", "def fzz\nend\n", "s = <<~EOS\n  don't\nEOS\nfzz()\n"),
        (
            "php",
            "<?php\nfunction fzz() {}\n",
            "<?php\n$s = <<<EOT\ndon't\nEOT;\nfzz();\n",
        ),
        ("swift", "func fzz() {}\n", "let s = #\"a \" b\"#\nfzz()\n"),
        ("rb", "def fzz\nend\n", "c = ?'\nfzz()\n"),
        (
            "ex",
            "defmodule D do\n  def fzz, do: 1\nend\n",
            "c = ?'\nD.fzz()\n",
        ),
        ("rb", "def fzz\nend\n", "puts %w(don't)\nfzz()\n"),
        (
            "jsx",
            "export function fzz() {}\n",
            "const A = () => <p>don't</p>;\nfzz();\n",
        ),
    ];
    let found: Vec<(&str, Vec<u32>)> = cases
        .iter()
        .map(|&(ext, definition, call)| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(format!("def.{ext}")), definition).unwrap();
            std::fs::write(dir.path().join(format!("use.{ext}")), call).unwrap();
            let bloom = crate::bloom::BloomFilterCache::new();
            let targets: HashSet<String> = std::iter::once("fzz".to_string()).collect();
            let walk = find_callers_batch(
                &targets,
                Walk::new(dir.path(), WalkConfig::default()),
                &bloom,
                None,
                |sites| {
                    sites
                        .into_iter()
                        .map(|(_, m)| (m.path.ends_with(format!("use.{ext}")), m.line))
                        .collect::<Vec<_>>()
                },
            )
            .unwrap();
            let lines = walk
                .per_file
                .into_iter()
                .flatten()
                .map(|(in_use, line)| if in_use { line } else { 0 })
                .collect();
            (call, lines)
        })
        .collect();
    let want: Vec<(&str, Vec<u32>)> = cases
        .iter()
        .map(|&(_, _, call)| {
            let line = call.lines().position(|line| line.contains("fzz")).unwrap() + 1;
            (call, vec![u32::try_from(line).unwrap()])
        })
        .collect();
    assert_eq!(found, want);
}

/// A name is spelled the way its language spells it: with a non-ASCII
/// letter, a `$`, a shell function's `-`, or Ruby's and Elixir's
/// trailing `?` and `!`. The bloom pre-filter once read only ASCII
/// letters, digits and `_`, so it never held such a name and every file
/// was skipped before it was parsed (#375).
#[test]
fn call_sites_of_names_beyond_ascii_letters_digits_and_underscore_are_found() {
    let ruby = "class Order\n  def persist!\n    self.ok?\n  end\n\n  \
                def ok?\n    self.count!=0\n  end\nend\n\norder.persist!\n";
    let elixir = "defmodule Shop do\n  def show(id) do\n    Repo.get!(id)\n    \
                  valid?(id)\n  end\nend\n";
    for (file, source, target, want) in [
        ("order.rb", ruby, "persist!", &[(11, "<top-level>")][..]),
        ("order.rb", ruby, "ok?", &[(3, "Order.persist!")]),
        ("order.rb", ruby, "count", &[(7, "Order.ok?")]),
        ("shop.ex", elixir, "get!", &[(3, "Shop.show")]),
        ("shop.ex", elixir, "valid?", &[(4, "Shop.show")]),
        (
            "uni.py",
            "def größe():\n    return 1\n\ndef main():\n    return größe()\n",
            "größe",
            &[(5, "main")],
        ),
        (
            "uni.rs",
            "fn größe() -> u32 { 1 }\nfn main() { größe(); }\n",
            "größe",
            &[(2, "main")],
        ),
        (
            "http.js",
            "function $http() {}\nfunction main() { return $http(); }\n",
            "$http",
            &[(2, "main")],
        ),
        (
            "http.ts",
            "function $http(): void {}\nfunction main() { $http(); }\n",
            "$http",
            &[(2, "main")],
        ),
        (
            "A.scala",
            "object A {\n  def run$(): Int = 1\n  def main(): Int = run$()\n}\n",
            "run$",
            &[(3, "A.main")],
        ),
        (
            "A.java",
            "class A {\n  void run$() {}\n  void main() { run$(); }\n}\n",
            "run$",
            &[(3, "A.main")],
        ),
        (
            "run.sh",
            "my-helper() {\n  echo hi\n}\nmain() {\n  my-helper\n}\n",
            "my-helper",
            &[(5, "main")],
        ),
    ] {
        assert_eq!(
            caller_labels(file, source, target),
            labels(want),
            "{file}: {target}"
        );
    }
}

/// `//` and `/*` open comments only in the languages whose grammar says
/// so. Elsewhere they are code: Python's floor division, Ruby's empty
/// regex, Elixir's range step, the glob in a shell's `${p%/*}`. The bloom
/// pre-filter once read them as comments in every language, so it never
/// held a name called after one, and the walk skipped the file before it
/// was parsed (#418).
#[test]
fn a_call_after_a_slash_that_opens_no_comment_is_a_call_site() {
    let dir = tempfile::tempdir().unwrap();
    for (file, source) in [
        ("a.py", "def fmtx(n):\n    return str(n)\n"),
        ("b.py", "def main(a, b):\n    n = a // b; fmtx(n)\n"),
        ("a.sh", "fmtx() {\n  echo \"$1\"\n}\n"),
        ("b.sh", "main() {\n  d=${p%/*}\n  fmtx 1\n}\n"),
        (
            "b.rb",
            "def main(s)\n  s.split(//).map { |c| fmtx(c) }\nend\n",
        ),
        (
            "b.ex",
            "defmodule B do\n  def main, do: Enum.map(1..9//2, fn x -> A.fmtx(x) end)\nend\n",
        ),
    ] {
        std::fs::write(dir.path().join(file), source).unwrap();
    }
    let root = canonical::path(dir.path()).unwrap();
    let bloom = crate::bloom::BloomFilterCache::new();
    let targets: HashSet<String> = std::iter::once("fmtx".to_string()).collect();
    let found = find_callers_batch(
        &targets,
        Walk::new(&root, WalkConfig::default()),
        &bloom,
        None,
        |sites| {
            sites
                .into_iter()
                .map(|(_, m)| {
                    let file = crate::test_paths::relative(&m.path, &root);
                    (file, m.line, m.caller.to_string())
                })
                .collect::<Vec<_>>()
        },
    )
    .unwrap();
    let mut sites: Vec<(String, u32, String)> = found.per_file.into_iter().flatten().collect();
    sites.sort();
    let want = [
        ("b.ex", 2, "B.main"),
        ("b.py", 2, "main"),
        ("b.rb", 2, "main"),
        ("b.sh", 3, "main"),
    ]
    .map(|(file, line, caller)| (file.to_string(), line, caller.to_string()));
    assert_eq!(sites, want);
}

/// A regex literal's body is text: a quote or a `/*` in it opens no
/// string or comment. The bloom pre-filter once read such a quote or
/// marker as code, so it never held a name called after it, and the
/// walk skipped the file before it was parsed (#445).
#[test]
fn a_call_after_a_regex_literal_is_a_call_site() {
    let dir = tempfile::tempdir().unwrap();
    for (file, source) in [
        ("lib.js", "function fzz(s) { return s; }\n"),
        (
            "a.js",
            "function main(s) {\n  s = s.replace(/\\/*$/, \"\");\n  return fzz(s);\n}\n",
        ),
        (
            "b.js",
            "function other(s) {\n  s = s.replace(/'/g, \"\");\n  return fzz(s);\n}\n",
        ),
        ("c.js", "function plain(s) {\n  return fzz(s);\n}\n"),
        (
            "d.ts",
            "function d(s: string) {\n  const p = s.split(/[//]/); return fzz(p);\n}\n",
        ),
        (
            "e.tsx",
            "function e(s: string) {\n  s = s.replace(/`/g, \"\");\n  return fzz(s);\n}\n",
        ),
        ("lib.rb", "def fzz(s)\n  s\nend\n"),
        (
            "a.rb",
            "def m1(s)\n  s = s.gsub(/'/, \"\")\n  fzz(s)\nend\n",
        ),
        (
            "b.rb",
            "def m2(s)\n  s = s.gsub(%r{\"}, \"\")\n  fzz(s)\nend\n",
        ),
        (
            "b.ex",
            "defmodule B do\n  def m(s) do\n    s = Regex.replace(~r/'/, s, \"\")\n    A.fzz(s)\n  end\nend\n",
        ),
        (
            "a.swift",
            "func m(_ s: String) -> String {\n  let r = /'/\n  return fzz(s)\n}\n",
        ),
        (
            "b.swift",
            "func m2(_ s: String) -> String {\n  let r = #/'/#\n  return fzz(s)\n}\n",
        ),
        (
            "c.swift",
            "func m3(_ s: String) -> String {\n  let r = /\\/*$/\n  return fzz(s)\n}\n",
        ),
    ] {
        std::fs::write(dir.path().join(file), source).unwrap();
    }
    let root = canonical::path(dir.path()).unwrap();
    let bloom = crate::bloom::BloomFilterCache::new();
    let targets: HashSet<String> = std::iter::once("fzz".to_string()).collect();
    let found = find_callers_batch(
        &targets,
        Walk::new(&root, WalkConfig::default()),
        &bloom,
        None,
        |sites| {
            sites
                .into_iter()
                .map(|(_, m)| {
                    let file = crate::test_paths::relative(&m.path, &root);
                    (file, m.line, m.caller.to_string())
                })
                .collect::<Vec<_>>()
        },
    )
    .unwrap();
    let mut sites: Vec<(String, u32, String)> = found.per_file.into_iter().flatten().collect();
    sites.sort();
    let want = [
        ("a.js", 3, "main"),
        ("a.rb", 3, "m1"),
        ("a.swift", 3, "m"),
        ("b.ex", 4, "B.m"),
        ("b.js", 3, "other"),
        ("b.rb", 3, "m2"),
        ("b.swift", 3, "m2"),
        ("c.js", 2, "plain"),
        ("c.swift", 3, "m3"),
        ("d.ts", 2, "d"),
        ("e.tsx", 3, "e"),
    ]
    .map(|(file, line, caller)| (file.to_string(), line, caller.to_string()));
    assert_eq!(sites, want);
}

/// A Ruby percent literal and an Elixir sigil are delimited by a byte
/// of the writer's choice, and their bodies are text: a quote in one
/// opens no string. The bloom pre-filter once read their bodies as code,
/// so the quote opened a string that swallowed the names after it, and
/// the walk skipped the file before it was parsed (#459).
#[test]
fn a_call_after_a_percent_literal_or_sigil_is_a_call_site() {
    let dir = tempfile::tempdir().unwrap();
    for (file, source) in [
        ("lib.rb", "def fzz(s)\n  s\nend\n"),
        ("a.rb", "def main(s)\n  w = %w(don't stop)\n  fzz(s)\nend\n"),
        ("b.rb", "def other(s)\n  %w(don't stop)\n  fzz(s)\nend\n"),
        ("lib.ex", "defmodule L do\n  def fzz(s), do: s\nend\n"),
        (
            "a.ex",
            "defmodule A do\n  def main(s) do\n    x = ~s(it's)\n    L.fzz(s)\n  end\nend\n",
        ),
    ] {
        std::fs::write(dir.path().join(file), source).unwrap();
    }
    let root = canonical::path(dir.path()).unwrap();
    let bloom = crate::bloom::BloomFilterCache::new();
    let targets: HashSet<String> = std::iter::once("fzz".to_string()).collect();
    let found = find_callers_batch(
        &targets,
        Walk::new(&root, WalkConfig::default()),
        &bloom,
        None,
        |sites| {
            sites
                .into_iter()
                .map(|(_, m)| {
                    let file = crate::test_paths::relative(&m.path, &root);
                    (file, m.line, m.caller.to_string())
                })
                .collect::<Vec<_>>()
        },
    )
    .unwrap();
    let mut sites: Vec<(String, u32, String)> = found.per_file.into_iter().flatten().collect();
    sites.sort();
    let want = [
        ("a.ex", 4, "A.main"),
        ("a.rb", 3, "main"),
        ("b.rb", 3, "other"),
    ]
    .map(|(file, line, caller)| (file.to_string(), line, caller.to_string()));
    assert_eq!(sites, want);
}

/// A string may hold code: a JavaScript template's `${…}`, Ruby's
/// `#{…}`, a Python f-string's `{…}`, a shell's `$(…)`. The bloom
/// pre-filter once skipped such a string whole, so a file whose only
/// mention of a name was a call in one was skipped before it was parsed
/// (#398).
#[test]
fn a_call_inside_an_interpolated_string_is_a_call_site() {
    for (file, source, target, want) in [
        (
            "b.js",
            "function main(x) {\n  return `n=${fmtx(x)}`;\n}\n",
            "fmtx",
            &[(2, "main")][..],
        ),
        (
            "b.ts",
            "function main(x: number) {\n  return `a ${`b`} ${ {k: 1}.k } ${fmtx(x)}`;\n}\n",
            "fmtx",
            &[(2, "main")],
        ),
        (
            "b.tsx",
            "function Main(x: number) {\n  return <p>{`n=${fmtx(x)}`}</p>;\n}\n",
            "fmtx",
            &[(2, "Main")],
        ),
        (
            "b.rb",
            "def main(x)\n  \"n=#{fmtx(x)}\"\nend\n",
            "fmtx",
            &[(2, "main")],
        ),
        (
            "b.ex",
            "defmodule B do\n  def main(x) do\n    \"n=#{fmtx(x)}\"\n  end\nend\n",
            "fmtx",
            &[(3, "B.main")],
        ),
        (
            "B.kt",
            "fun main(x: Int): String {\n    return \"n=${fmtx(x)}\"\n}\n",
            "fmtx",
            &[(2, "main")],
        ),
        (
            "B.scala",
            "object B {\n  def main(x: Int): String = s\"n=${fmtx(x)}\"\n}\n",
            "fmtx",
            &[(2, "B.main")],
        ),
        (
            "b.swift",
            "func main(x: Int) -> String {\n    return \"n=\\(fmtx(x))\"\n}\n",
            "fmtx",
            &[(2, "main")],
        ),
        (
            "b.py",
            "def main(x):\n    return f\"n={fmtx(x)}\"\n",
            "fmtx",
            &[(2, "main")],
        ),
        (
            "B.cs",
            "static class B {\n    static string Main(int x) { return $\"n={Fmtx(x)}\"; }\n}\n",
            "Fmtx",
            &[(2, "B.Main")],
        ),
        (
            "b.sh",
            "main() {\n  echo \"n=$(fmtx 1)\"\n}\n",
            "fmtx",
            &[(2, "main")],
        ),
        (
            "b.sh",
            "main() {\n  n=`fmtx 1`\n}\n",
            "fmtx",
            &[(2, "main")],
        ),
        (
            "b.php",
            "<?php\nfunction main($a) {\n  return \"n={$a->fmtx(1)}\";\n}\n",
            "fmtx",
            &[(3, "main")],
        ),
    ] {
        assert_eq!(
            caller_labels(file, source, target),
            labels(want),
            "{file}: {source:?}"
        );
    }
}

/// Every Elixir definition is a `call` node, and so is the head it opens
/// with: `def build(attrs)` holds a `build(attrs)` call. A head is where
/// a function is defined, not where it is called, so only the calls in
/// bodies, pipes, guards and default arguments are its call sites (#377).
#[test]
fn an_elixir_definition_head_is_not_a_call_site() {
    let elixir = "defmodule M do\n\
                  \x20 def run(x) do\n\
                  \x20   x |> pub() |> priv()\n\
                  \x20   mac(x)\n\
                  \x20   macp(x)\n\
                  \x20   guard_p(x) && guardp_p(x)\n\
                  \x20   del(x)\n\
                  \x20   fetch!(x)\n\
                  \x20 end\n\
                  \x20 def pub(x \\\\ default()), do: x\n\
                  \x20 defp priv(x) when is_map(x), do: x\n\
                  \x20 defp priv(x), do: priv(Map.new(x))\n\
                  \x20 defmacro mac(x), do: x\n\
                  \x20 defmacrop macp(x) do\n\
                  \x20   x\n\
                  \x20 end\n\
                  \x20 defguard guard_p(x) when is_integer(x)\n\
                  \x20 defguardp guardp_p(x) when guard_p(x) and x > 0\n\
                  \x20 defdelegate del(x), to: Other\n\
                  \x20 def fetch!(id), do: id\n\
                  end\n";
    for (target, want) in [
        ("pub", &[(3, "M.run")][..]),
        ("priv", &[(3, "M.run"), (12, "M.priv")]),
        ("mac", &[(4, "M.run")]),
        ("macp", &[(5, "M.run")]),
        ("guard_p", &[(6, "M.run"), (18, "M.guardp_p")]),
        ("guardp_p", &[(6, "M.run")]),
        ("del", &[(7, "M.run")]),
        ("fetch!", &[(8, "M.run")]),
        ("default", &[(10, "M.pub")]),
        ("is_map", &[(11, "M.priv")]),
        ("is_integer", &[(17, "M.guard_p")]),
    ] {
        assert_eq!(
            caller_labels("m.ex", elixir, target),
            labels(want),
            "{target}"
        );
    }
}

/// Each `(line, label)` of the call sites of `target` in `file`.
pub(super) fn caller_labels(file: &str, source: &str, target: &str) -> Vec<(u32, String)> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(file), source).unwrap();
    let bloom = crate::bloom::BloomFilterCache::new();
    let targets: HashSet<String> = std::iter::once(target.to_string()).collect();
    let found = find_callers_batch(
        &targets,
        Walk::new(dir.path(), WalkConfig::default()),
        &bloom,
        None,
        |sites| {
            sites
                .into_iter()
                .map(|(_, m)| (m.line, m.caller.to_string()))
                .collect::<Vec<_>>()
        },
    )
    .unwrap();
    let mut labels: Vec<(u32, String)> = found.per_file.into_iter().flatten().collect();
    labels.sort();
    labels
}

pub(super) fn labels(pairs: &[(u32, &str)]) -> Vec<(u32, String)> {
    pairs.iter().map(|&(l, s)| (l, s.to_string())).collect()
}

/// Each call site of `target` in `source`, by line, with what `read`
/// takes from it.
fn sites(
    file: &str,
    source: &str,
    target: &str,
    read: fn(&CallerMatch) -> Option<&str>,
) -> Vec<(u32, Option<String>)> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(file), source).unwrap();
    let bloom = crate::bloom::BloomFilterCache::new();
    let targets: HashSet<String> = std::iter::once(target.to_string()).collect();
    let found = find_callers_batch(
        &targets,
        Walk::new(dir.path(), WalkConfig::default()),
        &bloom,
        None,
        |sites| {
            sites
                .into_iter()
                .map(|(_, m)| (m.line, read(&m).map(str::to_string)))
                .collect::<Vec<_>>()
        },
    )
    .unwrap();
    found.per_file.into_iter().flatten().collect()
}

/// A call site names the owner it is written through: a type, a module
/// or a variable, whatever separator its language uses. Through `self`,
/// `Self`, `this` or `cls` it names the owner of the function it sits
/// in. A bare call, or one through an expression, names none.
#[test]
fn a_call_site_names_the_owner_it_is_written_through() {
    let e = Some("Engine");
    let v = Some("e");
    for (file, source, target, want) in [
        (
            "m.rs",
            "impl Engine {\n    fn go(&self) {\n        self.run();\n        Self::run();\n    }\n}\n\
             fn drive(e: Engine) {\n    e.run();\n    Engine::run();\n    crate::m::Engine::run();\n    \
             run();\n    make().run();\n    self.run();\n}\n",
            "run",
            &[
                (3, e),
                (4, e),
                (8, v),
                (9, e),
                (10, e),
                (11, None),
                (12, None),
                (13, None),
            ][..],
        ),
        (
            "m.py",
            "class Engine:\n    def go(self):\n        self.run()\n\n\
             def drive(e):\n    e.run()\n    Engine.run(e)\n    run()\n",
            "run",
            &[(3, e), (6, v), (7, e), (8, None)],
        ),
        (
            "m.go",
            "package m\n\nfunc drive(e *Engine) {\n\te.Run()\n\tm.Run()\n\tRun()\n}\n",
            "Run",
            &[(4, v), (5, Some("m")), (6, None)],
        ),
        (
            "m.ts",
            "class Engine {\n  go() {\n    this.run();\n  }\n}\n\
             function drive(e: Engine) {\n  e.run();\n  e?.run();\n  run();\n}\n",
            "run",
            &[(3, e), (7, v), (8, v), (9, None)],
        ),
        (
            "M.java",
            "class M {\n  void drive(Engine e) {\n    e.run();\n    Engine.run();\n    run();\n  }\n}\n",
            "run",
            &[(3, v), (4, e), (5, None)],
        ),
        (
            "m.kt",
            "fun drive(e: Engine) {\n    e.run()\n    run()\n}\n",
            "run",
            &[(2, v), (3, None)],
        ),
        (
            "m.swift",
            "func drive(e: Engine) {\n    e.run()\n    run()\n}\n",
            "run",
            &[(2, v), (3, None)],
        ),
        (
            "M.cs",
            "class M {\n  void Drive(Engine e) {\n    e.Run();\n    Engine.Run();\n  }\n}\n",
            "Run",
            &[(3, v), (4, e)],
        ),
        (
            "m.php",
            "<?php\nfunction drive($e) {\n    $e->run();\n    $e?->run();\n    Engine::run();\n    run();\n}\n",
            "run",
            &[(3, Some("$e")), (4, Some("$e")), (5, e), (6, None)],
        ),
        (
            "m.rb",
            "def drive(e)\n  e.run\n  e&.run\n  Engine::run\nend\n",
            "run",
            &[(2, v), (3, v), (4, e)],
        ),
        (
            "m.ex",
            "defmodule M do\n  def drive(id) do\n    Shop.Repo.get!(id)\n    get!(id)\n  end\nend\n",
            "get!",
            &[(3, Some("Repo")), (4, None)],
        ),
        (
            "m.c",
            "void drive(struct engine *e) {\n    e->run();\n    run();\n}\n",
            "run",
            &[(2, v), (3, None)],
        ),
    ] {
        let want: Vec<(u32, Option<String>)> = want
            .iter()
            .map(|&(line, owner)| (line, owner.map(str::to_string)))
            .collect();
        assert_eq!(
            sites(file, source, target, CallerMatch::named_owner),
            want,
            "{file}"
        );
    }
}

/// What names the object or the type the code is in is each language's own:
/// PHP's `$this` and `static`, the name a Go method gives its receiver.
#[test]
fn a_call_on_the_object_the_code_is_in_names_its_type() {
    let own = Some("Engine");
    for (file, source, want) in [
        (
            "m.php",
            "<?php\nclass Engine {\n function go($o) {\n  $this->run();\n  $this?->run();\n  \
             static::run();\n  self::run();\n  parent::run();\n  $o->run();\n }\n}\n",
            &[own, own, own, own, Some("parent"), Some("$o")][..],
        ),
        (
            "m.go",
            "package m\nfunc (t *Engine) Go(o *Engine) {\n t.run()\n o.run()\n \
             f := func() { t.run() }\n}\nfunc free(t *Engine) { t.run() }\n",
            &[own, Some("o"), own, Some("t")],
        ),
        (
            "m.ex",
            "defmodule Engine do\n def go(), do: __MODULE__.run()\nend\n",
            &[own],
        ),
        (
            "m.js",
            "class Engine {\n go(self) {\n  this.run();\n  self.run();\n }\n}\n",
            &[own, Some("self")],
        ),
    ] {
        let sites = sites(file, source, "run", CallerMatch::named_owner);
        let named: Vec<_> = sites.iter().map(|(_, owner)| owner.as_deref()).collect();
        assert_eq!(named, want, "{file}");
    }
}

/// Rust's `self::` and `super::` name a module, by where the call is.
#[test]
fn a_call_through_the_module_around_it_names_that_module() {
    let till = "fn go() { self::run(); super::run(); }\n\
                impl Engine { fn go() { self::run(); Self::run(); } }\n\
                mod tests {\n fn a() { super::run(); }\n fn b() { assert!(super::run()); }\n \
                fn c() { self::run(); }\n mod inner { fn d() { super::run(); super::super::run(); } }\n}\n";
    let named = |file: &str| -> Vec<Option<String>> {
        let sites = sites(file, till, "run", CallerMatch::named_owner);
        sites.into_iter().map(|(_, owner)| owner).collect()
    };
    let want = |file: &'static str| {
        [
            file, "super", file, "Engine", file, file, "tests", "tests", file,
        ]
        .map(|name| Some(name.to_owned()))
    };
    assert_eq!(named("till.rs"), want("till"));
}

/// A name that starts at the root is written through what follows that, never
/// through the code before it.
#[test]
fn a_call_that_starts_at_the_root_is_not_written_through_what_precedes_it() {
    let cpp =
        "int drive(int n) {\n  n += ::run(1);\n  n += ::Engine::run(1);\n  return ::run(n);\n}\n";
    let php = "<?php function drive($n) {\n  $n = \\run(1);\n  $n = \\Engine\\run(1);\n  return \\run($n);\n}\n";
    for (file, source) in [("m.cpp", cpp), ("m.php", php)] {
        let sites = sites(file, source, "run", CallerMatch::named_owner);
        let engine = Some("Engine".to_owned());
        assert_eq!(sites, [(2, None), (3, engine), (4, None)], "{file}");
    }
}

/// Type arguments after the called name, and a cast of the object the code
/// is in, hide nothing of what the call is written through.
#[test]
fn a_call_site_names_its_owner_past_type_arguments_and_casts() {
    let own = Some("Engine");
    for (file, source, want) in [
        (
            "M.cs",
            "class Engine {\n void Go(B b) {\n  b.Run<int>();\n  N.Run<int>();\n  Run<int>();\n  ((IFile)this).Run();\n  ((IFile)b).Run();\n }\n}\n",
            &[Some("b"), Some("N"), None, own, None][..],
        ),
        (
            "m.cpp",
            "struct Engine {\n void go(B b) {\n  b.Run<int>();\n  N::Run<int>();\n  Run<int>();\n  ((Base*)this)->Run();\n }\n};\n",
            &[Some("b"), Some("N"), None, own],
        ),
        (
            "m.ts",
            "class Engine {\n go(b: B) {\n  b.Run<number>();\n  Run<number>();\n  (this as Base).Run();\n  (b as Base).Run();\n }\n}\n",
            &[Some("b"), None, own, None],
        ),
        (
            "M.java",
            "class Engine {\n void go(B b) {\n  ((Base) this).Run();\n  ((Base) b).Run();\n }\n}\n",
            &[own, None],
        ),
        (
            "m.kt",
            "class Engine {\n fun go(b: B) {\n  b.Run<Int>()\n  Run<Int>()\n  (this as Base).Run()\n }\n}\n",
            &[Some("b"), None, own],
        ),
        (
            "m.swift",
            "class Engine {\n func go(b: B) {\n  (self as Base).Run()\n  (b as Base).Run()\n }\n}\n",
            &[own, None],
        ),
        (
            "m.rs",
            "impl Engine {\n fn go(&self, b: B) {\n  b.Run::<u8>();\n  N::Run::<u8>();\n  Run::<u8>();\n }\n}\n",
            &[Some("b"), Some("N"), None],
        ),
    ] {
        let found = sites(file, source, "Run", CallerMatch::named_owner);
        let owners: Vec<Option<&str>> = found.iter().map(|(_, o)| o.as_deref()).collect();
        assert_eq!(owners, want, "{file}");
    }
}

/// Elixir's directives and definitions parse as calls. Only through a
/// module does one of their names call a function.
#[test]
fn an_elixir_keyword_is_no_call_site() {
    let source =
        "defmodule A do\n  use GenServer\n  import B\n  def go(x), do: Repo.import(x)\nend\n";
    assert_eq!(caller_labels("a.ex", source, "use"), []);
    assert_eq!(caller_labels("a.ex", source, "def"), []);
    assert_eq!(
        caller_labels("a.ex", source, "import"),
        labels(&[(4, "A.go")])
    );
}

/// A call site's head is the first name it is written with, whatever
/// separators follow it, or the called name when the call is bare. A
/// call that an expression starts has none.
#[test]
fn a_call_sites_head_is_the_first_name_it_is_written_with() {
    fn head(m: &CallerMatch) -> Option<&str> {
        m.head.as_deref()
    }
    for (file, source, target, want) in [
        (
            "m.rs",
            "fn drive(e: Engine) {\n    crate::m::Engine::run();\n    e.run();\n    run();\n    make().run();\n    make().e.run();\n}\n",
            "run",
            &[
                (2, Some("crate")),
                (3, Some("e")),
                (4, Some("run")),
                (5, None),
                (6, None),
            ][..],
        ),
        (
            "m.go",
            "package m\n\nfunc drive() {\n\tjson.API.Marshal(1)\n\tjson.Get()[0].Marshal(1)\n}\n",
            "Marshal",
            &[(4, Some("json")), (5, None)],
        ),
        (
            "m.php",
            "<?php\nfunction drive() {\n    $this->engine?->run();\n}\n",
            "run",
            &[(3, Some("$this"))],
        ),
        (
            "m.ex",
            "defmodule M do\n  def drive(id) do\n    Shop.Repo.get!(id)\n  end\nend\n",
            "get!",
            &[(3, Some("Shop"))],
        ),
    ] {
        let want: Vec<(u32, Option<String>)> = want
            .iter()
            .map(|&(line, head)| (line, head.map(str::to_string)))
            .collect();
        assert_eq!(sites(file, source, target, head), want, "{file}");
    }
}

/// A call in a local variable's initializer is made by the function that
/// declares the variable, so it carries that function's name. A
/// top-level binding has no function around it and keeps its own name.
#[test]
fn a_call_in_a_local_initializer_is_labelled_by_its_function() {
    let ts = "function target() { return 1; }\n\
              function outer() {\n\
              \x20 const result = target();\n\
              \x20 let other = target(), more = 2;\n\
              \x20 var legacy = target();\n\
              \x20 function nested() { const result = target(); return result; }\n\
              }\n\
              class Service {\n\
              \x20 run() { const result = target(); return result; }\n\
              }\n\
              function* generate() { const value = target(); yield value; }\n\
              const topLevel = target();\n";
    assert_eq!(
        caller_labels("calls.ts", ts, "target"),
        labels(&[
            (3, "outer"),
            (4, "outer"),
            (5, "outer"),
            (6, "nested"),
            (9, "Service.run"),
            (11, "generate"),
            (12, "topLevel"),
        ])
    );

    let rust = "fn rust_target() -> u32 { 1 }\n\
                fn rust_outer() -> u32 {\n\
                \x20   const LOCAL: u32 = rust_target();\n\
                \x20   static S: u32 = rust_target();\n\
                \x20   LOCAL + S\n\
                }\n\
                const TOP: u32 = rust_target();\n";
    assert_eq!(
        caller_labels("lib.rs", rust, "rust_target"),
        labels(&[(3, "rust_outer"), (4, "rust_outer"), (7, "TOP")])
    );

    // A function value is labelled by its own name or the name it is
    // bound to; an anonymous callback belongs to what is around it.
    let js = "res.send = function send(body) {\n\
                var file = target(body);\n\
              };\n\
              app.handle = function (req) {\n\
                const out = target(req);\n\
              };\n\
              function outer() {\n\
                const cb = () => target();\n\
                [1].map(function () { const v = target(); });\n\
              }\n\
              const api = { load: function () { const v = target(); } };\n\
              describe('x', () => { const app = target(); });\n";
    assert_eq!(
        caller_labels("lib.js", js, "target"),
        labels(&[
            (2, "res.send"),
            (5, "app.handle"),
            (8, "cb"),
            (9, "outer"),
            (11, "load"),
            (12, "<top-level>"),
        ])
    );

    let bash = "target() { echo hi; }\nouter() {\n  value=$(target)\n  echo \"$value\"\n}\n";
    assert_eq!(
        caller_labels("run.sh", bash, "target"),
        labels(&[(3, "outer")])
    );
}

/// A method's label names the type it belongs to, however the language
/// attaches it: a Rust `impl` block, a Go receiver, or a C++ definition
/// outside its class.
#[test]
fn a_method_label_names_its_type() {
    let rust = "struct A;\nimpl A {\n    fn run(&self) { go(); }\n}\n\
                impl<T> Wrap<T> {\n    fn run(&self) { go(); }\n}\n";
    assert_eq!(
        caller_labels("m.rs", rust, "go"),
        labels(&[(3, "A.run"), (6, "Wrap.run")])
    );

    let go = "package p\n\ntype Context struct{}\n\n\
              func (c *Context) reset() { work() }\n\n\
              func (r JSON) Render() error { work(); return nil }\n";
    assert_eq!(
        caller_labels("ctx.go", go, "work"),
        labels(&[(5, "Context.reset"), (7, "JSON.Render")])
    );

    let cpp = "struct B { int run(); };\nint B::run() { return go(); }\n";
    assert_eq!(caller_labels("b.cpp", cpp, "go"), labels(&[(2, "B.run")]));
}

/// A file skipped for size is listed only when it names a target as a
/// whole word: `renew` holds the text `new`, but no call of `new`.
#[test]
fn a_big_file_is_listed_only_when_it_names_a_target_as_a_word() {
    let dir = tempfile::tempdir().unwrap();
    let limit = usize::try_from(crate::source::MAX_FILE_SIZE).unwrap();
    let pad = "// padding line to push the file over the size limit\n".repeat(limit / 50 + 1);
    std::fs::write(
        dir.path().join("word.rs"),
        format!("{pad}fn a() {{ new(); }}\n"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("part.rs"),
        format!("{pad}fn b() {{ renew(); }}\n"),
    )
    .unwrap();
    let bloom = crate::bloom::BloomFilterCache::new();
    let targets: HashSet<String> = std::iter::once("new".to_string()).collect();
    let walk = find_callers_batch(
        &targets,
        Walk::new(dir.path(), WalkConfig::default()),
        &bloom,
        None,
        |s| s.len(),
    )
    .unwrap();
    let names: Vec<_> = walk
        .skipped_large
        .iter()
        .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["word.rs"]);
}

/// What `find_callers_batch` returns of the calls of `go` in `files` files
/// with two each.
fn walk_of_go(files: usize, limit: Option<usize>, threads: usize) -> CallerWalk<PathBuf> {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..files {
        let file = dir.path().join(format!("{n:03}.rs"));
        std::fs::write(file, "fn a() {\n    go();\n    go();\n}\n").unwrap();
    }
    let config = WalkConfig {
        threads: std::num::NonZeroUsize::new(threads),
        ..WalkConfig::default()
    };
    let limits = limit.map(|limit| HashMap::from([("go".to_owned(), limit)]));
    find_callers_batch(
        &HashSet::from(["go".to_owned()]),
        Walk::new(dir.path(), config),
        &crate::bloom::BloomFilterCache::new(),
        limits.as_ref(),
        |sites| sites[0].1.path.strip_prefix(dir.path()).unwrap().to_owned(),
    )
    .unwrap()
}

/// A target is retired exactly when the walk found its limit of sites
/// with files left to read, so a caller labels a count a lower bound only
/// when it may be one.
#[test]
fn a_target_is_retired_when_the_walk_stops_looking_for_it() {
    let retired = |files, limit| !walk_of_go(files, limit, 2).retired.is_empty();
    assert!(!retired(ROUND + 1, None));
    assert!(!retired(ROUND + 1, Some(2 * ROUND + 1)), "under the limit");
    assert!(retired(ROUND + 1, Some(2 * ROUND)));
    assert!(!retired(ROUND, Some(1)), "every file was read");
}

/// A walk that stops early has read the same files on every run: which
/// ones once hung on what each thread had come by.
#[test]
fn a_walk_that_stops_early_reads_the_same_files_on_any_threads() {
    let read = |threads| walk_of_go(3 * ROUND, Some(2 * ROUND + 1), threads).per_file;
    let first: Vec<PathBuf> = (0..2 * ROUND)
        .map(|n| format!("{n:03}.rs").into())
        .collect();
    assert_eq!(read(1), first);
    assert_eq!(read(6), first);
}

/// The side of a merge conflict that the parse left out is named with the
/// targets called there, also when no other line calls one.
#[test]
fn a_call_on_the_unread_side_of_a_conflict_is_named() {
    let text = UNREAD_THEIRS_FIXTURE.replace("    shared();\n>>>", "    theirs_only();\n>>>");
    for (target, sites) in [("shared", 1), ("theirs_only", 0)] {
        let text = if sites == 0 {
            &text
        } else {
            UNREAD_THEIRS_FIXTURE
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, text).unwrap();
        let walked = find_callers_batch(
            &HashSet::from([target.to_owned()]),
            Walk::new(dir.path(), WalkConfig::default()),
            &crate::bloom::BloomFilterCache::new(),
            None,
            |sites| sites.len(),
        )
        .unwrap();
        assert_eq!(walked.per_file.iter().sum::<usize>(), sites, "{target}");
        let unread = UnreadSide {
            path,
            lines: LineRange::new(7, 8).unwrap(),
            name: target.to_owned(),
        };
        assert_eq!(walked.unread_sides, [unread]);
    }
}

/// Each target has its own limit: a busy one is retired while the walk
/// goes on to count every site of a quiet one, and a target with no
/// limit is never retired (#485).
#[test]
fn a_retired_target_leaves_the_walk_going_for_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let busy = "fn c() {\n    busy();\n    busy();\n    busy();\n}\n";
    for i in 0..=ROUND {
        std::fs::write(dir.path().join(format!("c{i:02}.rs")), busy).unwrap();
    }
    std::fs::write(
        dir.path().join("zz.rs"),
        "fn q() {\n    quiet();\n    quiet();\n    free();\n}\n",
    )
    .unwrap();
    let bloom = crate::bloom::BloomFilterCache::new();
    let targets: HashSet<String> = ["busy", "quiet", "free"]
        .into_iter()
        .map(String::from)
        .collect();
    let limits: HashMap<String, usize> = [("busy".to_string(), 5), ("quiet".to_string(), 5)]
        .into_iter()
        .collect();
    let walked = find_callers_batch(
        &targets,
        Walk::new(dir.path(), WalkConfig::default()),
        &bloom,
        Some(&limits),
        |sites| sites.into_iter().map(|(t, _)| t).collect::<Vec<_>>(),
    )
    .unwrap();

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for target in walked.per_file.into_iter().flatten() {
        *counts.entry(target).or_default() += 1;
    }
    assert!(counts["busy"] >= 5, "{counts:?}");
    assert_eq!(counts["quiet"], 2, "{counts:?}");
    assert_eq!(counts["free"], 1, "{counts:?}");
    assert_eq!(
        walked.retired,
        std::iter::once("busy".to_string()).collect::<HashSet<_>>()
    );
}
