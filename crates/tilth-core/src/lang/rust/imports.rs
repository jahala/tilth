//! How Rust names other modules: `use` paths and `mod` declarations.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tree_sitter::Node;

use crate::lang::import_rules::{
    Around, Binding, Import, ImportRules, ModDecl, Origin, Outside, Passes, ReExports, Reference,
    Resolver, Statements, Target, ancestors, compact, join_path, last_name, module_by_directory,
    spelled_exactly, text, unquote,
};
use crate::lang::treesitter::has_child;
use crate::lines::line_of;
use crate::manifests::Manifests;
use crate::source::file_mentions;

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["use_declaration"],
        query: "[(use_declaration) (mod_item)] @statement",
        max_depth: None,
        read,
    },
    is_external: |source| {
        !(source.starts_with("crate::")
            || source.starts_with("self::")
            || source.starts_with("super::"))
    },
    resolver: Some(Resolver {
        target,
        reached_by_import: |_, _| true,
        written_out: Some(written_out),
        outside: Some(Outside {
            origin,
            held_at,
            is_value: false,
        }),
    }),
    module_name,
    around: Some(Around {
        holds: module_dir,
        words: &["super::", "crate::"],
    }),
    opens: &[],
    package: None,
    names_type: None,
    program_wide: None,
    reexports: Some(ReExports {
        // The modules in a file see what it imports for itself.
        passes_imports: has_modules,
        may_pass_all: |file, text, manifests| {
            let mut globs = text.match_indices("::*").map(|(at, _)| &text[..at]);
            let is_passed_on = |before: &str| {
                let before = before
                    .rsplit_once("use ")
                    .map(|(before, _)| before.trim_end());
                before.is_some_and(|before| before.ends_with("pub") || before.ends_with(')'))
            };
            globs.any(|before| is_passed_on(before) || has_modules(file, manifests))
        },
        exported: |_, _| Vec::new(),
    }),
    private_names: Some(crate_private_names),
    prototypes: None,
};

/// Whether the module of `file` can hold others in files of their own.
fn has_modules(file: &Path, manifests: &Manifests) -> bool {
    module_dir(file, manifests).is_some_and(|dir| dir.is_dir())
}

/// The path in the code that starts at `node`, which names a module as an
/// import does and binds nothing: `crate::a::b`, or `shop::a::b` from the name
/// of a library.
fn written_out(node: Node, src: &str) -> Option<Reference> {
    let starts_path = match node.kind() {
        // `pub(in crate::till)` uses nothing of the module.
        "crate" | "self" | "super" => {
            !ancestors(node).any(|around| around.kind() == "visibility_modifier")
        }
        "identifier" => src[node.end_byte()..].starts_with("::"),
        _ => false,
    };
    if !starts_path {
        return None;
    }
    let path = &src[node.start_byte()..];
    let goes_on = |at: usize, c: char| match c {
        // `crate::r#type`
        '#' => path[..at].ends_with("::r") || &path[..at] == "r",
        _ => c.is_alphanumeric() || matches!(c, '_' | ':'),
    };
    let mut chars = path.char_indices();
    let end = chars.find(|&(at, c)| !goes_on(at, c));
    let end = end.map_or(path.len(), |(at, _)| at);
    let path = path[..end].trim_end_matches(':').to_string();
    Some(Reference::Import {
        modules: declared_beside(node, &path, src),
        import: Import::new(node, node, path, Vec::new()),
        within: inline_modules(node, src),
        passes: Passes::Nothing,
        binding_scope: None,
    })
}

/// Read a `use` declaration or a `mod` item, with the inline modules it
/// sits in.
fn read(node: Node, src: &str, out: &mut Vec<Reference>) {
    let imports = match node.kind() {
        "mod_item" => {
            out.extend(mod_declaration(node, src).map(Reference::Mod));
            return;
        }
        _ => used_paths(node, src),
    };
    let within = inline_modules(node, src);
    let is_passed_on = has_child(node, "visibility_modifier");
    let imports = imports.into_iter();
    out.extend(imports.map(|import| Reference::Import {
        modules: declared_beside(node, &import.source, src),
        import,
        within: within.clone(),
        passes: if is_passed_on {
            Passes::Bound
        } else {
            Passes::Nothing
        },
        binding_scope: None,
    }));
}

