//! A crate's modules use only the modules below them.
//!
//! `PROGRAM` is the order of the program's modules. The test reads the
//! production code of every module `src/lib.rs` declares and fails on a path
//! that does not go down the order, and on a module the order does not name.
//! `main.rs` is a crate of its own above the library, so the compiler holds
//! it there.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]

use std::path::Path;

use tilth_core::lang::outline::outline_language;
use tilth_core::Lang;

/// A crate's modules, a line of them at a time, from the bottom up. A module
/// uses those of the lines before its own; those of one line do not use each
/// other.
type Order = &'static [&'static [&'static str]];

/// The module that is a crate's root file.
const ROOT: &str = "lib";

/// What several tools share stands below them all, and a tool on the first line
/// of tools its uses allow.
const PROGRAM: Order = &[
    // They use nothing of the program.
    &["types", "diag", "util", "config", "git", "scope", "strip"],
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

/// The source directory of each crate with an order.
const CRATES: &[(&str, Order)] = &[("src", PROGRAM)];

/// A word or sign of a file's code.
struct Token<'a> {
    text: &'a str,
    line: usize,
    /// How many modules it is in, the crate's root not counted.
    depth: usize,
}

/// The production code of a file whose top level is `depth` modules deep:
/// no comment, no literal and no `#[cfg(test)]` item.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
fn production(source: &str, depth: usize) -> Vec<Token<'_>> {
    fn collect<'a>(
        node: tree_sitter::Node,
        depth: usize,
        source: &'a str,
        code: &mut Vec<Token<'a>>,
    ) {
        if node.child_count() == 0 {
            code.push(Token {
                text: &source[node.byte_range()],
                line: node.start_position().row + 1,
                depth,
            });
        }
        let depth = depth + usize::from(node.kind() == "mod_item");
        let mut for_tests = false;
        for child in node.children(&mut node.walk()) {
            let kind = child.kind();
            if kind == "attribute_item" {
                for_tests |= &source[child.byte_range()] == "#[cfg(test)]";
            } else if !kind.ends_with("comment") && !kind.ends_with("literal") {
                if !for_tests {
                    collect(child, depth, source, code);
                }
                for_tests = false;
            }
        }
    }
    let rust = outline_language(Lang::Rust).expect("Rust has a grammar");
    let tree = tilth_core::parsed::tree(&rust, source).expect("the file parses");
    let mut code = Vec::new();
    collect(tree.root_node(), depth, source, &mut code);
    code
}

/// What `code` names at the crate's root: `a` and `b` of `crate::{a::f, b}`,
/// and `a` of a `super::a` whose `super` is the root.
fn named_at_root<'c, 'a>(code: &'c [Token<'a>]) -> Vec<&'c Token<'a>> {
    let mut names = Vec::new();
    let mut supers = 0;
    for (at, token) in code.iter().enumerate() {
        match token.text {
            "super" => supers += 1,
            "::" => continue,
            _ => supers = 0,
        }
        let is_root = token.text == "crate" || (supers > 0 && supers == token.depth);
        let after = match &code[at + 1..] {
            [colons, after @ ..] if is_root && colons.text == "::" => after,
            _ => continue,
        };
        let mut open = 0;
        let mut starts = true;
        for token in after {
            match token.text {
                "{" => open += 1,
                "}" => open -= 1,
                "," => starts = open == 1,
                _ if starts => {
                    names.push(token);
                    starts = false;
                }
                _ => {}
            }
            if open == 0 {
                break;
            }
        }
    }
    names
}

/// The modules `code` declares whose code is in a file of its own.
fn declared<'a>(code: &[Token<'a>]) -> Vec<&'a str> {
    code.windows(3)
        .filter(|words| words[0].text == "mod" && words[2].text == ";")
        .map(|words| words[1].text)
        .collect()
}

/// Each way the crate in `src` breaks its order.
fn faults(src: &str, order: Order) -> Vec<String> {
    let line_of = |module: &str| order.iter().position(|line| line.contains(&module));
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut faults = Vec::new();
    let mut modules = vec![ROOT.to_owned()];
    // Each file with the directory of its modules, how many modules deep it
    // is, and the module at the crate's root that holds it.
    let mut files = vec![(
        Path::new(src).join("lib.rs"),
        Path::new(src).to_path_buf(),
        0,
        ROOT.to_owned(),
    )];
    while let Some((file, dir, depth, module)) = files.pop() {
        let shown = file.display();
        let source = std::fs::read_to_string(root.join(&file))
            .unwrap_or_else(|e| panic!("read {shown}: {e}"));
        let code = production(&source, depth);
        for token in named_at_root(&code) {
            // What is no module of the order is an item of the root.
            let used = line_of(token.text).map_or(ROOT, |_| token.text);
            let goes_down = line_of(&module).is_none_or(|own| line_of(used) < Some(own));
            if used != module && !goes_down {
                let (line, name) = (token.line, token.text);
                faults.push(format!("{shown}:{line}: {module} -> crate::{name}"));
            }
        }
        for name in declared(&code) {
            let module = if depth == 0 { name } else { &module };
            if depth == 0 {
                modules.push(name.to_owned());
            }
            let dir = dir.join(name);
            let beside = dir.with_extension("rs");
            let file = if root.join(&beside).is_file() {
                beside
            } else {
                dir.join("mod.rs")
            };
            files.push((file, dir, depth + 1, module.to_owned()));
        }
    }
    let ordered: Vec<&str> = order.concat();
    for module in modules.iter().filter(|m| !ordered.contains(&m.as_str())) {
        faults.push(format!("{module} is not in the order"));
    }
    for name in ordered
        .iter()
        .filter(|name| !modules.iter().any(|m| m == *name))
    {
        faults.push(format!("{name} is in the order and is no module"));
    }
    faults.sort_unstable();
    faults
}

#[test]
fn every_module_uses_only_modules_below_it() {
    for &(src, order) in CRATES {
        let faults = faults(src, order);
        assert!(
            faults.is_empty(),
            "the modules of {src} break their order:\n{}",
            faults.join("\n")
        );
    }
}

#[test]
fn every_path_to_the_root_is_seen() {
    let source = "\
        use crate::one;\n\
        use crate::{two::{x, y as z}, three, four::*};\n\
        use super::five::f;\n\
        pub(in crate::six) fn f() { crate::seven::f::<crate::eight::T>() }\n\
        mod inner {\n\
            use super::own;\n\
            use super::super::nine;\n\
        }\n\
        fn g() { println!(\"{}\", crate::ten::f(self::own::f(), super::eleven)); }\n\
        // crate::comment\n\
        const TEXT: &str = \"crate::text\";\n\
        #[cfg(test)]\n\
        #[expect(lint)]\n\
        mod tests { use crate::tests; }\n\
        #[cfg(test)]\n\
        use crate::tests;\n\
        use crate::twelve;\n";
    let code = production(source, 1);
    let names: Vec<&str> = named_at_root(&code)
        .iter()
        .map(|token| token.text)
        .collect();
    assert_eq!(
        names,
        [
            "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
            "eleven", "twelve"
        ]
    );
}
