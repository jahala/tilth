//! How Ruby loads other files: `require`, `require_relative`, `load` and
//! `autoload`.

use std::path::{Path, PathBuf};

use tree_sitter::Node;

use super::load_path::{read_bundle, read_gem};
use crate::lang::import_rules::{
    Binding, Import, ImportRules, Members, Package, Reference, Resolver, Statements, Target,
    ancestors, compact, is_under, join_path, module_by_stem, text,
};
use crate::lang::treesitter::first_line;
use crate::manifests::Manifests;
use crate::parser::plain_text;

pub(crate) const IMPORTS: ImportRules = ImportRules {
    statements: Statements::Tree {
        outlined: &["autoload", "load", "require", "require_relative"],
        query: "(call !receiver method: (identifier)) @statement",
        max_depth: None,
        read: read_require,
    },
    is_external: |source| !source.starts_with('.'),
    source_in: |statement| required_source(statement).unwrap_or_default(),
    resolver: Some(Resolver {
        target: required_file,
        // What uses a file finds it through an autoloader, or through any
        // file that was loaded before: names are global.
        reached_by_import: |_, _| false,
        outside: None,
    }),
    module_name: module_by_stem,
    around: None,
    package: Some(Package {
        around: nesting,
        members: Members::Program,
        root: Some("::"),
        continues: |_, _| true,
        is_before_globs: false,
    }),
    names_type: Some(names_constant),
    program_wide: None,
    reexports: None,
    private_names: None,
    prototypes: None,
};

/// The modules and classes around `node`, whose constants it can name as they
/// stand, and the program itself: in `module A::B`, those of `A::B` and not
/// of `A`.
fn nesting(node: Node, src: &str) -> Vec<String> {
    let mut names: Vec<Node> = ancestors(node)
        .filter(|around| matches!(around.kind(), "class" | "module"))
        .filter_map(|around| around.child_by_field_name("name"))
        .collect();
    names.reverse();
    let mut around = vec![String::new()];
    for name in names {
        around.insert(0, join_path(&around[0], &compact(name, src), "::"));
    }
    around
}

/// Whether `node` is a constant that is read: every class and module is one.
fn names_constant(node: Node, _: &str) -> bool {
    let Some(parent) = node.parent().filter(|_| node.kind() == "constant") else {
        return false;
    };
    let (name, holder) = match parent.parent() {
        Some(around) if parent.kind() == "scope_resolution" && is_under(parent, "name", node) => {
            (parent, around)
        }
        _ => (node, parent),
    };
    match holder.kind() {
        "class" | "module" => !is_under(holder, "name", name),
        "assignment" | "operator_assignment" => !is_under(holder, "left", name),
        "call" => !is_under(holder, "method", name),
        "left_assignment_list" => false,
        _ => true,
    }
}

/// Where the name of the file is among the arguments of `method`, when that is
/// one of `Kernel`'s that load a file.
fn place_of_name(method: &str) -> Option<u32> {
    match method {
        "require" | "require_relative" | "load" => Some(0),
        "autoload" => Some(1),
        _ => None,
    }
}

/// The name that `call`, a call of `method`, loads a file by, when it is one
/// that does and spells the name out.
fn spelled_name<'tree>(call: Node<'tree>, method: &str) -> Option<Node<'tree>> {
    let place = place_of_name(method)?;
    plain_text(call.child_by_field_name("arguments")?.named_child(place)?)
}