/// The paths a `use` declaration names.
fn used_paths(declaration: Node, src: &str) -> Vec<Import> {
    let mut imports = Vec::new();
    if let Some(tree) = declaration.child_by_field_name("argument") {
        use_tree(tree, "", declaration, src, &mut imports);
    }
    imports
}

/// Expand a use tree into one path per leaf. `crate::{core, seams::git}`
/// gives `crate::core` and `crate::seams::git`; `foo::{self, bar as baz}`
/// gives `foo` and `foo::bar`; a glob keeps its `*`. A leaf binds its last
/// name or its alias, a glob every public name, and `as _` none.
fn use_tree(node: Node, prefix: &str, statement: Node, src: &str, out: &mut Vec<Import>) {
    match node.kind() {
        "scoped_use_list" => {
            let path = node
                .child_by_field_name("path")
                .map(|p| compact(p, src))
                .unwrap_or_default();
            if let Some(list) = node.child_by_field_name("list") {
                use_tree(list, &join_path(prefix, &path, "::"), statement, src, out);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for member in node.named_children(&mut cursor) {
                use_tree(member, prefix, statement, src, out);
            }
        }
        "use_as_clause" => {
            if let Some(path) = node.child_by_field_name("path") {
                let bindings = node
                    .child_by_field_name("alias")
                    .map(|alias| text(alias, src))
                    .filter(|&alias| alias != "_")
                    .map(Binding::source)
                    .into_iter()
                    .collect();
                let source = join_path(prefix, &compact(path, src), "::");
                out.push(Import::new(statement, node, source, bindings));
            }
        }
        kind if kind.ends_with("comment") => {}
        kind => {
            let source = if kind == "self" && !prefix.is_empty() {
                prefix.to_string()
            } else {
                join_path(prefix, &compact(node, src), "::")
            };
            let binding = if kind == "use_wildcard" {
                Binding::Glob
            } else {
                last_name(&source, "::")
            };
            out.push(Import::new(statement, node, source, vec![binding]));
        }
    }
}

/// The declaration a `mod_item` is when it has no body. `mod foo { … }`
/// holds its module inline and declares no file.
fn mod_declaration(item: Node, src: &str) -> Option<ModDecl> {
    if item.child_by_field_name("body").is_some() {
        return None;
    }
    let name = item.child_by_field_name("name")?;
    Some(ModDecl {
        name: text(name, src).to_string(),
        path_attr: path_attribute(item, src),
        within: inline_modules(item, src),
        line: line_of(name),
    })
}

/// The declarations of the module that `source` starts at, among the items of
/// the module `node` sits in: `mod shop;` for `use shop::Till`.
fn declared_beside(node: Node, source: &str, src: &str) -> Vec<ModDecl> {
    let is_module = |parent: Option<Node>| parent.is_none_or(|p| p.kind() == "mod_item");
    let mut around = std::iter::successors(node.parent(), Node::parent);
    let (Some((name, _)), Some(module)) = (
        source.split_once("::"),
        around.find(|scope| is_module(scope.parent())),
    ) else {
        return Vec::new();
    };
    module
        .named_children(&mut module.walk())
        .filter(|item| item.kind() == "mod_item")
        .filter_map(|item| mod_declaration(item, src))
        .filter(|declaration| declaration.name == name)
        .collect()
}

/// The file a `#[path = "…"]` attribute above `item` names. The attributes
/// are the item's preceding siblings in tree-sitter-rust, and doc comments
/// may sit between them.
fn path_attribute(item: Node, src: &str) -> Option<String> {
    let mut sibling = item.prev_sibling();
    while let Some(node) = sibling {
        match node.kind() {
            "attribute_item" => {
                let value = node
                    .named_child(0)
                    .filter(|attribute| {
                        attribute
                            .named_child(0)
                            .is_some_and(|name| text(name, src) == "path")
                    })
                    .and_then(|attribute| attribute.child_by_field_name("value"))
                    .filter(|value| value.kind() == "string_literal");
                if let Some(value) = value {
                    return Some(unquote(value, src));
                }
            }
            kind if kind.ends_with("comment") => {}
            _ => return None,
        }
        sibling = node.prev_sibling();
    }
    None
}

/// The names of the inline modules `node` sits in, outermost first.
fn inline_modules(node: Node, src: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut ancestor = node.parent();
    while let Some(module) = ancestor {
        if module.kind() == "mod_item"
            && let Some(name) = module.child_by_field_name("name")
        {
            names.push(text(name, src).to_string());
        }
        ancestor = module.parent();
    }
    names.reverse();
    names
}

/// The file a `use` path or a `mod` declaration in `file` names, and whether
/// what it binds is the file's module or an item there.
fn target(reference: &Reference, file: &Path, manifests: &Manifests) -> Option<Target> {
    Some(Target::ByName(match reference {
        Reference::Import {
            import,
            within,
            modules,
            ..
        } => {
            let found: Vec<(PathBuf, &str)> = if modules.is_empty() {
                vec![use_file(file, &import.source, within, manifests)?]
            } else {
                let declared = modules.iter();
                declared
                    .filter_map(|module| declared_file(file, module, &import.source, manifests))
                    .collect()
            };
            let named = found.into_iter().flat_map(|(found, item)| {
                let module = import.source.strip_suffix(item).unwrap_or_default();
                let written_out = Binding::source(module.trim_end_matches("::"));
                let bindings = bound_in_file(import, item).into_iter().chain([written_out]);
                bindings.map(move |binding| (found.clone(), binding))
            });
            named.collect()
        }
        Reference::Mod(decl) => vec![(
            mod_file(file, decl, manifests)?,
            Binding::source(&decl.name),
        )],
    }))
}

/// What `import` takes from the file it names, where `item` is the rest of its
/// path after the file's module: `Kind` and `A` for `Kind::A`.
fn bound_in_file(import: &Import, item: &str) -> Vec<Binding> {
    // An import `as _`, and a path that stands in the code, bind no name.
    const UNBOUND: &str = "_";
    let bound = match import.bindings.first() {
        Some(Binding::Source { name }) => Some(name.as_str()),
        _ => None,
    };
    match item.rsplit_once("::") {
        None if item.is_empty() => bound.map(Binding::source).into_iter().collect(),
        None if item == "*" => vec![Binding::Glob],
        None => vec![Binding::member(bound.unwrap_or(UNBOUND), item)],
        Some((holder, last)) => {
            let first = holder.split("::").next().unwrap_or(holder);
            let last = bound.map(|name| Binding::member(name, last));
            let first = Binding::member(UNBOUND, first);
            std::iter::once(first).chain(last).collect()
        }
    }
}

/// The file a Rust `use` path in `file` names, by Rust's module tree, for
/// a statement inside the inline modules `within`, and the rest of the path
/// after the file's module. `self` is the module the statement sits in, whose
/// child modules live in its `module_scope`, and each `super` is one
/// directory up. `crate::` paths start at the `crate_dir`. Where the path
/// goes on with an item of the module it starts at, that module's file is
/// named, unless it is `file`. Any other path names another crate: one of the
/// project's own libraries (see `library_file`), or another project's.
fn use_file<'s>(
    file: &Path,
    source: &'s str,
    within: &[String],
    manifests: &Manifests,
) -> Option<(PathBuf, &'s str)> {
    if let Some(rest) = source.strip_prefix("crate::") {
        let children = crate_dir(file, manifests)?;
        let is_root = is_crate_root(file, manifests);
        let of_root = || (!is_root).then(|| module_of(children, file, manifests))?;
        return try_path(children, rest).or_else(|| Some((of_root()?, rest)));
    }
    if !(source.starts_with("self::") || source.starts_with("super::")) {
        return library_file(file, source, manifests);
    }
    let mut base = module_scope(file, within, manifests)?;
    let mut rest = source.strip_prefix("self::").unwrap_or(source);
    while let Some(after) = rest.strip_prefix("super::") {
        base = base.parent()?.to_path_buf();
        rest = after;
    }
    try_path(&base, rest).or_else(|| Some((module_of(&base, file, manifests)?, rest)))
}

