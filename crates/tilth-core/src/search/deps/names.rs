//! What the names in a file mean: whether one is a type of the target, by the
//! rule of its language for what a plain name, a written-out one and an
//! imported one stand for.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;

use tree_sitter::{Node, Point};

use super::{Call, Link};
use crate::imports::references;
use crate::lang::definitions::{Reader, Thing};
use crate::lang::import_rules::{Binding, Import, ImportRules, Members, Reference, ancestors};
use crate::lang::table::spec;
use crate::lines::line_of;
use crate::parsed::Parsed;
use crate::search::callers::CallerMatch;
use crate::search::scope::{Caller, is_word_char, walk_to_enclosing_definition};
use crate::source::mentions_of;
use crate::types::Lang;

/// A name part by part, the outermost first: `x`, `y`, `Till`.
pub(super) type Parts = Vec<String>;

/// What the target defines at its top level, by the names other files reach
/// it under.
pub(super) struct Exports<'a> {
    path: &'a Path,
    lang: Lang,
    items: Vec<Item>,
}

/// One thing the target defines at its top level, or in a module there.
struct Item {
    /// Its name in the target's outline.
    name: String,
    /// The package it is in, or the modules around it.
    package: Parts,
    /// The last part of its name, which every use of it spells.
    word: String,
    kind: ItemKind,
}

enum ItemKind {
    /// A function or a variable, which only an import is read for: a call
    /// finds the rest.
    Value,
    Type,
    /// A module other files can add to, and the names of what the target
    /// itself puts in it, but for the types there, which are items too.
    OpenModule(HashSet<String>),
}

impl Item {
    fn is_type(&self) -> bool {
        !matches!(self.kind, ItemKind::Value)
    }

    /// Whether the name that ends at it, and goes on with `next`, is of the
    /// target.
    fn holds(&self, next: Option<&str>) -> bool {
        match &self.kind {
            ItemKind::Value | ItemKind::Type => true,
            ItemKind::OpenModule(members) => next.is_none_or(|next| members.contains(next)),
        }
    }

    /// Whether `source`, what an import names, is this item or a member of it.
    fn is_named_by(&self, source: &[String], rules: &ImportRules) -> bool {
        let Some(rest) = source.strip_prefix(self.package.as_slice()) else {
            return false;
        };
        match rest {
            [word] => *word == self.word,
            // Without packages, what a name goes on with is another module's.
            [word, ..] => *word == self.word && self.is_type() && rules.package.is_some(),
            [] => false,
        }
    }
}

impl<'a> Exports<'a> {
    /// What `parsed`, the target at `path`, defines. `None` in a language
    /// that reaches another file's types only by an import of the file.
    pub(super) fn of(path: &'a Path, parsed: &Parsed) -> Option<Self> {
        spec(parsed.lang()).imports.names_type?;
        let mut items = Vec::new();
        Definitions {
            parsed,
            lines: parsed.lines(),
        }
        .collect(parsed.root(), &[], &mut items);
        Some(Self {
            path,
            lang: parsed.lang(),
            items,
        })
    }

    /// The names of the types, as the target's outline gives them.
    pub(super) fn types(&self) -> impl Iterator<Item = &str> {
        let types = self.items.iter().filter(|item| item.is_type());
        types.map(|item| item.name.as_str())
    }

    /// Leaves out what is not among the `searched` names.
    pub(super) fn retain(&mut self, searched: &HashSet<String>) {
        self.items.retain(|item| searched.contains(&item.name));
    }

    /// What a file that uses `name` spells of it.
    pub(super) fn word<'n>(&'n self, name: &'n str) -> &'n str {
        let item = self.items.iter().find(|item| item.name == name);
        item.map_or(name, |item| &item.word)
    }

    /// The word before an import that gives every file of the program its
    /// names: C#'s `global using`.
    pub(super) fn program_wide(&self) -> Option<&'static str> {
        spec(self.lang).imports.program_wide
    }

    fn has_package(&self, package: &[String]) -> bool {
        self.items.iter().any(|item| item.package == package)
    }

    /// Whether a file of `lang` can name what the target defines.
    fn is_read_from(&self, lang: Lang) -> bool {
        let is_jvm = |lang| {
            let package = spec(lang).imports.package.as_ref();
            package.is_some_and(|package| matches!(package.members, Members::Jvm))
        };
        lang == self.lang || (is_jvm(lang) && is_jvm(self.lang))
    }
}

/// Reads the definitions of a file as [`Item`]s.
struct Definitions<'a> {
    parsed: &'a Parsed,
    lines: Vec<&'a str>,
}

impl Definitions<'_> {
    /// Adds what `node` holds to `out`, but for what a definition holds that
    /// is no module, and gives the names of what is no type. `outer` are the
    /// modules around it.
    fn collect(&self, node: Node, outer: &[String], out: &mut Vec<Item>) -> HashSet<String> {
        let rules = spec(self.parsed.lang());
        let package = rules.imports.package.as_ref();
        let is_program = package.is_some_and(|p| matches!(p.members, Members::Program));
        let mut values = HashSet::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            let defines = &rules.defines;
            let Some(definition) = defines.read(child, &self.lines, Reader::Outline) else {
                values.extend(self.collect(child, outer, out));
                continue;
            };
            let thing = definition.thing();
            let is_module = thing == Thing::Module;
            if is_module && package.is_some_and(|p| matches!(p.members, Members::Namespace)) {
                self.collect(child, outer, out);
                continue;
            }
            // A struct of Elixir goes by the word that defines it: its type
            // is the module around it.
            let is_keyword = definition.name() == defines.key_of(child, &self.lines);
            let is_type = thing.is_type() && !is_keyword;
            if !is_type {
                values.extend(definition.names().map(|name| name.text.clone()));
            }
            // What a module of Elixir or Ruby holds, but a type of its own,
            // is reached through the module.
            let in_module = !outer.is_empty() && (!is_type || thing == Thing::Type);
            for defined in definition.names() {
                let mut name = parts(&defined.text);
                let (Some(word), false) = (name.pop(), in_module) else {
                    continue;
                };
                let mut around = package.map_or_else(
                    || outer.to_vec(),
                    |package| parts(&(package.around)(child, self.parsed.text())[0]),
                );
                around.append(&mut name);
                let mut kind = if is_type {
                    ItemKind::Type
                } else {
                    ItemKind::Value
                };
                if is_module {
                    let inside: Parts = around.iter().chain([&word]).cloned().collect();
                    let types = out.len();
                    let members = self.collect(child, &inside, out);
                    // One that holds only types is a place for names, which every
                    // file that adds to it opens again.
                    if is_program && members.is_empty() && out.len() > types {
                        continue;
                    }
                    if is_program {
                        kind = ItemKind::OpenModule(members);
                    }
                }
                out.push(Item {
                    name: defined.text.clone(),
                    package: around,
                    word,
                    kind,
                });
            }
        }
        values
    }
}

/// What the names in one file say of the target.
#[derive(Default)]
pub(super) struct Reading {
    /// What each of the file's calls of the target's names means, in order.
    pub(super) calls: Vec<Meaning>,
    /// The uses of the target's types that no call shows, once in each scope,
    /// but for those that mean another thing.
    pub(super) uses: Vec<(Call, Meaning)>,
    /// First lines of the imports that name what the target defines, or that
    /// give a use of it its meaning.
    pub(super) import_lines: Vec<u32>,
    /// The file is in the target's package.
    pub(super) same_package: bool,
    /// An import of the file gives every file of its program the names of a
    /// package of the target.
    pub(super) is_program_wide: bool,
    /// What `Meaning::UnlessNearer` tells of, by its place here.
    pub(super) nearer: Vec<Nearer>,
    /// The types it defines by a name of one of the target's, each with its
    /// package.
    pub(super) defines: Vec<(Parts, String)>,
}