/// The method that `node` calls to load a file it spells out.
pub(super) fn loader<'a>(node: Node<'a>, lines: &[&'a str]) -> Option<&'a str> {
    let is_bare_call = node.kind() == "call" && node.child_by_field_name("receiver").is_none();
    let method = is_bare_call.then(|| node.child_by_field_name("method"))??;
    let method = first_line(method, lines);
    spelled_name(node, method).map(|_| method)
}

/// Read a call that loads a file, which gives the caller every name the file
/// defines.
fn read_require(call: Node, src: &str, out: &mut Vec<Reference>) {
    let import = || {
        let method = text(call.child_by_field_name("method")?, src);
        let name = spelled_name(call, method)?;
        let source = source_of(method, text(name, src));
        Some(Import::new(call, name, source, vec![Binding::Glob]))
    };
    out.extend(import().map(Reference::from));
}

/// The method that `line` opens with a call of, when it loads a file, and
/// the line from the quote that opens the name.
fn required_literal(line: &str) -> Option<(&str, &str)> {
    let end = line.find(|c| !super::SPEC.names.continues(c))?;
    let (method, arguments) = line.split_at(end);
    let place = place_of_name(method)?;
    let arguments = arguments.trim_start();
    let arguments = arguments.strip_prefix('(').unwrap_or(arguments);
    let name = arguments
        .splitn(place as usize + 1, ',')
        .nth(place as usize)?;
    let name = name.trim_start();
    name.starts_with(['"', '\'']).then_some((method, name))
}

/// The source of `statement`, the text of a call that loads a file, when it
/// spells the name out.
fn required_source(statement: &str) -> Option<String> {
    let (method, literal) = required_literal(statement)?;
    let (quote, rest) = literal.split_at(1);
    let name = rest.split(quote).next()?;
    let is_plain = !name.contains('\\') && (quote == "'" || !name.contains("#{"));
    is_plain.then(|| source_of(method, name))
}

/// The source of a call of `method` with `name`, which `require_relative`
/// looks for from the file's own directory.
fn source_of(method: &str, name: &str) -> String {
    let is_bare = !name.starts_with('.') && !Path::new(name).has_root();
    if method == "require_relative" && is_bare {
        format!("./{name}")
    } else {
        name.to_string()
    }
}

/// The file of the project that a call in `file` loads.
///
/// A name with a leading dot is a path from the file's directory, and for
/// `require` and `load`, which start where the process runs, also from the
/// `Gemfile`'s. Any other is on the load path: the `require_paths` of the
/// file's own gem, the gems its `Gemfile` takes from a path, and, for a test,
/// the directory of the tests, which the runners of tests add.
fn required_file(reference: &Reference, file: &Path, manifests: &Manifests) -> Option<Target> {
    let source = &reference.import()?.source;
    if Path::new(source).has_root() {
        return None;
    }
    let dir = file.parent()?;
    let bundle = manifests.bundle(dir, read_bundle);
    let found = if source.starts_with('.') {
        let root = bundle.as_ref().map(|bundle| bundle.root.as_path());
        std::iter::once(dir)
            .chain(root)
            .find_map(|dir| ruby_file(dir, source))
    } else {
        let gem = manifests.gem_load_path(dir, read_gem);
        let gem = gem.iter().flat_map(|paths| paths.iter());
        let bundle = bundle.iter().flat_map(|bundle| &bundle.load_path);
        let tests = dir
            .ancestors()
            .filter(|dir| dir.ends_with("spec") || dir.ends_with("test"));
        gem.chain(bundle)
            .map(PathBuf::as_path)
            .chain(tests)
            .find_map(|dir| ruby_file(dir, source))
    };
    found.map(Target::from)
}

/// The file that `name` is in `dir`. `require` adds `.rb` to a name without
/// it, and `load` takes the name as it is.
fn ruby_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let written = dir.join(name);
    let is_ruby = written.extension().is_some_and(|e| e == "rb");
    let added = (!is_ruby).then(|| dir.join(format!("{name}.rb")));
    added
        .into_iter()
        .chain([written])
        .find(|file| file.is_file())
}

#[cfg(test)]
mod tests {
    use crate::imports::extract_imports;
    use crate::lang::import_rules::Binding;
    use crate::parsed::parse;
    use crate::test_imports::{assert_binds, related, sources, write_tree};
    use crate::types::Lang;

