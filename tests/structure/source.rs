//! The production code of a crate, read through its syntax tree.

use std::path::{Path, PathBuf};

use tilth_core::lang::outline_language;
use tilth_core::Lang;

/// A word, a sign or a string of a file's code.
pub struct Token<'a> {
    pub text: &'a str,
    pub line: usize,
    /// How many modules it is in, the crate's root not counted.
    pub depth: usize,
    /// The innermost function or constant it is in, empty outside one.
    pub item: &'a str,
}

/// A file of a crate, and where its modules put it.
pub struct File {
    /// Relative to the repository.
    pub path: PathBuf,
    /// The path of its module from the crate's root, empty for the root.
    pub module: Vec<String>,
    source: String,
}

impl File {
    pub fn code(&self) -> Vec<Token<'_>> {
        production(&self.source, self.module.len())
    }
}

/// The production code of a file whose top level is `depth` modules deep:
/// no comment, no literal but a string, and no `#[cfg(test)]` item.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
pub fn production(source: &str, depth: usize) -> Vec<Token<'_>> {
    fn is_string(kind: &str) -> bool {
        matches!(kind, "string_literal" | "raw_string_literal")
    }
    fn collect<'a>(
        node: tree_sitter::Node,
        depth: usize,
        mut item: &'a str,
        source: &'a str,
        code: &mut Vec<Token<'a>>,
    ) {
        if node.child_count() == 0 || is_string(node.kind()) {
            code.push(Token {
                text: &source[node.byte_range()],
                line: node.start_position().row + 1,
                depth,
                item,
            });
            return;
        }
        if matches!(node.kind(), "function_item" | "const_item" | "static_item") {
            if let Some(name) = node.child_by_field_name("name") {
                item = &source[name.byte_range()];
            }
        }
        let depth = depth + usize::from(node.kind() == "mod_item");
        let mut for_tests = false;
        for child in node.children(&mut node.walk()) {
            let kind = child.kind();
            if kind == "attribute_item" {
                for_tests |= &source[child.byte_range()] == "#[cfg(test)]";
            } else if is_string(kind) || !(kind.ends_with("comment") || kind.ends_with("literal")) {
                if !for_tests {
                    collect(child, depth, item, source, code);
                }
                for_tests = false;
            }
        }
    }
    let rust = outline_language(Lang::Rust).expect("Rust has a grammar");
    let tree = tilth_core::parser::tree(&rust, source).expect("the file parses");
    let mut code = Vec::new();
    collect(tree.root_node(), depth, "", source, &mut code);
    code
}

/// The files of the crate whose root file is `root_file`: that one, and those
/// of every module its production code declares, at any depth.
pub fn files(root_file: &str) -> Vec<File> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |path: PathBuf, module| {
        let source = std::fs::read_to_string(repository.join(&path))
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        File {
            path,
            module,
            source,
        }
    };
    let root_file = Path::new(root_file);
    let mut files = Vec::new();
    // Each file with the directory of its modules.
    let mut found = vec![(
        read(root_file.to_path_buf(), Vec::new()),
        root_file.with_file_name(""),
    )];
    while let Some((file, dir)) = found.pop() {
        for name in declared(&file.code()) {
            let dir = dir.join(name);
            let beside = dir.with_extension("rs");
            let path = if repository.join(&beside).is_file() {
                beside
            } else {
                dir.join("mod.rs")
            };
            let mut module = file.module.clone();
            module.push(name.to_owned());
            found.push((read(path, module), dir));
        }
        files.push(file);
    }
    files
}

/// The modules `code` declares whose code is in a file of its own.
fn declared<'a>(code: &[Token<'a>]) -> Vec<&'a str> {
    code.windows(3)
        .filter(|words| words[0].text == "mod" && words[2].text == ";")
        .map(|words| words[1].text)
        .collect()
}