/// The packages whose own type of a name is meant before the target's.
#[derive(PartialEq, Eq)]
pub(super) struct Nearer {
    pub(super) word: String,
    pub(super) packages: Vec<Parts>,
    /// First line of the import that gives the name the target's meaning
    /// where none of them has such a type.
    pub(super) import_line: Option<u32>,
}

/// What a name in a file says of the target, the surest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Meaning {
    Target(Link),
    /// It is the target's, unless one of the packages at this place in
    /// `Reading::nearer` has a type of the name, which other files say.
    UnlessNearer(Link, usize),
    /// It is the target's if an import that holds for the whole program says
    /// so, and else another thing. Which files are of one program only its
    /// build says, so it is then by name.
    IfProgramWide,
    /// It names another thing.
    Another,
    /// Nothing in the file says.
    Unsaid,
}

/// Where the name of a type of the target stands in a file.
struct Occurrence<'t> {
    node: Node<'t>,
    word: &'t str,
    written: Written<'t>,
}

/// A name as the code around it writes it: `x.y.Till.MAX`, at `Till`.
pub(super) struct Written<'t> {
    /// `x`, `y`.
    pub(super) before: Vec<&'t str>,
    /// It starts at the outermost package, by the mark the language has.
    pub(super) from_root: bool,
    /// `MAX`.
    pub(super) after: Vec<&'t str>,
}

impl<'t> Written<'t> {
    /// The name around `at` of `text`. `None` for a member of an expression
    /// (`make().Till`). `root` is what a name that starts at the outermost
    /// package starts with.
    pub(super) fn read(text: &'t str, at: &Range<usize>, root: Option<&str>) -> Option<Self> {
        const SEPARATORS: [&str; 3] = ["::", ".", "\\"];
        let mut before = Vec::new();
        let mut start = at.start;
        let mut follows_nothing = false;
        while let Some(rest) = SEPARATORS
            .iter()
            .find_map(|separator| text[..start].strip_suffix(separator))
        {
            // `a..Till`, `...Till`
            if rest.ends_with('.') {
                break;
            }
            let lead = rest.trim_end_matches(is_word_char);
            if lead.len() == rest.len() {
                start = rest.len();
                follows_nothing = true;
                break;
            }
            before.push(&rest[lead.len()..]);
            start = lead.len();
        }
        before.reverse();
        let from_root = root.is_some_and(|root| text[start..at.start].starts_with(root));
        if from_root {
            let mark = root.map_or(0, |root| parts(root).len());
            before.drain(..mark);
        } else if follows_nothing {
            return None;
        }
        let mut after = Vec::new();
        let mut rest = &text[at.end..];
        while let Some(name) = ["?.", "::", ".", "\\"]
            .iter()
            .find_map(|separator| rest.trim_start().strip_prefix(separator))
            .map(str::trim_start)
        {
            let end = name.find(|c| !is_word_char(c)).unwrap_or(name.len());
            if end == 0 {
                break;
            }
            after.push(&name[..end]);
            rest = &name[end..];
        }
        Some(Self {
            before,
            from_root,
            after,
        })
    }
}

impl<'t> Written<'t> {
    /// The name right after it.
    fn next(&self) -> Option<&'t str> {
        self.after.first().copied()
    }

    fn is_plain(&self) -> bool {
        self.before.is_empty() && !self.from_root
    }
}

/// One file, and what its own statements say of the names in it.
struct File<'t> {
    exports: &'t Exports<'t>,
    rules: &'static ImportRules,
    parsed: &'t Parsed,
    lines: Vec<&'t str>,
    imports: Vec<Imported>,
    /// Its packages are directories, which only an import of one leads to.
    by_directory: bool,
    /// Whether its packages can be the target's: by directory only beside it.
    is_near: bool,
}

/// One import of a file.
struct Imported {
    /// What it names.
    source: Parts,
    bindings: Vec<Binding>,
    /// `None` for one that the search for the target's importers read.
    line: Option<u32>,
    /// The item of the target it names, or a member of one.
    names_item: bool,
    /// What it names is a type of the target.
    names_type: bool,
}

impl Exports<'_> {
    /// Reads `parsed`, the file at `path`, for the names of the target.
    /// `sites` are its calls of them, and `importer_bindings` what its
    /// imports of the target's file or directory bind. `None` for a file of a
    /// language that cannot name them.
    pub(super) fn read(
        &self,
        path: &Path,
        parsed: &Parsed,
        sites: &[(String, CallerMatch)],
        importer_bindings: &[Binding],
    ) -> Option<Reading> {
        if !self.is_read_from(parsed.lang()) {
            return None;
        }
        let rules = &spec(parsed.lang()).imports;
        let names_type = rules.names_type?;
        let members = rules.package.as_ref().map(|package| &package.members);
        let by_directory = matches!(members, Some(Members::Directory { .. }));
        let references = references(parsed);
        let imports = if by_directory {
            self.imports_of_directory(importer_bindings)
        } else {
            let imports = references.iter().filter_map(Reference::import);
            imports.filter_map(|i| self.imported(i, rules)).collect()
        };
        let file = File {
            exports: self,
            rules,
            parsed,
            lines: parsed.lines(),
            imports,
            by_directory,
            is_near: !by_directory || path.parent() == self.path.parent(),
        };
        let (named, declared): (Vec<_>, Vec<_>) = file
            .occurrences(&references)
            .into_iter()
            .partition(|at| names_type(at.node, parsed.text()));
        let own: Vec<Own> = declared.iter().filter_map(|at| file.own(at)).collect();
        let loads_target = importer_bindings.contains(&Binding::Glob);
        Some(file.reading(&named, &own, sites, loads_target))
    }

    /// The imports that name the target's directory, as ones of the package
    /// its files declare.
    fn imports_of_directory(&self, bindings: &[Binding]) -> Vec<Imported> {
        let Some(item) = self.items.first() else {
            return Vec::new();
        };
        vec![Imported {
            source: item.package.clone(),
            bindings: bindings.to_vec(),
            line: None,
            names_item: false,
            names_type: false,
        }]
    }

    fn imported(&self, import: &Import, rules: &ImportRules) -> Option<Imported> {
        // `using Tills = List<Till>` names no one thing.
        let is_name = |c| is_word_char(c) || matches!(c, '.' | ':' | '\\' | '*');
        // A Scala selector that binds nothing hides the name: `Till => _`.
        let hides = import.bindings.is_empty() && rules.package.is_some();
        if hides || !import.source.chars().all(is_name) {
            return None;
        }
        let mut source = parts(&import.source);
        // Scala's wildcard is a word too.
        if import.bindings == [Binding::Glob] && source.last().is_some_and(|last| last == "_") {
            source.pop();
        }
        let named = || self.items.iter().filter(|i| i.is_named_by(&source, rules));
        Some(Imported {
            names_item: named().next().is_some(),
            names_type: named().any(|i| i.is_type() && i.package.len() + 1 == source.len()),
            source,
            bindings: import.bindings.clone(),
            line: Some(import.start_line),
        })
    }
}

/// A type of a file's own by a name a type of the target has.
struct Own<'t> {
    word: &'t str,
    /// Where the plain name means it: the whole file, but for a type's
    /// parameter only what declares it.
    seen_in: Range<usize>,
    /// The package whose files can use it by the plain name too.
    package: Option<Parts>,
}