    #[test]
    fn a_file_is_required_wherever_a_call_can_stand() {
        for (content, source) in [
            ("require 'a/b'\n", "a/b"),
            ("require(\"a/b\") # why\n", "a/b"),
            ("require 'a' if b\n", "a"),
            ("begin\n  require 'a'\nrescue LoadError\nend\n", "a"),
            ("def f\n  require 'a'\nend\n", "a"),
            ("require './u'\n", "./u"),
            ("require_relative 'u'\n", "./u"),
            ("require_relative '../u'\n", "../u"),
            ("require_relative '/u'\n", "/u"),
            ("load 'tasks/a.rake', true\n", "tasks/a.rake"),
            ("module A\n  autoload :B, 'a/b'\nend\n", "a/b"),
        ] {
            assert_eq!(sources(content, Lang::Ruby), [source], "{content:?}");
        }
    }

    #[test]
    fn a_call_that_spells_no_file_is_no_import() {
        for content in [
            "require \"#{x}/u\"\n",
            "require_relative \"#{x}\"\n",
            "require \"a\\tb\"\n",
            "require x\n",
            "require 'a' 'b'\n",
            "require File.join('a', 'b')\n",
            "require\n",
            "autoload name, path\n",
            "gem 'a', require: false\n",
            "params.require('a')\n",
            "YAML.load('a: 1')\n",
            "# require 'a'\n",
            "x = \"\nrequire 'a'\n\"\n",
        ] {
            assert!(sources(content, Lang::Ruby).is_empty(), "{content:?}");
        }
    }

    #[test]
    fn a_required_file_gives_every_name_it_defines() {
        assert_binds(
            "require 'a'\nautoload :B, 'b'\n",
            Lang::Ruby,
            &[("a", vec![Binding::Glob]), ("b", vec![Binding::Glob])],
        );
    }

    #[test]
    fn a_required_file_is_on_the_line_that_names_it() {
        let import = extract_imports(&parse("\nautoload :A,\n  'a'\n", Lang::Ruby)).remove(0);
        assert_eq!((import.line, import.start_line, import.end_line), (3, 2, 3));
    }

    /// Writes `files`, and asserts what each of `importers` requires of them.
    fn assert_requires(files: &[(&str, &str)], importers: &[(&str, &[&str])]) {
        let tmp = tempfile::tempdir().unwrap();
        write_tree(tmp.path(), files);
        for (importer, required) in importers {
            assert_eq!(related(tmp.path(), importer), *required, "{importer}");
        }
    }

    #[test]
    fn a_relative_name_is_a_path_from_the_file() {
        assert_requires(
            &[
                ("u.rb", ""),
                ("a/u.rb", ""),
                ("a/v.x.rb", ""),
                ("a/tasks.rake", ""),
                (
                    "a/main.rb",
                    "require_relative 'u'\nrequire './v.x'\nrequire '../u.rb'\nload './tasks.rake'\nrequire './gone'\n",
                ),
            ],
            &[("a/main.rb", &["a/u.rb", "a/v.x.rb", "u.rb", "a/tasks.rake"])],
        );
    }

    /// A process that Bundler starts runs where the `Gemfile` is.
    #[test]
    fn a_name_relative_to_the_process_is_also_one_from_the_gemfile() {
        assert_requires(
            &[
                ("Gemfile", ""),
                ("app.rb", ""),
                ("test/app_test.rb", "require './app'\n"),
            ],
            &[("test/app_test.rb", &["app.rb"])],
        );
    }

    #[test]
    fn a_name_on_the_load_path_is_in_the_lib_of_its_gem() {
        assert_requires(
            &[
                ("a.gemspec", ""),
                ("lib/a.rb", "require 'a/b'\nautoload :C, 'a/c'\n"),
                (
                    "lib/a/b.rb",
                    "require 'a'\nrequire 'json'\nrequire 'rack'\n",
                ),
                ("lib/a/c.rb", "require 'b'\n"),
                ("exe/a", ""),
            ],
            &[
                ("lib/a.rb", &["lib/a/b.rb", "lib/a/c.rb"]),
                ("lib/a/b.rb", &["lib/a.rb"]),
                ("lib/a/c.rb", &[]),
            ],
        );
    }

    /// A gem and a bundle put a project's own directories before Ruby's.
    #[test]
    fn a_file_on_the_load_path_hides_the_standard_library() {
        assert_requires(
            &[
                ("a.gemspec", ""),
                ("lib/json.rb", ""),
                ("lib/a.rb", "require 'json'\nrequire 'set'\n"),
            ],
            &[("lib/a.rb", &["lib/json.rb"])],
        );
    }