/// The file of the module whose child modules are in `children`, where `file`
/// is of one of them. `None` where the module is `file`, or of a crate that
/// has its own root nearer to `file`.
fn module_of(children: &Path, file: &Path, manifests: &Manifests) -> Option<PathBuf> {
    let is_root = |dir: &Path| !crate_roots(dir, manifests).is_empty();
    let mut between = file.ancestors().skip(1).take_while(|dir| *dir != children);
    if module_dir(file, manifests)? == children || between.any(is_root) {
        return None;
    }
    let mut roots = crate_roots(children, manifests);
    if roots.len() > 1 {
        // Of a package's library and its programs, the one that declares
        // the module `file` is of.
        let top = file.strip_prefix(children).ok()?.components().next()?;
        let top = Path::new(top.as_os_str()).file_stem()?.to_str()?;
        let declaration = format!("mod {top}");
        let declares = |root: &PathBuf| file_mentions(root, &[&declaration]);
        roots.sort_by_key(|root| !declares(root));
    }
    roots.into_iter().next().or_else(|| try_module(children))
}

/// The crate roots in `dir`: the library's and the program's by Cargo's names
/// for them, then those the package's manifest names.
fn crate_roots(dir: &Path, manifests: &Manifests) -> Vec<PathBuf> {
    let mut roots = ["lib.rs", "main.rs"].map(|name| dir.join(name)).to_vec();
    for root in manifests.rust_roots(dir).iter() {
        if root.parent() == Some(dir) && !roots.contains(root) {
            roots.push(root.clone());
        }
    }
    roots.retain(|root| root.is_file());
    roots
}