/// How a name comes to mean a type of the target.
struct Tie<'t, 'f> {
    item: &'t Item,
    meaning: Meaning,
    import: Option<&'f Imported>,
    /// The packages whose own type of the name would be meant before it.
    nearer: Vec<Parts>,
}

/// The nodes that declare a parameter for a type, in the grammars that have one.
const TYPE_PARAMETER_KINDS: &[&str] = &[
    "type_parameter",
    "type_parameters",
    "type_parameter_declaration",
];

/// The name an import binds to all or one thing of what it names.
fn bound_name(binding: &Binding) -> Option<&str> {
    match binding {
        Binding::Source { name } | Binding::Member { name, .. } => Some(name),
        Binding::Glob => None,
    }
}

impl<'t> File<'t> {
    /// Each place that spells a name a type of the target may go by here: its
    /// own, or one that an import gives it. An import's own words are none,
    /// and neither is what an import takes from inside a type.
    fn occurrences(&self, references: &[Reference]) -> Vec<Occurrence<'t>> {
        let types = self.exports.items.iter().filter(|item| item.is_type());
        let imported = self.imports.iter().filter(|import| import.names_type);
        let bound = imported.flat_map(|import| import.bindings.iter().filter_map(bound_name));
        let words: HashSet<&str> = types.map(|item| item.word.as_str()).chain(bound).collect();
        let root = self.rules.package.as_ref().and_then(|package| package.root);
        let text = self.parsed.text();
        let mut found = Vec::new();
        for at in words.into_iter().flat_map(|word| mentions_of(text, word)) {
            let node = self.parsed.root();
            let Some(node) = node.named_descendant_for_byte_range(at.start, at.end) else {
                continue;
            };
            // A name of Elixir is one node, `A.Till`, and in `Till.B` it goes
            // on to name another module.
            let is_name = node.end_byte() == at.end
                && (node.start_byte() == at.start || text[..at.start].ends_with('.'));
            let line = line_of(node);
            let mut statements = references.iter().map(Reference::lines);
            if !is_name || statements.any(|statement| statement.holds(line)) {
                continue;
            }
            if let Some(written) = Written::read(text, &at, root) {
                let word = &text[at];
                found.push(Occurrence {
                    node,
                    word,
                    written,
                });
            }
        }
        found.sort_by_key(|at| at.node.start_byte());
        found
    }

    /// The type of the file's own that the name at `at`, which names no type
    /// there, is given to: a definition, or a parameter for a type.
    fn own(&self, at: &Occurrence<'t>) -> Option<Own<'t>> {
        if !at.written.is_plain() {
            return None;
        }
        let around = walk_to_enclosing_definition(at.node, &self.lines, self.parsed.lang());
        let parent = at.node.parent();
        if parent.is_some_and(|parent| TYPE_PARAMETER_KINDS.contains(&parent.kind())) {
            let holder = around.map_or_else(|| self.parsed.root(), |(node, ..)| node);
            return Some(Own {
                word: at.word,
                seen_in: holder.byte_range(),
                package: None,
            });
        }
        let (node, thing, path) = around?;
        let continues = self.rules.package.as_ref().map(|package| package.continues);
        // One part of a type that the target holds another part of.
        let is_the_targets = || {
            let package = self.packages_around(node).next();
            let mut items = self.exports.items.iter();
            continues.is_some_and(|continues| continues(node, self.parsed.text()))
                && items.any(|i| i.word == at.word && Some(&i.package) == package.as_ref())
        };
        let package = || {
            let defines = &spec(self.parsed.lang()).defines;
            let is_type = |around: Node| {
                defines.is_type(around, &self.lines) && !defines.is_module(around, &self.lines)
            };
            let is_nested = ancestors(node).any(is_type);
            let package = self.packages_around(node).next();
            package.filter(|package| !is_nested && !package.is_empty())
        };
        (thing.is_type() && path.name == at.word && !is_the_targets()).then(|| Own {
            word: at.word,
            seen_in: self.parsed.root().byte_range(),
            package: package(),
        })
    }

    /// The packages whose names the code at `node` can use as they stand.
    fn packages_around(&self, node: Node<'t>) -> impl Iterator<Item = Parts> {
        let package = self.rules.package.as_ref().filter(|_| self.is_near);
        let around = package.map(|package| (package.around)(node, self.parsed.text()));
        around.into_iter().flatten().map(|name| parts(&name))
    }

    /// The type of the target that the name at `at` means, and how. `own` are
    /// the file's own types.
    fn meaning(&self, at: &Occurrence<'t>, own: &[Own]) -> Option<Tie<'t, '_>> {
        let tie = |item, meaning, import| Tie {
            item,
            meaning,
            import,
            nearer: Vec::new(),
        };
        let Written {
            before, from_root, ..
        } = &at.written;
        let next = at.written.next();
        let is_own = |own: &Own| own.word == at.word && own.seen_in.contains(&at.node.start_byte());
        if at.written.is_plain() && own.iter().any(is_own) {
            return None;
        }
        let mut types = self.exports.items.iter().filter(|item| item.is_type());
        let head = before.first().copied().unwrap_or(at.word);
        let binds_head = |import: &&Imported| {
            let mut names = import.bindings.iter().filter_map(bound_name);
            !from_root && names.any(|name| name == head)
        };
        let mut bound = self.imports.iter().filter(binds_head).peekable();
        if bound.peek().is_some() {
            // An import says what its name means, whatever else it could.
            return bound.find_map(|import| {
                let rest = before.iter().chain([&at.word]).skip(1);
                let source = import.source.iter().cloned();
                let full: Parts = source.chain(rest.map(ToString::to_string)).collect();
                let item = types
                    .clone()
                    .find(|item| item.is_named_by(&full, self.rules) && item.holds(next))?;
                Some(tie(item, Meaning::Target(Link::Imports), Some(import)))
            });
        }
        let ends = |package: &[String], path: &[String]| {
            path.strip_prefix(package)
                .is_some_and(|rest| rest.iter().eq(before.iter()))
        };
        types.find_map(|item| {
            if item.word != at.word || !item.holds(next) {
                return None;
            }
            let package = self.rules.package.as_ref();
            let is_written_out = match package.map(|package| package.root) {
                // The name says all of it.
                None => true,
                Some(None) => !before.is_empty() && !self.by_directory,
                Some(Some(_)) => *from_root,
            };
            if is_written_out && ends(&[], &item.package) {
                return Some(tie(item, Meaning::Target(Link::Imports), None));
            }
            if *from_root {
                return None;
            }
            let mut around: Vec<Parts> = self.packages_around(at.node).collect();
            let place = around.iter().position(|p| ends(p, &item.package));
            if let Some(place) = place {
                let link = match (around[place].is_empty(), before.is_empty()) {
                    (false, _) => Link::SamePackage,
                    // Two files that declare no package may be of two programs.
                    (true, true) => Link::ByName,
                    (true, false) => Link::Imports,
                };
                around.truncate(if before.is_empty() { place } else { 0 });
                return Some(Tie {
                    nearer: around,
                    ..tie(item, Meaning::Target(link), None)
                });
            }
            let mut globs = self.imports.iter().filter(|import| import.is_glob());
            if let Some(import) = globs.find(|import| ends(&import.source, &item.package)) {
                let is_before = package.is_some_and(|package| package.is_before_globs);
                around.truncate(usize::from(is_before && before.is_empty()));
                // Two files that declare no package may be of two programs.
                around.retain(|package| !package.is_empty());
                return Some(Tie {
                    nearer: around,
                    ..tie(item, Meaning::Target(Link::Imports), Some(import))
                });
            }
            (self.rules.program_wide.is_some() && at.written.is_plain())
                .then(|| tie(item, Meaning::IfProgramWide, None))
        })
    }

    /// What the names say of the target: `named`, which may be its types, and
    /// those its call `sites` are written with. The file `loads_target` when it
    /// runs the target's file by its path, which ties all it uses of it.
    fn reading(
        &self,
        named: &[Occurrence<'t>],
        own: &[Own],
        sites: &[(String, CallerMatch)],
        loads_target: bool,
    ) -> Reading {
        // By a word and what follows it, on each line and in the whole file.
        let mut meanings: HashMap<(&str, Option<&str>, Option<u32>), Meaning> = HashMap::new();
        let mut import_lines: Vec<u32> = self
            .imports
            .iter()
            .filter(|import| import.names_item)
            .filter_map(|import| import.line)
            .collect();
        let mut uses = Vec::new();
        let mut nearer: Vec<Nearer> = Vec::new();
        for at in named {
            let found = self.meaning(at, own);
            let line_of_import = |tie: &Tie| tie.import.and_then(|import| import.line);
            let meaning = match &found {
                None => Meaning::Another,
                Some(_) if loads_target => Meaning::Target(Link::Imports),
                Some(_) if !self.has_certain_members() => Meaning::Target(Link::ByName),
                Some(tie) => match tie.meaning {
                    Meaning::Target(link) if !tie.nearer.is_empty() => {
                        let one = Nearer {
                            word: at.word.to_owned(),
                            packages: tie.nearer.clone(),
                            import_line: line_of_import(tie),
                        };
                        let known = nearer.iter().position(|known| *known == one);
                        let place = known.unwrap_or(nearer.len());
                        if place == nearer.len() {
                            nearer.push(one);
                        }
                        Meaning::UnlessNearer(link, place)
                    }
                    meaning => meaning,
                },
            };
            // A name can be written two ways, and one of them says more.
            let line = line_of(at.node);
            for place in [Some(line), None] {
                let word = (at.word, at.written.next(), place);
                let known = meanings.entry(word).or_insert(meaning);
                *known = meaning.min(*known);
            }
            if let Some(tie) = found {
                let link = match meaning {
                    Meaning::Target(link) => {
                        import_lines.extend(line_of_import(&tie));
                        link
                    }
                    Meaning::UnlessNearer(link, _) => link,
                    _ => Link::ByName,
                };
                let call = Call {
                    caller: self.scope_of(at.node),
                    name: tie.item.name.clone(),
                    line,
                    link,
                };
                uses.push((call, meaning));
            }
        }
        let calls: Vec<Meaning> = sites
            .iter()
            .map(|(name, m)| {
                let is_bare = m.qualifier.is_none() && m.head.as_ref() == Some(name);
                // A call can stand on a later line than what it is written
                // through, but its own name stands on its line.
                let through = m.qualifier.as_deref().and_then(|word| {
                    let on = |line| meanings.get(&(word, Some(name.as_str()), line));
                    on(Some(m.line)).or_else(|| on(None))
                });
                let known = through.or_else(|| meanings.get(&(name, None, Some(m.line))));
                match known {
                    Some(meaning) => *meaning,
                    None if is_bare => self.meaning_of_bare(name, &mut import_lines),
                    None => Meaning::Unsaid,
                }
            })
            .collect();
        // A call that says as much of the name shows the use of it too.
        let mut shown: HashMap<(&Caller, &str), Meaning> = HashMap::new();
        for ((name, m), &meaning) in sites.iter().zip(&calls) {
            let known = shown.entry((&m.caller, name)).or_insert(meaning);
            *known = meaning.min(*known);
        }
        let mut seen = HashSet::new();
        uses.retain(|(one, meaning)| {
            let call = shown.get(&(&one.caller, one.name.as_str()));
            call.is_none_or(|call| call > meaning)
                && seen.insert((one.caller.clone(), one.name.clone()))
        });
        import_lines.sort_unstable();
        import_lines.dedup();
        let first = named.first().map(|at| at.node);
        Reading {
            calls,
            uses,
            import_lines,
            same_package: first
                .or_else(|| self.node_at(sites.first()?.1.line))
                .is_some_and(|node| self.is_in_package(node)),
            is_program_wide: self.has_program_wide_import(),
            nearer,
            defines: own
                .iter()
                .filter_map(|own| Some((own.package.clone()?, own.word.to_owned())))
                .collect(),
        }
    }

    /// Whether an import that holds for the whole program takes a package of
    /// the target.
    fn has_program_wide_import(&self) -> bool {
        let is_wide = |import: &Imported| {
            let line = import
                .line
                .and_then(|line| self.lines.get(line as usize - 1));
            line.zip(self.rules.program_wide)
                .is_some_and(|(line, word)| line.trim_start().starts_with(word))
        };
        self.imports.iter().any(|import| {
            import.is_glob() && self.exports.has_package(&import.source) && is_wide(import)
        })
    }

    /// What a bare call of `name`, which is no type's, means by the imports
    /// that bind it. Adds the line of the one that gives it the target's.
    fn meaning_of_bare(&self, name: &str, import_lines: &mut Vec<u32>) -> Meaning {
        let mut binding = self
            .imports
            .iter()
            .filter(|import| {
                import
                    .bindings
                    .iter()
                    .filter_map(bound_name)
                    .any(|b| b == name)
            })
            .peekable();
        if binding.peek().is_some() {
            if binding.any(|import| import.names_item) {
                return Meaning::Target(Link::Imports);
            }
            // A member of the target can be another type's by inheritance, and
            // is then imported from there.
            let is_member = !self.exports.items.iter().any(|item| item.name == name);
            return if is_member {
                Meaning::Unsaid
            } else {
                Meaning::Another
            };
        }
        let gives_it = |import: &&Imported| {
            let mut items = self.exports.items.iter();
            import.is_glob()
                && (import.names_item
                    || items.any(|item| item.name == name && item.package == import.source))
        };
        self.imports
            .iter()
            .find(gives_it)
            .map_or(Meaning::Unsaid, |import| {
                import_lines.extend(import.line);
                Meaning::Target(Link::Imports)
            })
    }

    fn scope_of(&self, node: Node<'t>) -> Caller {
        walk_to_enclosing_definition(node, &self.lines, self.parsed.lang())
            .map_or(Caller::TopLevel, |(_, _, path)| Caller::Definition(path))
    }

    /// The node that starts on `line`.
    fn node_at(&self, line: u32) -> Option<Node<'t>> {
        let row = line as usize - 1;
        let text = self.lines.get(row)?;
        let start = Point::new(row, text.len() - text.trim_start().len());
        self.parsed.root().descendant_for_point_range(start, start)
    }

    /// Whether the code at `node` is in a package of the target's, and in one
    /// that has a name and holds for sure.
    fn is_in_package(&self, node: Node<'t>) -> bool {
        self.has_certain_members()
            && self
                .packages_around(node)
                .next()
                .is_some_and(|package| !package.is_empty() && self.exports.has_package(&package))
    }

    /// Whether a name says which thing it means, wherever the file that
    /// defines it is.
    fn has_certain_members(&self) -> bool {
        let package = self.rules.package.as_ref();
        package.is_none_or(|package| !matches!(package.members, Members::Program))
    }
}

