//! Modules use only the modules below them.
//!
//! `PROGRAM` is the order of the program's modules, `LIBRARY` that of
//! `tilth-core`'s, and `LANG` and `SEARCH` those of two of its folders. The
//! test reads the production code of every module each crate declares and
//! fails on a path that does not go down an order, and on a module the order
//! does not name. `main.rs` is a crate of its own above the program's
//! library, so the compiler holds it there.

use crate::source::{files, production, File, Token};

/// The modules of a crate, or of a folder of one, a line of them at a time,
/// from the bottom up. A module uses those of the lines before its own; those
/// of one line do not use each other.
type Order = &'static [&'static [&'static str]];

/// The file that declares an ordered folder's modules: `lib.rs` or `mod.rs`.
const ROOT: &str = "the root";

/// What several tools share stands below them all, and a tool on the first line
/// of tools its uses allow.
const PROGRAM: Order = &[
    // They use nothing of the program.
    &["exit", "types", "diag", "util", "config", "strip"],
    // Each has an error, which gives its exit code.
    &["git", "scope"],
    &["timeout", "format"],
    // The cut of an answer to its budget.
    &["fit"],
    // Why a read, a search or a grok failed.
    &["error"],
    &["budget"],
    // The tools that use no other.
    &["read", "list", "deps", "map", "overview", "install"],
    // They show a file as `read` does.
    &["diff", "search"],
    // They build on a search or a diff.
    &["grok", "blast", "classify"],
    &["write"],
    &["mcp"],
    &[ROOT],
];

/// `tilth-core`, from plain data up to the questions asked across files.
const LIBRARY: Order = &[
    // They use nothing of the library. The last is for the tests of both crates.
    &["types", "canonical", "shown", "conflict", "test_readers"],
    &["error", "source"],
    // A text and a grammar give a tree.
    &["parser"],
    &["manifests"],
    // What is true of each language.
    &["lang"],
    // A text, its language and its tree.
    &["parsed"],
    &["test_structure", "imports", "index"],
    &["outline"],
    &["cache"],
    &["search"],
    &[ROOT],
];

/// The languages stand between what `spec` is made of and `table`, which finds
/// one by its `Lang`.
const LANG: Order = &[
    // What the node kinds of all grammars have in common.
    &["treesitter"],
    &["detection", "import_rules", "entries", "test_calls"],
    &["definitions"],
    &["spec"],
    &[
        "bash",
        "c",
        "csharp",
        "dockerfile",
        "elixir",
        "go",
        "java",
        "javascript",
        "make",
        "php",
        "python",
        "ruby",
        "rust",
        "scala",
        "swift",
    ],
    // Each reads a rule of the language it shares a family with.
    &["cpp", "kotlin", "typescript"],
    &["tsx"],
    &["table"],
    &[ROOT],
];

/// Where things are, then who calls whom, then what that says of files.
const SEARCH: Order = &[
    &["walk", "bloom_walk", "callee_query", "scope", "siblings"],
    &["callers", "callees"],
    &["deps"],
    &[ROOT],
];

/// A folder, by the path of its module from the crate's root (empty for the
/// crate itself), and the order of its modules.
type Folder = (&'static [&'static str], Order);

/// Each crate, by its root file, and its folders with an order.
const CRATES: &[(&str, &[Folder])] = &[
    ("src/lib.rs", &[(&[], PROGRAM)]),
    (
        "crates/tilth-core/src/lib.rs",
        &[(&[], LIBRARY), (&["lang"], LANG), (&["search"], SEARCH)],
    ),
];

/// A path from the crate's root, and the line that names it.
struct Named {
    path: Vec<String>,
    line: usize,
}

/// Every path from the crate's root that `code`, of the module at `home`,
/// names: `a::f` and `b` of `crate::{a::f, b}`, and `a::f` of a `super::a::f`
/// whose `super` is the root.
fn named(code: &[Token], home: &[String]) -> Vec<Named> {
    let mut names = Vec::new();
    let mut supers = 0;
    for (at, token) in code.iter().enumerate() {
        match token.text {
            "super" => supers += 1,
            "::" => continue,
            _ => supers = 0,
        }
        let base = match token.text {
            "crate" => Some(0),
            // More than one `super` starts at the last of them.
            "super" if code.get(at + 2).is_none_or(|next| next.text != "super") => {
                token.depth.checked_sub(supers)
            }
            _ => None,
        };
        // A module inside the file is the file's own.
        let Some(start) = base.and_then(|depth| home.get(..depth)) else {
            continue;
        };
        if let [colons, tree @ ..] = &code[at + 1..] {
            if colons.text == "::" {
                leaves(tree, start, &mut names);
            }
        }
    }
    names
}