/// The directory of the root of the crate `file` is of: the nearest above it
/// that holds a crate root or is a `src`.
fn crate_dir<'f>(file: &'f Path, manifests: &Manifests) -> Option<&'f Path> {
    file.ancestors().skip(1).find(|dir| {
        dir.file_name().is_some_and(|name| name == "src") || !crate_roots(dir, manifests).is_empty()
    })
}

/// Whose crate the path `source` starts at in `file`: one that comes with
/// Rust, or one the file's package depends on by a registry or a git address.
fn origin(source: &str, file: &Path, manifests: &Manifests) -> Origin {
    let name = source.split("::").next().unwrap_or(source);
    let dir = file.parent().unwrap_or(file);
    if matches!(name, "std" | "core" | "alloc") {
        Origin::Language
    } else if manifests.depends_on(dir, name) {
        Origin::Package(name.to_owned())
    } else {
        Origin::Unknown
    }
}

/// The library of the package a `Cargo.toml` describes.
fn held_at(file: &Path, manifests: &Manifests) -> Vec<String> {
    let is_manifest = file.file_name().is_some_and(|name| name == "Cargo.toml");
    let dir = file.parent().filter(|_| is_manifest);
    let name = dir.and_then(|dir| manifests.rust_package_library(dir));
    name.into_iter().collect()
}

/// The file a path into one of the project's own libraries names, from
/// `file`: `app_core::error::Failure` in a workspace whose member `app-core`
/// has a library. Its modules hang off the library's root file as a crate
/// root's do; a name that is no module, such as an item the root defines or
/// re-exports, is the root file's.
fn library_file<'s>(
    file: &Path,
    source: &'s str,
    manifests: &Manifests,
) -> Option<(PathBuf, &'s str)> {
    let (name, rest) = source.split_once("::").unwrap_or((source, ""));
    let root = manifests.rust_library(file.parent()?, name)?;
    let children = root.parent()?.to_path_buf();
    Some(file_inside(root, &children, rest))
}

/// The file `source` names from `file`, where it starts at the module that
/// `file` declares by `module`.
fn declared_file<'s>(
    file: &Path,
    module: &ModDecl,
    source: &'s str,
    manifests: &Manifests,
) -> Option<(PathBuf, &'s str)> {
    let (_, rest) = source.split_once("::")?;
    let module = mod_file(file, module, manifests)?;
    let children = module_dir(&module, manifests)?;
    Some(file_inside(module, &children, rest))
}

/// The file `rest` names inside the module of the file `module`, whose child
/// modules are in `children`: the module's own for a name that is no module.
fn file_inside<'s>(module: PathBuf, children: &Path, rest: &'s str) -> (PathBuf, &'s str) {
    let child = (!rest.is_empty()).then(|| try_path(children, rest));
    child.flatten().unwrap_or((module, rest))
}

/// The file a `mod` declaration in `file` names: `name.rs` or
/// `name/mod.rs` in the declaring module's `module_scope`. A `#[path]`
/// names its file relative to the declaring file's directory, or, inside
/// inline modules, relative to theirs.
fn mod_file(file: &Path, decl: &ModDecl, manifests: &Manifests) -> Option<PathBuf> {
    let scope = module_scope(file, &decl.within, manifests)?;
    match &decl.path_attr {
        Some(path) => {
            let base = if decl.within.is_empty() {
                file.parent()?
            } else {
                &scope
            };
            let file = base.join(path);
            file.is_file().then_some(file)
        }
        None => try_module(&scope.join(file_name(&decl.name))),
    }
}

