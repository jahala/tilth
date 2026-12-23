//! The production code of a crate, read through its syntax tree.

use std::path::{Path, PathBuf};

use tilth_core::lang::outline::outline_language;
use tilth_core::Lang;

/// The module that is a crate's root file.
pub const ROOT: &str = "lib";

/// A word or sign of a file's code.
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
    /// How many modules deep its top level is.
    pub depth: usize,
    /// The module at the crate's root that holds it, [`ROOT`] for the root.
    pub module: String,
    source: String,
}

impl File {
    pub fn code(&self) -> Vec<Token<'_>> {
        production(&self.source, self.depth)
    }
}

/// The production code of a file whose top level is `depth` modules deep:
/// no comment, no literal and no `#[cfg(test)]` item.
#[expect(
    clippy::expect_used,
    reason = "by design: a test helper, where a panic is the test failure"
)]
pub fn production(source: &str, depth: usize) -> Vec<Token<'_>> {
    fn collect<'a>(
        node: tree_sitter::Node,
        depth: usize,
        mut item: &'a str,
        source: &'a str,
        code: &mut Vec<Token<'a>>,
    ) {
        if node.child_count() == 0 {
            code.push(Token {
                text: &source[node.byte_range()],
                line: node.start_position().row + 1,
                depth,
                item,
            });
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
            } else if !kind.ends_with("comment") && !kind.ends_with("literal") {
                if !for_tests {
                    collect(child, depth, item, source, code);
                }
                for_tests = false;
            }
        }
    }
    let rust = outline_language(Lang::Rust).expect("Rust has a grammar");
    let tree = tilth_core::parsed::tree(&rust, source).expect("the file parses");
    let mut code = Vec::new();
    collect(tree.root_node(), depth, "", source, &mut code);
    code
}

/// The files of the crate whose root file is `root_file`: that one, and those
/// of every module its production code declares, at any depth.
pub fn files(root_file: &str) -> Vec<File> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |path: PathBuf, depth, module: &str| {
        let source = std::fs::read_to_string(repository.join(&path))
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        File {
            path,
            depth,
            module: module.to_owned(),
            source,
        }
    };
    let root_file = Path::new(root_file);
    let mut files = Vec::new();
    // Each file with the directory of its modules.
    let mut found = vec![(
        read(root_file.to_path_buf(), 0, ROOT),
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
            let module = if file.depth == 0 { name } else { &file.module };
            found.push((read(path, file.depth + 1, module), dir));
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