impl Imported {
    fn is_glob(&self) -> bool {
        self.bindings.contains(&Binding::Glob)
    }
}

/// The parts of `name`, whatever marks part them.
pub(super) fn parts(name: &str) -> Parts {
    let parts = name.split(|c| !is_word_char(c));
    parts
        .filter(|part| !part.is_empty())
        .map(ToString::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::Link::{self, ByName, Imports, SamePackage};
    use super::super::tests::calls_of;

    /// A file that may use the target: its path, its text, and the first line
    /// of each use of the target there with the name used and how it is tied.
    type Case<'a> = (&'a str, &'a str, &'a [(u32, &'a str, Link)]);

    /// Each case holds in one tree with the target, so none may be a
    /// dependent for what another says.
    fn assert_uses((target, text): (&str, &str), cases: &[Case]) {
        let mut files = vec![(target, text)];
        files.extend(cases.iter().map(|&(path, text, _)| (path, text)));
        let found = calls_of(&files, target);
        for (path, text, expected) in cases {
            let of_file = found.iter().filter(|(file, ..)| file == path);
            let uses: Vec<_> = of_file.map(|(_, l, n, k)| (*l, n.as_str(), *k)).collect();
            assert_eq!(uses, *expected, "{path}:\n{text}");
        }
    }

    const JAVA: (&str, &str) = (
        "x/y/Till.java",
        "package x.y;\npublic class Till {\n    public static int MAX = 1;\n    \
         public static void open() {}\n}\n",
    );

    #[test]
    fn a_java_type_is_used_wherever_its_name_stands_for_it() {
        let one = |body: &str| format!("package a;\nimport x.y.Till;\n{body}\n");
        let bodies = [
            ("Extends", "class A extends Till {}"),
            ("Implements", "class A implements Till {}"),
            ("Parameter", "class A { void f(Till t) {} }"),
            ("Return", "class A { Till f() { return null; } }"),
            ("Field", "class A { Till t; }"),
            ("Argument", "class A { java.util.List<Till> t; }"),
            ("Bound", "class A<T extends Till> {}"),
            ("Array", "class A { Till[] t; }"),
            ("Throws", "class A { void f() throws Till {} }"),
            ("Catch", "class A { void f() { try {} catch (Till e) {} } }"),
            ("New", "class A { Object f() { return new Till(); } }"),
            (
                "Cast",
                "class A { Object f(Object o) { return (Till) o; } }",
            ),
            (
                "Is",
                "class A { boolean f(Object o) { return o instanceof Till; } }",
            ),
            ("Annotation", "@Till class A {}"),
            ("AnnotationWithValue", "@Till(1) class A {}"),
            ("Constant", "class A { int f = Till.MAX; }"),
            ("Class", "class A { Object f = Till.class; }"),
            ("Method", "class A { Runnable f = Till::open; }"),
        ];
        let texts = bodies.map(|(name, body)| (format!("a/{name}.java"), one(body)));
        let cases: Vec<Case> = texts
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str(), &[(3, "Till", Imports)][..]))
            .collect();
        assert_uses(JAVA, &cases);
    }

    /// A type of the importer's own package is meant before one that an import
    /// of all of another package gives, and of two packages around it the
    /// nearer one's. In Scala a type of the package in another file is meant
    /// last.
    #[test]
    fn a_type_of_a_nearer_package_is_meant_before_the_targets() {
        let types = |lang: &str| match lang {
            "java" => (
                "x/Till.java",
                "package x;\npublic class Till {\n  public static void open() {}\n}\n",
            ),
            "kt" => (
                "x/Till.kt",
                "package x\nclass Till {\n  companion object { fun open() {} }\n}\n",
            ),
            "scala" => (
                "x/Till.scala",
                "package x\nobject Till {\n  def open(): Unit = ()\n}\n",
            ),
            _ => (
                "x/Till.cs",
                "namespace X;\npublic class Till {\n  public static void Open() {}\n}\n",
            ),
        };
        let both = |open| {
            let mut found = [(4, "Till", Imports), (4, open, Imports)];
            found.sort_unstable();
            found
        };
        for (lang, own, nested, uses, found) in [
            (
                "java",
                "package y;\nclass Till {}\n",
                "package y;\nclass Rack { static class Till {} }\n",
                "package y;\nimport x.*;\nclass Use {\n  void f() { Till.open(); }\n}\n",
                both("open"),
            ),
            (
                "kt",
                "package y\nclass Till\n",
                "package y\nclass Rack { class Till }\n",
                "package y\nimport x.*\nclass Use {\n  fun f() { Till.open() }\n}\n",
                both("open"),
            ),
            (
                "cs",
                "namespace Y;\nclass Till {}\n",
                "namespace Y;\nclass Rack { class Till {} }\n",
                "using X;\nnamespace Y;\nclass Use {\n  void F() { Till.Open(); }\n}\n",
                both("Open"),
            ),
        ] {
            let (own_file, use_file) = (format!("y/Till.{lang}"), format!("y/Use.{lang}"));
            assert_uses(
                types(lang),
                &[(&own_file, own, &[]), (&use_file, uses, &[])],
            );
            assert_uses(
                types(lang),
                &[(&own_file, nested, &[]), (&use_file, uses, &found)],
            );
        }
        let scala = "package y\nimport x._\nclass Use {\n  def f() = Till.open()\n}\n";
        assert_uses(
            types("scala"),
            &[
                ("y/Till.scala", "package y\nobject Till {}\n", &[]),
                ("y/Use.scala", scala, &both("open")),
            ],
        );
        assert_uses(
            types("cs"),
            &[
                ("a.cs", "namespace X.Y;\nclass Till {}\n", &[]),
                ("b.cs", "namespace X.Y;\nclass Use { Till t; }\n", &[]),
                (
                    "c.cs",
                    "namespace X.Z;\nclass Use { Till t; }\n",
                    &[(2, "Till", SamePackage)],
                ),
            ],
        );
    }

    #[test]
    fn a_java_name_means_the_type_its_imports_and_its_package_give_it() {
        assert_uses(
            JAVA,
            &[
                (
                    "a/Import.java",
                    "package a;\nimport x.y.Till;\nclass A { Till t; }\n",
                    &[(3, "Till", Imports)],
                ),
                (
                    "a/Wildcard.java",
                    "package a;\nimport x.y.*;\nclass A { Till t; }\n",
                    &[(3, "Till", Imports)],
                ),
                (
                    "test/x/y/Same.java",
                    "package x.y;\nclass A { Till t; }\n",
                    &[(2, "Till", SamePackage)],
                ),
                (
                    "a/WrittenOut.java",
                    "package a;\nclass A { x.y.Till t; int m = x.y.Till.MAX; }\n",
                    &[(2, "Till", Imports)],
                ),
                (
                    "a/OncePerScope.java",
                    "package a;\nimport x.y.Till;\nclass A {\n  Till f(Till a) {\n    return new Till();\n  }\n  Till g() { return null; }\n}\n",
                    &[(4, "Till", Imports), (7, "Till", Imports)],
                ),
                (
                    "a/StaticCall.java",
                    "package a;\nimport x.y.Till;\nclass A {\n  void f() { Till.open(); }\n}\n",
                    &[(4, "Till", Imports), (4, "open", Imports)],
                ),
                (
                    "a/StaticImport.java",
                    "package a;\nimport static x.y.Till.open;\nclass A {\n  void f() { open(); }\n}\n",
                    &[(4, "open", Imports)],
                ),
                (
                    "a/StaticWildcard.java",
                    "package a;\nimport static x.y.Till.*;\nclass A {\n  void f() { open(); }\n}\n",
                    &[(4, "open", Imports)],
                ),
                (
                    "a/StaticImportOfHeir.java",
                    "package a;\nimport static z.Heir.open;\nclass A {\n  void f() { open(); }\n}\n",
                    &[(4, "open", ByName)],
                ),
                ("a/Nothing.java", "package a;\nclass A { Till t; }\n", &[]),
                (
                    "a/NothingCalls.java",
                    "package a;\nclass A { void f() { Till.open(); new Till(); } }\n",
                    &[],
                ),
                (
                    "a/OtherImport.java",
                    "package a;\nimport z.Till;\nimport x.y.*;\nclass A { Till t; }\n",
                    &[],
                ),
                (
                    "x/y/OtherInPackage.java",
                    "package x.y;\nimport z.Till;\nclass A { Till t; }\n",
                    &[],
                ),
                (
                    "a/OtherWrittenOut.java",
                    "package a;\nimport x.y.*;\nclass A { z.Till t; }\n",
                    &[],
                ),
                (
                    "a/Own.java",
                    "package a;\nimport x.y.*;\nclass A {\n  class Till {}\n  Till t;\n}\n",
                    &[],
                ),
                (
                    "a/Parameter.java",
                    "package a;\nimport x.y.*;\nclass A<Till> { Till t; }\n",
                    &[],
                ),
                (
                    "a/Unread.java",
                    "package a;\nimport x.y.*;\n// Till\nclass A { String s = \"Till\"; }\n",
                    &[],
                ),
            ],
        );
    }

    #[test]
    fn a_kotlin_name_means_the_type_its_imports_and_its_package_give_it() {
        let target = (
            "Till.kt",
            "package x.y\n\nclass Till {\n  companion object { val MAX = 1 }\n}\nfun ring() = 1\nfun B.toll() = 1\n",
        );
        let all = "package a\nimport x.y.Till\n\nclass A(val a: Till) : Till() {\n  fun f(b: List<Till>): Till? = null\n  \
                   fun g() = Till.MAX\n  fun h() = Till::class\n  fun i(o: Any) = o is Till\n  \
                   fun j(o: Any) = o as Till\n  @Till fun k() {}\n}\n";
        assert_uses(
            target,
            &[
                (
                    "Uses.kt",
                    all,
                    &[
                        (4, "Till", Imports),
                        (5, "Till", Imports),
                        (6, "Till", Imports),
                        (7, "Till", Imports),
                        (8, "Till", Imports),
                        (9, "Till", Imports),
                        (10, "Till", Imports),
                    ],
                ),
                (
                    "Function.kt",
                    "package a\nimport x.y.ring\nimport x.y.Till.Companion.MAX\nfun f() = ring() + MAX\n",
                    &[(4, "ring", Imports)],
                ),
                (
                    "Extension.kt",
                    "package a\nimport x.y.toll\nfun B.f() = toll()\n",
                    &[(3, "toll", Imports)],
                ),
                (
                    "Alias.kt",
                    "package a\nimport x.y.Till as T\nfun f(a: T) {}\n",
                    &[(3, "Till", Imports)],
                ),
                (
                    "AliasOfOther.kt",
                    "package x.y\nimport z.Bell as Till\nfun f(a: Till) {}\n",
                    &[],
                ),
                (
                    "Wildcard.kt",
                    "package a\nimport x.y.*\nfun f(a: Till) = ring()\n",
                    &[(3, "Till", Imports), (3, "ring", Imports)],
                ),
                (
                    "Same.kt",
                    "package x.y\nfun f(a: Till) {}\n",
                    &[(2, "Till", SamePackage)],
                ),
                (
                    "Same.java",
                    "package x.y;\nclass J { Till t; }\n",
                    &[(2, "Till", SamePackage)],
                ),
                (
                    "WrittenOut.kt",
                    "package a\nfun f(a: x.y.Till) {}\n",
                    &[(2, "Till", Imports)],
                ),
                ("Nothing.kt", "package a\nfun f(a: Till) {}\n", &[]),
                (
                    "OtherImport.kt",
                    "package a\nimport z.Till\nimport z.ring\nfun f(a: Till) = ring()\n",
                    &[],
                ),
                (
                    "Own.kt",
                    "package own\nimport x.y.*\nclass Till\nfun f(a: Till) {}\n",
                    &[],
                ),
                (
                    "Parameter.kt",
                    "package a\nimport x.y.*\nfun <Till> f(a: Till) {}\n",
                    &[],
                ),
            ],
        );
    }

    /// What one source set `expect`s, another holds the `actual` one of.
    #[test]
    fn a_kotlin_type_expected_in_one_file_and_actual_in_another_is_one() {
        let target = ("jvm/Till.kt", "package x\nactual class Till\n");
        assert_uses(
            target,
            &[
                (
                    "common/Till.kt",
                    "package x\nexpect class Till\nfun f(a: Till) {}\n",
                    &[(3, "Till", SamePackage)],
                ),
                (
                    "other/Till.kt",
                    "package x\nclass Till\nfun f(a: Till) {}\n",
                    &[],
                ),
            ],
        );
    }

    #[test]
    fn a_scala_name_means_the_type_its_imports_and_its_packages_give_it() {
        let target = (
            "Till.scala",
            "package x.y\n\nclass Till\nobject Till { val Max = 1; def ring() = 1 }\n",
        );
        let all = "package a\nimport x.y.Till\n\nclass A(a: Till) extends Till {\n  def f(b: List[Till]): Till = ???\n  \
                   def g = Till.Max\n  def h(o: Any) = o match { case t: Till => 1 }\n  def i = new Till\n  \
                   def j[T <: Till] = 1\n}\nclass B extends C with Till\n@Till class D\n";
        assert_uses(
            target,
            &[
                (
                    "Uses.scala",
                    all,
                    &[
                        (4, "Till", Imports),
                        (5, "Till", Imports),
                        (6, "Till", Imports),
                        (7, "Till", Imports),
                        (8, "Till", Imports),
                        (9, "Till", Imports),
                        (11, "Till", Imports),
                        (12, "Till", Imports),
                    ],
                ),
                (
                    "Alias.scala",
                    "package a\nimport x.y.{Till => T}\nclass A(a: T)\n",
                    &[(3, "Till", Imports)],
                ),
                (
                    "Wildcard.scala",
                    "package a\nimport x.y._\nclass A(a: Till)\n",
                    &[(3, "Till", Imports)],
                ),
                (
                    "PackageImport.scala",
                    "package a\nimport x.y\nclass A(a: y.Till)\n",
                    &[(3, "Till", Imports)],
                ),
                (
                    "BothWrittenOut.scala",
                    "package a\nobject A {\n  def f = x.y.Till(1)\n  def g = z.Till(1)\n  \
                     def h = x.y.Till.ring()\n  def i = z.Till.ring()\n}\n",
                    &[
                        (3, "Till", Imports),
                        (5, "Till", Imports),
                        (5, "ring", Imports),
                    ],
                ),
                (
                    "Inner.scala",
                    "package x.y\npackage z\nclass A(a: Till)\n",
                    &[(3, "Till", SamePackage)],
                ),
                (
                    "InnerInOneClause.scala",
                    "package x.y.z\nclass A(a: Till)\n",
                    &[],
                ),
                (
                    "Relative.scala",
                    "package x\nclass A(a: y.Till)\n",
                    &[(2, "Till", SamePackage)],
                ),
                ("Nothing.scala", "package a\nclass A(a: Till)\n", &[]),
                (
                    "OtherImport.scala",
                    "package a\nimport z.Till\nimport x.y._\nclass A(a: Till)\n",
                    &[],
                ),
                (
                    "Own.scala",
                    "package a\nimport x.y._\ntrait Till\nclass A(a: Till)\n",
                    &[],
                ),
                (
                    "Parameter.scala",
                    "package a\nimport x.y._\nclass A[Till](a: Till)\n",
                    &[],
                ),
            ],
        );
    }

    #[test]
    fn a_csharp_name_means_the_type_its_usings_and_its_namespaces_give_it() {
        let target = (
            "Till.cs",
            "namespace X.Y;\n\npublic class Till {\n  public const int Max = 1;\n}\n",
        );
        let all = "using X.Y;\nnamespace A;\n\nclass A : Till {\n  Till F(Till a) => null;\n  \
                   int G() => Till.Max;\n  object H() => typeof(Till);\n  object I(List<Till> a) => null;\n  \
                   bool J(object o) => o is Till;\n  object K(object o) => o as Till;\n  \
                   object L(object o) => (Till)o;\n  void M() { try {} catch (Till e) {} }\n  \
                   [Till] void N() {}\n  Till[] O;\n  Till? P { get; set; }\n  object Q() => new Till();\n  \
                   string R() => nameof(Till);\n  void S<T>() where T : Till {}\n}\n";
        let lines: Vec<(u32, &str, Link)> = [4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 15, 16, 17, 18]
            .map(|line| (line, "Till", Imports))
            .to_vec();
        assert_uses(
            target,
            &[
                ("Uses.cs", all, &lines),
                (
                    "Alias.cs",
                    "using T = X.Y.Till;\nclass A { T F() => null; }\n",
                    &[(2, "Till", Imports)],
                ),
                (
                    "Same.cs",
                    "namespace X.Y { class A : Till {} }\n",
                    &[(1, "Till", SamePackage)],
                ),
                (
                    "Inner.cs",
                    "namespace X.Y.Z;\nclass A : Till {}\n",
                    &[(2, "Till", SamePackage)],
                ),
                (
                    "InnerBlock.cs",
                    "namespace X.Y {\n  namespace Z { class A : Till {} }\n}\n",
                    &[(2, "Till", SamePackage)],
                ),
                (
                    "Relative.cs",
                    "namespace X.Z;\nclass A : Y.Till {}\n",
                    &[(2, "Till", SamePackage)],
                ),
                (
                    "WrittenOut.cs",
                    "namespace A;\nclass A : X.Y.Till {}\nclass B : global::X.Y.Till {}\n",
                    &[(2, "Till", Imports), (3, "Till", Imports)],
                ),
                (
                    "MethodOfThatName.cs",
                    "using X.Y;\nclass A { void F(B b) { b.Till(); var m = Till.Max; } }\n",
                    &[(2, "Till", Imports)],
                ),
                ("Nothing.cs", "namespace A;\nclass A : Till {}\n", &[]),
                ("Outer.cs", "namespace X;\nclass A : Till {}\n", &[]),
                (
                    "AliasOfOther.cs",
                    "using X.Y;\nusing Till = Z.Bell;\nclass A : Till {}\n",
                    &[],
                ),
                (
                    "Own.cs",
                    "using X.Y;\nnamespace Own;\nclass Till {}\nclass A : Till {}\n",
                    &[],
                ),
                (
                    "Parameter.cs",
                    "using X.Y;\nnamespace A;\nclass A<Till> { Till F() => default; }\n",
                    &[],
                ),
            ],
        );
    }

    /// `global using` gives a namespace to every file of a project, and no
    /// file says which project it is of.
    #[test]
    fn a_csharp_global_using_leaves_a_name_nothing_ties_by_name() {
        let target = ("lib/Till.cs", "namespace X.Y;\npublic class Till {}\n");
        let uses = (
            "app/A.cs",
            "namespace A;\nclass A : Till {}\n",
            &[(2, "Till", ByName)][..],
        );
        let own = (
            "app/B.cs",
            "namespace A;\nclass Till {}\nclass B : Till {}\n",
            &[][..],
        );
        let global = ("app/GlobalUsings.cs", "global using X.Y;\n", &[][..]);
        assert_uses(target, &[uses, own, global]);
        let other = ("app/GlobalUsings.cs", "global using X.Z;\n", &[][..]);
        assert_uses(target, &[(uses.0, uses.1, &[]), other]);
    }

    /// A `partial` type is one type, whichever files its parts are in.
    #[test]
    fn a_csharp_partial_type_is_the_targets_in_its_other_file() {
        let target = ("Till.cs", "namespace X;\npartial class Till {}\n");
        assert_uses(
            target,
            &[
                (
                    "Till.Part.cs",
                    "namespace X;\npartial class Till { static Till One; }\n",
                    &[(2, "Till", SamePackage)],
                ),
                (
                    "other/Till.cs",
                    "namespace X;\nclass Till { static Till One; }\n",
                    &[],
                ),
            ],
        );
    }

    #[test]
    fn a_php_name_means_the_type_its_uses_and_its_namespace_give_it() {
        let target = (
            "Till.php",
            "<?php\nnamespace X\\Y;\n\nclass Till {\n  const MAX = 1;\n  static function open() {}\n}\n",
        );
        let all = "<?php\nnamespace A;\nuse X\\Y\\Till;\n\nclass A extends Till {\n  function f(Till $a) {}\n  \
                   function g(): ?Till {}\n  function h() { return Till::MAX; }\n  \
                   function i() { return Till::class; }\n  function j($o) { return $o instanceof Till; }\n  \
                   function k() { try {} catch (Till $e) {} }\n  function l() { return new Till; }\n  \
                   #[Till] function m() {}\n  function n() { return Till::$rate; }\n}\nclass B implements Till {}\n\
                   class C { use Till; }\n";
        let lines: Vec<(u32, &str, Link)> = [5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 16, 17]
            .map(|line| (line, "Till", Imports))
            .to_vec();
        assert_uses(
            target,
            &[
                ("Uses.php", all, &lines),
                (
                    "Alias.php",
                    "<?php\nnamespace A;\nuse X\\Y\\Till as T;\nfunction f(T $a) {}\n",
                    &[(4, "Till", Imports)],
                ),
                (
                    "AliasOfOther.php",
                    "<?php\nnamespace X\\Y;\nuse Z\\Bell as Till;\nfunction f(Till $a) {}\n",
                    &[],
                ),
                (
                    "NamespaceImport.php",
                    "<?php\nnamespace A;\nuse X\\Y;\nfunction f(Y\\Till $a) {}\n",
                    &[(4, "Till", Imports)],
                ),
                (
                    "Same.php",
                    "<?php\nnamespace X\\Y;\nfunction f(Till $a) {}\n",
                    &[(3, "Till", SamePackage)],
                ),
                (
                    "Relative.php",
                    "<?php\nnamespace X;\nfunction f(Y\\Till $a) {}\n",
                    &[(3, "Till", SamePackage)],
                ),
                (
                    "WrittenOut.php",
                    "<?php\nnamespace A;\nfunction f(\\X\\Y\\Till $a) {}\n",
                    &[(3, "Till", Imports)],
                ),
                (
                    "NotWrittenOut.php",
                    "<?php\nnamespace A;\nfunction f(X\\Y\\Till $a) {}\n",
                    &[],
                ),
                (
                    "Nothing.php",
                    "<?php\nnamespace A;\nfunction f(Till $a) { Till::open(); }\n",
                    &[],
                ),
                (
                    "Root.php",
                    "<?php\nnamespace X\\Y;\nfunction f(\\Till $a) {}\n",
                    &[],
                ),
                (
                    "OtherImport.php",
                    "<?php\nnamespace X\\Y;\nuse Z\\Till;\nfunction f(Till $a) {}\n",
                    &[],
                ),
            ],
        );
    }

    #[test]
    fn a_swift_name_is_the_types_by_its_name_alone() {
        let target = ("Till.swift", "struct Till {\n  static let max = 1\n}\n");
        let all = "class A: Till {}\nfunc f(a: Till) {}\nfunc g() -> [Till] { [] }\nlet h = Till.max\n\
                   func i(o: Any) -> Bool { o is Till }\nfunc j(o: Any) { let a = o as? Till }\n\
                   func k() { _ = Till.self }\nextension Till {}\nfunc l<T: Till>(a: T) {}\n\
                   func m() { _ = Till() }\n";
        let lines: Vec<(u32, &str, Link)> = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
            .map(|line| (line, "Till", ByName))
            .to_vec();
        assert_uses(
            target,
            &[
                ("Uses.swift", all, &lines),
                (
                    "Own.swift",
                    "enum Till {}\nfunc f(a: Till) { _ = Till.max }\n",
                    &[],
                ),
                ("Parameter.swift", "func f<Till>(a: Till) {}\n", &[]),
                (
                    "ParameterOfAnother.swift",
                    "class A<Till> {\n  var a: Till?\n}\nfunc f(a: Till) {}\n",
                    &[(4, "Till", ByName)],
                ),
                (
                    "Unread.swift",
                    "// Till\nlet a = \"Till\"\nfunc f() { b.Tills() }\n",
                    &[],
                ),
            ],
        );
    }

    #[test]
    fn an_elixir_name_means_the_module_its_aliases_give_it() {
        let target = (
            "till.ex",
            "defmodule X.Till do\n  defstruct [:a]\n  def open, do: 1\nend\n",
        );
        let all = "defmodule A do\n  alias X.Till\n  def f(%Till{}), do: 1\n  \
                   def g, do: Till\n  @spec h(Till.t()) :: 1\n  def h(_), do: 1\nend\n";
        assert_uses(
            target,
            &[
                (
                    "uses.ex",
                    all,
                    &[
                        (3, "X.Till", Imports),
                        (4, "X.Till", Imports),
                        (5, "X.Till", Imports),
                    ],
                ),
                (
                    "written_out.ex",
                    "defmodule B do\n  def f(%X.Till{}), do: 1\nend\n",
                    &[(2, "X.Till", Imports)],
                ),
                (
                    "alias_as.ex",
                    "defmodule C do\n  alias X.Till, as: T\n  def f(%T{}), do: 1\nend\n",
                    &[(3, "X.Till", Imports)],
                ),
                (
                    "alias_of_outer.ex",
                    "defmodule D do\n  alias X\n  def f(%X.Till{}), do: 1\nend\n",
                    &[(3, "X.Till", Imports)],
                ),
                (
                    "nothing.ex",
                    "defmodule E do\n  def f(%Till{}), do: 1\nend\n",
                    &[],
                ),
                (
                    "other.ex",
                    "defmodule F do\n  alias Z.Till\n  def f(%Till{}), do: Till.open()\nend\n",
                    &[],
                ),
                (
                    "submodule.ex",
                    "defmodule G do\n  def f(%X.Till.Other{}), do: 1\nend\n",
                    &[],
                ),
            ],
        );
    }

    #[test]
    fn a_ruby_constant_is_looked_up_through_the_modules_around_it() {
        let target = (
            "till.rb",
            "module X\n  class Till\n    MAX = 1\n    def open; end\n  end\nend\n",
        );
        let all = "module X\n  class A < Till\n    def f; Till::MAX; end\n    def g; Till; end\n    \
                   def h; rescue Till; end\n    include Till\n  end\nend\n";
        assert_uses(
            target,
            &[
                (
                    "uses.rb",
                    all,
                    &[
                        (2, "Till", ByName),
                        (3, "Till", ByName),
                        (4, "Till", ByName),
                        (5, "Till", ByName),
                    ],
                ),
                (
                    "written_out.rb",
                    "class A < X::Till; end\nclass B < ::X::Till; end\n",
                    &[(1, "Till", ByName), (2, "Till", ByName)],
                ),
                (
                    "required.rb",
                    "require_relative 'till'\nclass C < X::Till; end\n",
                    &[(2, "Till", Imports)],
                ),
                ("nothing.rb", "class D < Till; end\n", &[]),
                (
                    "one_name.rb",
                    "module X::Y\n  class E < Till; end\nend\n",
                    &[],
                ),
                ("other.rb", "class F < Z::Till; end\n", &[]),
                (
                    "reopened.rb",
                    "module X\n  class Till\n    def f; Till; end\n  end\nend\n",
                    &[(3, "Till", ByName)],
                ),
                (
                    "own.rb",
                    "module Z\n  class Till; end\n  class G < Till; end\nend\n",
                    &[],
                ),
            ],
        );
    }

    #[test]
    fn a_go_type_is_used_through_its_package_and_in_it() {
        let target = ("till/till.go", "package till\n\ntype Till struct{}\n");
        assert_uses(
            target,
            &[
                ("go.mod", "module m\n", &[]),
                (
                    "till/same.go",
                    "package till\n\nfunc f(a *Till) {}\n",
                    &[(3, "Till", SamePackage)],
                ),
                (
                    "a/a.go",
                    "package a\n\nimport \"m/till\"\n\nfunc f(a till.Till) {}\n",
                    &[(5, "Till", Imports)],
                ),
                (
                    "b/b.go",
                    "package b\n\nimport t \"m/till\"\n\ntype B struct{ t.Till }\n",
                    &[(5, "Till", Imports)],
                ),
                (
                    "c/c.go",
                    "package c\n\nimport \"m/other/till\"\n\nfunc f(a till.Till) {}\n",
                    &[],
                ),
                (
                    "dot/dot.go",
                    "package dot\n\nimport . \"m/till\"\n\nfunc f(a Till) {}\n",
                    &[(5, "Till", Imports)],
                ),
                ("d/d.go", "package till\n\nfunc f(a Till) {}\n", &[]),
                (
                    "e/e.go",
                    "package e\n\nimport \"m/till\"\n\nvar _ any = (*till.Till)(nil)\n",
                    &[(5, "Till", Imports)],
                ),
            ],
        );
    }

    /// A Go type often has the name its values get too.
    #[test]
    fn a_go_variable_with_the_name_of_a_type_hides_it_where_it_is_in_scope() {
        let target = (
            "till/till.go",
            "package till\n\ntype till struct{ next *till }\n",
        );
        let uses = [
            "func f() { g := (*till).run; till := 1; _ = till }",
            "func f() { { till := 1; _ = till }; g := (*till).run }",
            "func f(till till) { till.run() }",
            "func f() { for _, till := range xs { till.run() }; till.run(nil) }",
            "var _ any = (*till)(nil)",
        ];
        let others = [
            "func f() { till := g(); till.next = nil }",
            "func f() { var a, till = g(); a(*till) }",
            "func f() { var ( till = g() ); till.run() }",
            "func f() { const till = 1; till.run() }",
            "func f() { for _, till := range xs { till.run() } }",
            "func f() { for till := g(); till.ok; { h(till.next) } }",
            "func f() { if till, ok := g(); ok { till.run() } }",
            "func f() { switch till := x.(type) { case int: till.run() } }",
            "func f() { select { case till := <-c: till.run() } }",
            "func f() { till := g(); h(func() { till.run() }) }",
            "func f() (till int) { till.run(); return }",
        ];
        let text = |line: &&str| format!("package till\n\n{line}\n");
        let files = |lines: &[&str], stem: &str| -> Vec<(String, String)> {
            let files = lines.iter().enumerate();
            files
                .map(|(i, line)| (format!("till/{stem}{i}.go"), text(line)))
                .collect()
        };
        let (uses, others) = (files(&uses, "use"), files(&others, "other"));
        let expected: &[_] = &[(3, "till", SamePackage)];
        let uses = uses.iter().map(|(p, t)| (p.as_str(), t.as_str(), expected));
        let others = others
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str(), &[][..]));
        assert_uses(target, &uses.chain(others).collect::<Vec<_>>());
    }
}