/// The directory holding the files of the child modules of the module
/// that the inline modules `within` (outermost first) make inside `file`:
/// `file`'s `module_dir`, one level down for each inline module.
fn module_scope(file: &Path, within: &[String], manifests: &Manifests) -> Option<PathBuf> {
    Some(
        within
            .iter()
            .fold(module_dir(file, manifests)?, |dir, module| {
                dir.join(file_name(module))
            }),
    )
}

/// The directory holding the files of the modules `file` declares: a
/// crate root's or a `mod.rs`'s own directory, and for any other `x.rs`
/// the directory `x/` beside it.
fn module_dir(file: &Path, manifests: &Manifests) -> Option<PathBuf> {
    let dir = file.parent()?;
    if file.file_name().is_some_and(|name| name == "mod.rs") || is_crate_root(file, manifests) {
        Some(dir.to_path_buf())
    } else {
        Some(dir.join(file.file_stem()?))
    }
}

/// Whether `file` is a crate root: by the manifest of its package, or by
/// Cargo's conventions, as a `main.rs` or `lib.rs`, a package's `build.rs`,
/// or a file directly in a package's `src/bin`, `tests`, `examples` or
/// `benches`.
fn is_crate_root(file: &Path, manifests: &Manifests) -> bool {
    let (Some(name), Some(dir)) = (file.file_name(), file.parent()) else {
        return false;
    };
    let is_named = || manifests.rust_roots(dir).iter().any(|root| root == file);
    if name == "main.rs" || name == "lib.rs" || is_named() {
        return true;
    }
    let package = if name == "build.rs" {
        Some(dir)
    } else {
        match dir.file_name().and_then(|n| n.to_str()) {
            Some("tests" | "examples" | "benches") => dir.parent(),
            Some("bin") => dir
                .parent()
                .filter(|src| src.file_name().is_some_and(|n| n == "src"))
                .and_then(Path::parent),
            _ => None,
        }
    };
    package.is_some_and(|package| package.join("Cargo.toml").is_file())
}

/// Try progressively shorter paths until one resolves.
/// `cache::OutlineCache` → try cache/OutlineCache.rs (no) → cache.rs (yes).
/// `read::imports` → try read/imports.rs (yes) → stop.
/// A module's name is spelled exactly: on a file system that ignores case,
/// `OutlineCache.rs` would otherwise find `outlinecache.rs`. Gives the path
/// left over with the file.
fn try_path<'s>(base: &Path, path: &'s str) -> Option<(PathBuf, &'s str)> {
    let ends = std::iter::once(path.len()).chain(path.rmatch_indices("::").map(|(end, _)| end));
    for end in ends {
        let (module, left) = path.split_at(end);
        let rel: PathBuf = module.split("::").map(file_name).collect();
        if let Some(found) = try_module(&base.join(&rel))
            && spelled_exactly(base, &found)
        {
            return Some((found, left.trim_start_matches("::")));
        }
    }
    None
}

/// What the file or the directory of `module` is called: the `r#` that lets a
/// module have a word of the language for its name is not in it.
fn file_name(module: &str) -> &str {
    module.trim_start_matches("r#")
}

fn try_module(base: &Path) -> Option<PathBuf> {
    let with_rs = base.with_extension("rs");
    if with_rs.exists() {
        return Some(with_rs);
    }
    let mod_rs = base.join("mod.rs");
    if mod_rs.exists() {
        return Some(mod_rs);
    }
    None
}

/// The name an import gives `file`'s module: the library's for a library's
/// root file, and the directory's for a `mod.rs`.
fn module_name(file: &Path, manifests: &Manifests) -> Option<String> {
    let library = manifests.rust_library_name(file);
    library.or_else(|| file_module(file))
}

/// The name of the module `file` is, by its path.
pub(super) fn file_module(file: &Path) -> Option<String> {
    if file.file_name().is_some_and(|name| name == "mod.rs") {
        return module_by_directory(file);
    }
    file.file_stem()?.to_str().map(str::to_owned)
}