    #[test]
    fn a_gemspec_names_the_directories_it_puts_on_the_load_path() {
        for (paths, found) in [
            (
                "s.require_paths = ['src', \"ext\"]",
                &["src/a.rb", "ext/b.rb"][..],
            ),
            ("s.require_paths = %w[src ext]", &["src/a.rb", "ext/b.rb"]),
            ("s.require_path = 'src'", &["src/a.rb"]),
            ("s.name = 'src'", &["lib/a.rb"]),
        ] {
            let gemspec = format!("Gem::Specification.new do |s|\n  {paths}\nend\n");
            assert_requires(
                &[
                    ("a.gemspec", &gemspec),
                    ("src/a.rb", ""),
                    ("ext/b.rb", ""),
                    ("lib/a.rb", ""),
                    ("bin/run.rb", "require 'a'\nrequire 'b'\n"),
                ],
                &[("bin/run.rb", found)],
            );
        }
    }

    /// Bundler looks for the gems of a path up to two directories below it.
    #[test]
    fn a_gemfile_puts_the_gems_it_takes_from_a_path_on_the_load_path() {
        let requires = "require 'one'\nrequire 'two'\nrequire 'three'\n";
        for (gemfile, found) in [
            ("gem 'one', path: '../one'\n", &["one/lib/one.rb"][..]),
            ("gem 'one', :path => '../one'\n", &["one/lib/one.rb"]),
            (
                "path '../gems' do\n  gem 'two'\nend\n",
                &["gems/two/lib/two.rb"],
            ),
            ("gemspec\n", &["app/x/y/lib/three.rb"]),
            ("gem 'one', '~> 1.0'\n", &[]),
        ] {
            assert_requires(
                &[
                    ("app/Gemfile", gemfile),
                    ("app/main.rb", requires),
                    ("app/x/y/three.gemspec", ""),
                    ("app/x/y/lib/three.rb", ""),
                    ("one/one.gemspec", ""),
                    ("one/lib/one.rb", ""),
                    ("gems/two/two.gemspec", ""),
                    ("gems/two/lib/two.rb", ""),
                ],
                &[("app/main.rb", found)],
            );
        }
    }

    /// The gem of a monorepo has a gemspec, and the repository the `Gemfile`.
    #[test]
    fn a_gem_requires_the_other_gems_of_its_bundle() {
        assert_requires(
            &[
                ("Gemfile", "gemspec\n"),
                ("all.gemspec", ""),
                ("one/one.gemspec", ""),
                ("one/lib/one.rb", "require 'two'\n"),
                ("one/lib/version.rb", ""),
                ("two/two.gemspec", ""),
                ("two/lib/two.rb", "require 'version'\n"),
                ("two/lib/version.rb", ""),
            ],
            &[
                ("one/lib/one.rb", &["two/lib/two.rb"]),
                ("two/lib/two.rb", &["two/lib/version.rb"]),
            ],
        );
    }

    #[test]
    fn an_applications_lib_is_on_the_load_path() {
        assert_requires(
            &[
                ("Gemfile", "gem 'rack'\n"),
                ("lib/a.rb", ""),
                ("app/b.rb", "require 'a'\n"),
            ],
            &[("app/b.rb", &["lib/a.rb"])],
        );
    }

    #[test]
    fn a_test_requires_from_the_directory_of_the_tests() {
        assert_requires(
            &[
                ("a.gemspec", ""),
                ("spec/spec_helper.rb", ""),
                ("spec/a/b_spec.rb", "require 'spec_helper'\n"),
                ("test/test_helper.rb", ""),
                ("test/c_test.rb", "require 'test_helper'\n"),
                ("lib/a.rb", "require 'test_helper'\n"),
            ],
            &[
                ("spec/a/b_spec.rb", &["spec/spec_helper.rb"]),
                ("test/c_test.rb", &["test/test_helper.rb"]),
                ("lib/a.rb", &[]),
            ],
        );
    }
}