/// Adds the path to each leaf of the `use` tree, or the one path, that `tree`
/// begins with, each below `start`.
fn leaves(tree: &[Token], start: &[String], names: &mut Vec<Named>) {
    let mut path = start.to_vec();
    // How much of `path` leads to each open brace.
    let mut open: Vec<usize> = Vec::new();
    let mut expects_name = true;
    let mut line = 0;
    for token in tree {
        match token.text {
            "::" => expects_name = true,
            "{" if expects_name => {
                open.push(path.len());
                expects_name = true;
            }
            "," | "}" if !open.is_empty() => {
                if open.last().is_some_and(|&len| path.len() > len) {
                    names.push(Named {
                        path: path.clone(),
                        line,
                    });
                }
                if token.text == "}" {
                    open.pop();
                }
                let Some(&len) = open.last() else { return };
                path.truncate(len);
                expects_name = true;
            }
            word if expects_name
                && word.starts_with(|c: char| c.is_alphabetic() || "_*".contains(c)) =>
            {
                path.push(word.to_owned());
                line = token.line;
                expects_name = false;
            }
            // `as` and the name after it.
            _ if !open.is_empty() => {}
            _ => break,
        }
    }
    names.push(Named { path, line });
}

/// The module of `folder` that `path` leads into, [`ROOT`] for `folder`
/// itself and `None` outside it.
fn module_in<'p>(folder: &[&str], path: &'p [String]) -> Option<&'p str> {
    let (above, below) = path.split_at_checked(folder.len())?;
    (above == folder).then(|| below.first().map_or(ROOT, String::as_str))
}

/// Each way the modules of `folder`, in the crate of `files`, break their
/// order.
fn faults(files: &[File], folder: &[&str], order: Order) -> Vec<String> {
    let line_of = |module: &str| order.iter().position(|line| line.contains(&module));
    let mut faults = Vec::new();
    let mut modules = Vec::new();
    for file in files {
        let Some(module) = module_in(folder, &file.module) else {
            continue;
        };
        if file.module.len() <= folder.len() + 1 {
            modules.push(module);
        }
        for named in named(&file.code(), &file.module) {
            let Some(used) = module_in(folder, &named.path) else {
                continue;
            };
            // What is no module of the order is an item of the root.
            let used = line_of(used).map_or(ROOT, |_| used);
            let goes_down = line_of(module).is_none_or(|own| line_of(used) < Some(own));
            if used != module && !goes_down {
                let (file, line, path) = (file.path.display(), named.line, named.path.join("::"));
                faults.push(format!("{file}:{line}: {module} -> crate::{path}"));
            }
        }
    }
    let ordered: Vec<&str> = order.concat();
    for root in files.iter().filter(|file| file.module == folder) {
        let root = root.path.display();
        for module in modules.iter().filter(|m| !ordered.contains(m)) {
            faults.push(format!("{root}: {module} is not in the order"));
        }
        for name in ordered.iter().filter(|name| !modules.contains(name)) {
            faults.push(format!("{root}: {name} is in the order and is no module"));
        }
    }
    faults.sort_unstable();
    faults
}

#[test]
fn every_module_uses_only_modules_below_it() {
    let mut found = Vec::new();
    for (root_file, folders) in CRATES {
        let files = files(root_file);
        for (folder, order) in *folders {
            found.extend(faults(&files, folder, order));
        }
    }
    assert!(
        found.is_empty(),
        "modules break their order:\n{}",
        found.join("\n")
    );
}

#[test]
fn every_path_from_the_root_is_seen() {
    let source = "\
        use crate::one;\n\
        use crate::{two::{x, y as z}, three, four::*};\n\
        use super::five::f;\n\
        pub(in crate::six) fn f() { crate::seven::f::<crate::eight::T>() }\n\
        mod inner {\n\
            use super::own;\n\
            use super::super::nine;\n\
            mod deeper { use super::inner; }\n\
        }\n\
        fn g() { println!(\"{}\", crate::ten::f(self::own::f(), super::eleven)); }\n\
        fn h() { for t in crate::thirteen::T { one::two(t, three) } }\n\
        // crate::comment\n\
        const TEXT: &str = \"crate::text\";\n\
        #[cfg(test)]\n\
        #[expect(lint)]\n\
        mod tests { use crate::tests; }\n\
        #[cfg(test)]\n\
        use crate::tests;\n\
        pub(crate) use crate::twelve::{self, {a::b}};\n";
    let paths: Vec<String> = named(&production(source, 1), &["home".to_owned()])
        .iter()
        .map(|named| named.path.join("::"))
        .collect();
    assert_eq!(
        paths,
        [
            "one",
            "two::x",
            "two::y",
            "three",
            "four::*",
            "five::f",
            "six",
            "seven::f",
            "eight::T",
            "home::own",
            "nine",
            "ten::f",
            "eleven",
            "thirteen::T",
            "twelve::self",
            "twelve::a::b",
        ]
    );
}