/// The names a file gives only to items short of `pub`, which no other crate
/// can name. The members of a trait, and of a trait's `impl`, are as visible
/// as the trait, and a `pub use` makes the names it binds public. Empty when
/// a `pub use` binds every name of a module (`*`).
fn crate_private_names(root: Node, src: &str) -> HashSet<String> {
    let (mut public, mut private) = (HashSet::new(), HashSet::new());
    let mut nodes = vec![root];
    while let Some(node) = nodes.pop() {
        nodes.extend(node.named_children(&mut node.walk()));
        let kind = node.kind();
        if kind != "use_declaration" && !kind.ends_with("_item") {
            continue;
        }
        let declared_pub = node
            .named_children(&mut node.walk())
            .any(|c| c.kind() == "visibility_modifier" && text(c, src) == "pub");
        if kind == "use_declaration" && declared_pub {
            let imports = used_paths(node, src);
            for binding in imports.into_iter().flat_map(|import| import.bindings) {
                match binding {
                    Binding::Source { name } | Binding::Member { name, .. } => {
                        public.insert(name);
                    }
                    Binding::Glob => return HashSet::new(),
                }
            }
            continue;
        }
        let Some(name) = node.child_by_field_name("name") else {
            continue;
        };
        let in_trait = node
            .parent()
            .and_then(|body| body.parent())
            .is_some_and(|owner| {
                owner.kind() == "trait_item"
                    || (owner.kind() == "impl_item" && owner.child_by_field_name("trait").is_some())
            });
        if declared_pub || in_trait {
            public.insert(text(name, src).to_string());
        } else {
            private.insert(text(name, src).to_string());
        }
    }
    private.retain(|name| !public.contains(name));
    private
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::canonical;
    use crate::imports::{extract_imports, resolve_related_files, rust_mod_declarations};
    use crate::parsed::parse;
    use crate::test_imports::{assert_binds, related, sources, whole, write_tree};
    use crate::types::Lang;

    /// A crate starts at the root its manifest names, or that Cargo finds by
    /// name, in whatever directory.
    #[test]
    fn a_crate_path_starts_beside_the_crates_root() {
        const PACKAGE: &str = "[package]\nname = \"shop\"\n";
        for (targets, file, content, named) in [
            // By its name, and by the manifest.
            (
                "[[bin]]\nname = \"shop\"\npath = \"parts/core/main.rs\"\n",
                "parts/core/flags/bash.rs",
                "use crate::flags::Flag;\nuse crate::Till;\n",
                &["parts/core/flags/mod.rs", "parts/core/main.rs"][..],
            ),
            (
                "[lib]\npath = \"code/shop.rs\"\n",
                "code/flags/bash.rs",
                "use crate::flags::Flag;\nuse crate::Till;\n",
                &["code/flags/mod.rs", "code/shop.rs"],
            ),
            (
                "[[test]]\nname = \"all\"\npath = \"checks/all.rs\"\n",
                "checks/all.rs",
                "mod till;\nuse crate::till::open;\n",
                &["checks/till.rs"],
            ),
            // The nearest root is the crate's.
            (
                "[[bin]]\nname = \"cli\"\npath = \"src/cli/main.rs\"\n",
                "src/cli/flags.rs",
                "use crate::args::Args;\n",
                &["src/cli/args.rs"],
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let manifest = format!("{PACKAGE}\n{targets}");
            write_tree(tmp.path(), &[("Cargo.toml", &manifest)]);
            for other in ["src/lib.rs", "src/args.rs", "src/cli/main.rs"]
                .iter()
                .chain(named)
            {
                write_tree(tmp.path(), &[(other, "")]);
            }
            write_tree(tmp.path(), &[(file, content)]);
            assert_eq!(related(tmp.path(), file), named, "{targets}");
        }
    }

    #[test]
    fn rust_use_trees_expand_to_leaf_paths() {
        let rust = "use foo::{self, bar as baz, *};\nuse x::*;\nfn f() {\n    use inner::q;\n}\n";
        assert_eq!(
            sources(rust, Lang::Rust),
            ["foo", "foo::bar", "foo::*", "x::*", "inner::q"]
        );
    }

    /// A Rust `use` group names one module per member, and each one that is
    /// local resolves to its own file. Read off the line as one source, the
    /// group was `crate` and resolved to nothing.
    #[test]
    fn rust_use_group_resolves_every_member() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("seams")).unwrap();
        fs::write(src.join("core.rs"), "").unwrap();
        fs::write(src.join("seams/git.rs"), "").unwrap();
        let content = "use crate::{core, seams::git};\nuse std::fs;\n";
        let related = resolve_related_files(&src.join("main.rs"), &parse(content, Lang::Rust));
        assert_eq!(related, [src.join("core.rs"), src.join("seams/git.rs")]);
    }

    /// A bodiless `mod` declares a module whose code is in a file of its
    /// own, so it imports that file. A crate root (`main.rs`, `lib.rs`, a
    /// target Cargo finds by its place in a package) and a `mod.rs` hold
    /// their modules beside them; any other `x.rs` holds them under `x/`.
    /// `#[path]` names the file, and an inline module adds its name to the
    /// directory. Matching `use` alone, a crate that reaches its modules by
    /// `mod` and paths imported nothing.
    #[test]
    fn rust_mod_declarations_import_their_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write_tree(
            &root,
            &[
                ("Cargo.toml", "[package]\nname = \"m\"\n"),
                (
                    "src/main.rs",
                    "mod foo;\npub mod bar;\n/// Doc.\n#[cfg(unix)]\n#[path = \"sys/unix.rs\"]\nmod sys;\nmod inline {\n    fn f() {}\n}\nmod outer {\n    pub(crate) mod nested;\n}\nmod missing;\nfn main() {}\n",
                ),
                ("src/foo.rs", "mod child;\n"),
                ("src/foo/child.rs", ""),
                ("src/child.rs", ""),
                ("src/bar/mod.rs", "mod baz;\n"),
                ("src/bar/baz.rs", ""),
                ("src/sys/unix.rs", ""),
                ("src/sys.rs", ""),
                ("src/inline.rs", ""),
                ("src/outer/nested.rs", ""),
                ("tests/it.rs", "mod common;\n"),
                ("tests/common/mod.rs", ""),
            ],
        );
        assert_eq!(
            related(&root, "src/main.rs"),
            [
                "src/foo.rs",
                "src/bar/mod.rs",
                "src/sys/unix.rs",
                "src/outer/nested.rs"
            ]
        );
        assert_eq!(related(&root, "src/foo.rs"), ["src/foo/child.rs"]);
        assert_eq!(related(&root, "src/bar/mod.rs"), ["src/bar/baz.rs"]);
        assert_eq!(related(&root, "tests/it.rs"), ["tests/common/mod.rs"]);
    }

    /// A bodiless `mod` declares its module's file, with the `#[path]` and
    /// the inline modules it sits in; an inline module declares none. Both
    /// stay out of the import statements.
    #[test]
    fn rust_mod_declarations_carry_their_path_and_scope() {
        let rust = "use a::b;\n#[path = \"x.rs\"]\nmod c;\nmod d { mod e; }\nmod f {}\n";
        let decls: Vec<(String, Option<String>, Vec<String>, u32)> =
            rust_mod_declarations(&parse(rust, Lang::Rust))
                .into_iter()
                .map(|d| (d.name, d.path_attr, d.within, d.line))
                .collect();
        assert_eq!(
            decls,
            [
                ("c".to_string(), Some("x.rs".to_string()), vec![], 3),
                ("e".to_string(), None, vec!["d".to_string()], 4),
            ]
        );
        let sources: Vec<String> = extract_imports(&parse(rust, Lang::Rust))
            .into_iter()
            .map(|i| i.source)
            .collect();
        assert_eq!(sources, ["a::b"]);
    }

    /// `self` and `super` are the module a statement sits in and its
    /// parent. A file `a.rs` is the module `a`, whose children are under
    /// `a/`; read from the file's own directory, `self::b` named `src/b.rs`
    /// and `super::c` looked above `src/`.
    #[test]
    fn rust_self_and_super_follow_the_module_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write_tree(
            &root,
            &[
                (
                    "src/a.rs",
                    "mod b;\nuse self::b::X;\nuse super::c::Y;\nmod tests {\n    use super::b::Z;\n    use super::super::d::W;\n}\n",
                ),
                ("src/a/b.rs", ""),
                ("src/b.rs", ""),
                ("src/c.rs", ""),
                ("src/d.rs", ""),
                (
                    "src/lib.rs",
                    "mod a;\nmod tests {\n    use super::c::Y;\n}\n",
                ),
                ("src/x/mod.rs", "use super::d::W;\nuse self::e::V;\n"),
                ("src/x/e.rs", ""),
            ],
        );
        assert_eq!(
            related(&root, "src/a.rs"),
            ["src/a/b.rs", "src/c.rs", "src/d.rs"]
        );
        assert_eq!(related(&root, "src/lib.rs"), ["src/a.rs", "src/c.rs"]);
        assert_eq!(related(&root, "src/x/mod.rs"), ["src/d.rs", "src/x/e.rs"]);
    }

    /// A path that ends in an item of the module it starts at names that
    /// module's file: the parent's, or the root's of the crate that declares
    /// the module. What a file holds itself is in no other file.
    #[test]
    fn rust_paths_name_the_file_of_the_module_they_start_at() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write_tree(
            &root,
            &[
                ("Cargo.toml", "[package]\nname = \"p\"\n"),
                (
                    "src/lib.rs",
                    "mod shop;\npub struct Item;\nmod tests { use super::Item; use super::*; }\n",
                ),
                (
                    "src/main.rs",
                    "mod cli;\nstruct Local;\nmod tests { use super::Local; use crate::Local as L; }\n",
                ),
                (
                    "src/shop.rs",
                    "use super::Item;\nuse crate::{Item as I, *};\nstruct Book;\nmod tests { use super::*; use super::Book; }\n",
                ),
                (
                    "src/shop/shelf.rs",
                    "use super::Book;\nuse super::super::Item;\n",
                ),
                (
                    "src/shop/tax/mod.rs",
                    "use super::Book;\nuse crate::shop::Book as B;\n",
                ),
                ("src/shop/tax/rate.rs", "use super::Rate;\n"),
                ("src/cli.rs", "use super::Local;\n"),
                ("src/bin/tool.rs", "use crate::Own;\n"),
                ("src/bin/other/main.rs", "mod args;\n"),
                (
                    "src/bin/other/args.rs",
                    "use crate::Own;\nuse super::Own as O;\n",
                ),
            ],
        );
        for (file, expected) in [
            ("src/lib.rs", &["src/shop.rs"][..]),
            ("src/main.rs", &["src/cli.rs"]),
            ("src/shop.rs", &["src/lib.rs"]),
            ("src/shop/shelf.rs", &["src/shop.rs", "src/lib.rs"]),
            ("src/shop/tax/mod.rs", &["src/shop.rs"]),
            ("src/shop/tax/rate.rs", &["src/shop/tax/mod.rs"]),
            ("src/cli.rs", &["src/main.rs"]),
            ("src/bin/tool.rs", &[]),
            ("src/bin/other/args.rs", &["src/bin/other/main.rs"]),
        ] {
            assert_eq!(related(&root, file), expected, "{file}");
        }
    }

    /// A Rust path names a module by its exact spelling: `crate::Engine`
    /// is the type the crate root re-exports, not the module in
    /// `engine.rs`. On a file system that ignores case, the lookup found
    /// `src/Engine.rs` and `src/Searcher/mod.rs`, files that are not there
    /// by those names.
    #[test]
    fn a_rust_path_names_a_module_by_its_exact_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical::path(tmp.path()).unwrap();
        write_tree(
            &root,
            &[
                (
                    "src/lib.rs",
                    "mod engine;
mod searcher;
pub use engine::Engine;
",
                ),
                (
                    "src/engine.rs",
                    "pub struct Engine;
",
                ),
                (
                    "src/searcher/mod.rs",
                    "pub struct Searcher;
",
                ),
                (
                    "src/other.rs",
                    "use crate::Engine;
use crate::Searcher;
use crate::engine::Engine as E;
",
                ),
            ],
        );
        assert_eq!(
            related(&root, "src/other.rs"),
            ["src/lib.rs", "src/engine.rs"]
        );
    }

    #[test]
    fn rust_use_binds_the_last_name_of_each_path() {
        let rust = "use crate::{color::ColorSpecs, util::PrinterPath};\n\
                    use std::fmt::{self, Display as Show};\n\
                    use std::io::*;\n\
                    pub use crate::a::b;\n\
                    use std::fmt::Write as _;\n";
        assert_binds(
            rust,
            Lang::Rust,
            &[
                ("crate::color::ColorSpecs", vec![whole("ColorSpecs")]),
                ("crate::util::PrinterPath", vec![whole("PrinterPath")]),
                ("std::fmt", vec![whole("fmt")]),
                ("std::fmt::Display", vec![whole("Show")]),
                ("std::io::*", vec![Binding::Glob]),
                ("crate::a::b", vec![whole("b")]),
                ("std::fmt::Write", vec![]),
            ],
        );
    }
}
