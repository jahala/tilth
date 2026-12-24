//! A crate's modules use only the modules below them.
//!
//! `PROGRAM` is the order of the program's modules. The test reads the
//! production code of every module `src/lib.rs` declares and fails on a path
//! that does not go down the order, and on a module the order does not name.
//! `main.rs` is a crate of its own above the library, so the compiler holds
//! it there.

use crate::source::{files, production, Token, ROOT};

/// A crate's modules, a line of them at a time, from the bottom up. A module
/// uses those of the lines before its own; those of one line do not use each
/// other.
type Order = &'static [&'static [&'static str]];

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

/// The root file of each crate with an order.
const CRATES: &[(&str, Order)] = &[("src/lib.rs", PROGRAM)];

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

/// Each way the crate whose root file is `root_file` breaks its order.
fn faults(root_file: &str, order: Order) -> Vec<String> {
    let line_of = |module: &str| order.iter().position(|line| line.contains(&module));
    let files = files(root_file);
    let mut faults = Vec::new();
    for file in &files {
        let module = file.module.as_str();
        for token in named_at_root(&file.code()) {
            // What is no module of the order is an item of the root.
            let used = line_of(token.text).map_or(ROOT, |_| token.text);
            let goes_down = line_of(module).is_none_or(|own| line_of(used) < Some(own));
            if used != module && !goes_down {
                let (path, line, name) = (file.path.display(), token.line, token.text);
                faults.push(format!("{path}:{line}: {module} -> crate::{name}"));
            }
        }
    }
    let ordered: Vec<&str> = order.concat();
    let modules: Vec<&str> = files
        .iter()
        .filter(|file| file.depth <= 1)
        .map(|file| file.module.as_str())
        .collect();
    for module in modules.iter().filter(|m| !ordered.contains(m)) {
        faults.push(format!("{module} is not in the order"));
    }
    for name in ordered.iter().filter(|name| !modules.contains(name)) {
        faults.push(format!("{name} is in the order and is no module"));
    }
    faults.sort_unstable();
    faults
}

#[test]
fn every_module_uses_only_modules_below_it() {
    for &(root_file, order) in CRATES {
        let faults = faults(root_file, order);
        assert!(
            faults.is_empty(),
            "the modules of {root_file} break their order:\n{}",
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
