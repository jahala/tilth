//! The names a map shows beside a code file.

use std::collections::HashSet;
use std::path::Path;

use tilth_core::program::source::read_source;
use tilth_core::{
    FileType, LineRange, Outline, OutlineKind, Parsed, detect_file_type,
    detect_file_type_with_content,
};

/// What a map says that a file defines.
#[derive(Clone, Default)]
pub(super) struct Defines {
    pub(super) names: Vec<String>,
    /// The lines of each side of a merge conflict that defines more and was
    /// not read.
    pub(super) unread_sides: Vec<LineRange>,
}

/// What the file at `path` defines; nothing when it is no code file or
/// cannot be read, since one such file is no reason to draw no map.
pub(super) fn read(path: &Path) -> Defines {
    let FileType::Code(_) = detect_file_type(path) else {
        return Defines::default();
    };
    let Ok(Some(content)) = read_source(path) else {
        return Defines::default();
    };
    let FileType::Code(lang) = detect_file_type_with_content(path, &content) else {
        return Defines::default();
    };
    Parsed::new(content, lang).map_or_else(Defines::default, |parsed| {
        let outline = Outline::of(&parsed, path);
        Defines {
            names: names(&outline),
            unread_sides: outline.unread_sides,
        }
    })
}

/// The names of a code file: every entry of its outline, members after their
/// holder, as the outline names it. Imports are left out, written as one or
/// bound to a name (`const fs = require("fs")`), and so is an export of no
/// declaration or clause, which holds its statement where a name would be
/// (`export default router;`).
fn names(outline: &Outline) -> Vec<String> {
    let imported: HashSet<u32> = outline.imports.iter().map(|i| i.start_line).collect();
    let mut names = Vec::new();
    let mut pending: Vec<_> = outline.entries.iter().rev().collect();
    while let Some(entry) = pending.pop() {
        let named = match entry.kind {
            OutlineKind::Import => false,
            OutlineKind::Export if entry.signature.is_none() => false,
            _ => !imported.contains(&entry.start_line),
        };
        if named {
            names.push(match entry.kind {
                OutlineKind::Impl => format!("impl {}", entry.name),
                _ => entry.name.clone(),
            });
        }
        pending.extend(entry.children.iter().rev());
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names read from `file`, which holds `source`.
    fn names_in(file: &str, source: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        std::fs::write(&path, source).unwrap();
        read(&path).names.join(", ")
    }

    /// One small file per language with a grammar, and the name of each
    /// definition at its top level.
    const DEFINITIONS: [(&str, &str, &[&str]); 17] = [
        (
            "lib.rs",
            "struct S;\nenum E { A }\ntrait T {}\ntype A = u8;\nconst C: u8 = 0;\nstatic V: u8 = 0;\nfn f() {}\nmod m {}\n",
            &["S", "E", "T", "A", "C", "V", "f", "m"],
        ),
        (
            "app.ts",
            "interface I {}\ntype A = number;\nenum E { X }\nclass C {}\nfunction f() {}\nexport const h = 1;\nlet n = 0;\n",
            &["I", "A", "E", "C", "f", "h", "n"],
        ),
        (
            "view.tsx",
            "export function App() { return <div />; }\nconst Card = () => <p />;\n",
            &["App", "Card"],
        ),
        (
            "app.js",
            "class C {}\nfunction f() {}\nconst g = () => 1;\nexport { f as run };\n",
            &["C", "f", "g", "run"],
        ),
        (
            "app.py",
            "class C:\n    pass\n\ndef f():\n    pass\n",
            &["C", "f"],
        ),
        (
            "main.go",
            tilth_core::program::fixtures::GO_DECLARATIONS_FIXTURE,
            &[
                "StatusActive",
                "StatusInactive",
                "Version",
                "GlobalCounter",
                "Server",
                "NewServer",
            ],
        ),
        (
            "App.java",
            "class C {}\ninterface I {}\nenum E { A }\n",
            &["C", "I", "E"],
        ),
        (
            "App.scala",
            "trait T\nclass C\nobject O\nenum E {\n  case A\n}\ntype A = Int\n",
            &["T", "C", "O", "E", "A"],
        ),
        (
            "shapes.c",
            tilth_core::program::fixtures::C_DEFINITIONS_FIXTURE,
            &[
                "point",
                "number",
                "color",
                "point_t",
                "compare_fn",
                "add",
                "make",
                "label",
                "pick",
                "origin",
                "main",
            ],
        ),
        (
            "shapes.cpp",
            tilth_core::program::fixtures::CPP_DEFINITIONS_FIXTURE,
            &[
                "ref", "Shape", "sides", "geo", "biggest", "c_entry", "Size", "Mode",
            ],
        ),
        (
            "app.rb",
            "module M\nend\n\nclass C\nend\n\ndef f\nend\n",
            &["M", "C", "f"],
        ),
        (
            "app.php",
            "<?php\ninterface I {}\ntrait T {}\nclass C {}\nfunction f() {}\n",
            &["I", "T", "C", "f"],
        ),
        (
            "App.swift",
            "protocol P {}\nstruct S {}\nclass C {}\nenum E {}\nfunc f() {}\nlet limit = 1\n",
            &["P", "S", "C", "E", "f", "limit"],
        ),
        (
            "App.kt",
            "interface I\nclass C\nobject O\nfun f() {}\nval v = 1\n",
            &["I", "C", "O", "f", "v"],
        ),
        (
            "App.cs",
            "namespace N {\n  class C {}\n  interface I {}\n  struct S {}\n  enum E {}\n}\n",
            &["N", "C", "I", "S", "E"],
        ),
        (
            "app.ex",
            "defmodule M do\n  def f, do: 1\nend\n\ndefprotocol P do\nend\n",
            &["M", "P"],
        ),
        (
            "run.sh",
            "f() { :; }\nfunction g { :; }\nNAME=1\n",
            &["f", "g", "NAME"],
        ),
    ];

    #[test]
    fn every_top_level_definition_is_listed_in_each_language() {
        let mut missing = Vec::new();
        for (file, source, defined) in DEFINITIONS {
            let listed = names_in(file, source);
            let listed: Vec<_> = listed.split(", ").collect();
            let absent: Vec<_> = defined.iter().filter(|d| !listed.contains(d)).collect();
            if !absent.is_empty() {
                missing.push(format!("{file}: {absent:?} not in {listed:?}"));
            }
        }
        assert!(missing.is_empty(), "{}", missing.join("\n"));
    }

    #[test]
    fn kotlin_functions_and_objects_are_listed() {
        let source = "fun main() {}\n\nobject Registry {\n    fun add(x: Int) {}\n}\n\nclass Engine {\n    fun run() {}\n}\n";
        assert_eq!(
            names_in("App.kt", source),
            "main, Registry, add, Engine, run"
        );
    }

    #[test]
    fn typescript_exported_bindings_are_listed() {
        let source = "export const handler = () => 1;\nexport let count = 0;\n";
        assert_eq!(names_in("handler.ts", source), "handler, count");
    }

    #[test]
    fn imports_and_bindings_of_a_require_are_not_listed() {
        let source =
            "import fs from \"fs\";\nconst path = require(\"path\");\n\nfunction app() {}\n";
        assert_eq!(names_in("app.js", source), "app");
    }

    /// An export of no declaration or clause holds its statement where a
    /// name would be.
    #[test]
    fn a_default_export_of_a_name_lists_the_name_once() {
        let source = "const router = 1;\nexport default router;\n";
        assert_eq!(names_in("router.ts", source), "router");
    }

    /// The name of an impl's type alone reads as a second definition of it.
    #[test]
    fn an_impl_is_listed_as_an_impl() {
        let source = "struct Till;\nimpl Till {\n    fn ring() {}\n}\nimpl Clone for Till {}\n";
        assert_eq!(
            names_in("till.rs", source),
            "Till, impl Till, ring, impl Till"
        );
    }

    /// A doc that names a kind (`fn`, `struct`) put a word of the doc in
    /// the map in place of the symbol.
    #[test]
    fn a_doc_naming_a_kind_is_not_read_as_the_symbol() {
        let source = "/// A flag, as a struct or fn that parses.\ntrait Flag {}\n\nfn plain() {}\n";
        assert_eq!(names_in("flag.rs", source), "Flag, plain");
    }
}
