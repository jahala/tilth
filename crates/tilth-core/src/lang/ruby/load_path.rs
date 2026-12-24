//! The load path a Ruby project declares, in its gemspecs and its `Gemfile`.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tree_sitter::Node;

use crate::canonical::normalize_path;
use crate::manifests::{entries, subdirectories, Bundle};
use crate::parser::{self, plain_text};
use crate::source::read_source;

/// The load path of the gem `dir` holds the gemspec of.
pub(super) fn read_gem(dir: &Path) -> ControlFlow<Option<Arc<[PathBuf]>>> {
    let load_path: Vec<PathBuf> = gemspecs(dir).iter().flat_map(|g| gem_paths(g)).collect();
    if load_path.is_empty() {
        ControlFlow::Continue(())
    } else {
        ControlFlow::Break(Some(load_path.into()))
    }
}

/// What `dir/Gemfile` gives: the load paths of the gems it takes from a path,
/// and its own `lib`, where a project that is no gem keeps the code that
/// Rails and the runners of its tests put on the load path.
pub(super) fn read_bundle(dir: &Path) -> ControlFlow<Option<Arc<Bundle>>> {
    let Some(sources) = read_ruby(&dir.join("Gemfile"), path_source) else {
        return ControlFlow::Continue(());
    };
    let mut load_path = vec![dir.join("lib")];
    for source in sources {
        // Bundler's `{,*,*/*}.gemspec`.
        let root = normalize_path(&dir.join(source));
        let below = subdirectories(&root);
        let further: Vec<PathBuf> = below.iter().flat_map(|dir| subdirectories(dir)).collect();
        for dir in std::iter::once(&root).chain(&below).chain(&further) {
            load_path.extend(gemspecs(dir).iter().flat_map(|g| gem_paths(g)));
        }
    }
    ControlFlow::Break(Some(Arc::new(Bundle {
        root: dir.to_path_buf(),
        load_path,
    })))
}

/// The gemspecs in `dir`, sorted.
fn gemspecs(dir: &Path) -> Vec<PathBuf> {
    entries(dir, |path| {
        path.extension().is_some_and(|e| e == "gemspec") && path.is_file()
    })
}

/// The directories a gemspec puts on the load path: its `require_paths`, by
/// default `lib`.
fn gem_paths(gemspec: &Path) -> Vec<PathBuf> {
    let mut paths = read_ruby(gemspec, require_path).unwrap_or_default();
    if paths.is_empty() {
        paths.push("lib".to_string());
    }
    let dir = gemspec.parent().unwrap_or(gemspec);
    paths
        .iter()
        .map(|path| normalize_path(&dir.join(path)))
        .collect()
}

/// What `value_of` gives for the nodes of the Ruby file at `path`, from its
/// text. `None` when there is no such file, or it does not parse.
fn read_ruby(path: &Path, value_of: fn(Node, &str) -> Option<String>) -> Option<Vec<String>> {
    if !path.is_file() {
        return None;
    }
    let text = read_source(path).ok()??;
    let tree = parser::tree(&tree_sitter_ruby::LANGUAGE.into(), &text)?;
    let mut values = Vec::new();
    let mut nodes = vec![tree.root_node()];
    while let Some(node) = nodes.pop() {
        values.extend(value_of(node, &text));
        nodes.extend(node.named_children(&mut node.walk()));
    }
    // The last node goes first.
    values.reverse();
    Some(values)
}

/// The path of a gem source that `node` of a `Gemfile` names: a `path:`
/// option, the argument of a `path` block, or the `Gemfile`'s own directory,
/// for `gemspec`.
fn path_source(node: Node, text: &str) -> Option<String> {
    let is = |node: Node, words: &[&str]| words.contains(&&text[node.byte_range()]);
    let plain = |literal| Some(&text[plain_text(literal)?.byte_range()]);
    let path = match node.kind() {
        "identifier" if is(node, &["gemspec"]) => ".",
        "pair" if is(node.child_by_field_name("key")?, &["path", ":path"]) => {
            plain(node.child_by_field_name("value")?)?
        }
        "call" if is(node.child_by_field_name("method")?, &["path"]) => {
            let arguments = node.child_by_field_name("arguments")?;
            plain(arguments.named_child(0)?)?
        }
        _ => return None,
    };
    Some(path.to_string())
}

/// The directory that `node` of a gemspec, a string, adds to its
/// `require_paths`: alone (`require_path`) or in the list assigned to them.
fn require_path(node: Node, text: &str) -> Option<String> {
    let path = plain_text(node)?;
    let assigned = std::iter::successors(node.parent(), Node::parent)
        .find(|around| !around.kind().ends_with("array"))
        .filter(|around| around.kind() == "assignment")?;
    let attribute = assigned
        .child_by_field_name("left")?
        .child_by_field_name("method")?;
    matches!(
        &text[attribute.byte_range()],
        "require_paths" | "require_path"
    )
    .then(|| text[path.byte_range()].to_string())
}
