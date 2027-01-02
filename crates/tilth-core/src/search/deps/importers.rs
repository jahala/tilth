//! The files that import a file, itself or through the files that pass on what
//! they take of it.

use std::collections::{HashMap, HashSet};
use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;

use super::ImportLine;
use super::bound::Names;
use crate::canonical;
use crate::error::TilthError;
use crate::imports::{Taken, resolves_imports};
use crate::lang::import_rules::{Binding, CommonJsExport, ImportRules, Members, Passes, Reference};
use crate::lang::table::spec;
use crate::lang::{detect_file_type, detect_file_type_with_content};
use crate::lines::LineRange;
use crate::manifests::Manifests;
use crate::parsed::Parsed;
use crate::search::callers::{Scan, split_scans};
use crate::search::scope::is_word_char;
use crate::search::walk::Walk;
use crate::source::{mentions, mentions_of};
use crate::types::FileType;

/// Where an import's binding holds.
#[derive(Clone)]
pub(super) enum BoundIn {
    /// Lexical scope (file, function, or `.then(...)` callback).
    Scope(Range<usize>),
    /// Direct member read on a loaded module expression (`(await import("m")).load()`).
    Inline(Range<usize>),
}

/// A binding an import gives, with where it holds.
pub(super) struct ScopedBinding {
    pub(super) binding: Binding,
    pub(super) bound_in: BoundIn,
}

/// A file found to import one of the files it was searched for.
pub(super) struct Importer {
    pub(super) path: PathBuf,
    /// The statements that name the file.
    pub(super) lines: Vec<ImportLine>,
    /// The text of those statements, which names what the file imports.
    pub(super) statements: String,
    /// What those statements take from it, with the scope where each holds.
    pub(super) bindings: Vec<ScopedBinding>,
    /// A Rust `mod name;` among them declares it.
    pub(super) declares: bool,
    /// The re-exporting file the import goes through, `None` for the target.
    pub(super) via: Option<PathBuf>,
    /// What the file passes on of what it imports to its own importers.
    passes_on: PassesOn,
}

/// What a file passes on of the target, to the files that import it.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum PassesOn {
    /// All the target exports, as all the file exports: the target itself, and
    /// a file with `module.exports = require("./target")`.
    Module,
    /// These, each by the name the file exports it under. None in a file that
    /// only uses the target.
    Names(Vec<Binding>),
}

impl Default for PassesOn {
    fn default() -> Self {
        Self::Names(Vec::new())
    }
}

impl PassesOn {
    /// Takes in what else the file passes on, and gives what of it is new.
    fn add(&mut self, other: Self) -> Self {
        let new = match (&mut *self, other) {
            (Self::Module, _) => return Self::default(),
            (Self::Names(known), Self::Names(mut names)) => {
                names.retain(|name| {
                    let is_new = !known.contains(name);
                    if is_new {
                        known.push(name.clone());
                    }
                    is_new
                });
                return Self::Names(names);
            }
            (Self::Names(_), Self::Module) => Self::Module,
        };
        *self = new.clone();
        new
    }

    /// What it is of the target, whose names are `names`, where it is of a file
    /// that `given` is passed on by.
    fn through(self, given: &Self, names: &[String]) -> Self {
        let Self::Names(own) = self else {
            return given.clone();
        };
        let of_target = |binding| given.of_target(binding, names, &|_, _| true);
        Self::Names(own.iter().flat_map(of_target).collect())
    }

    fn is_nothing(&self) -> bool {
        matches!(self, Self::Names(names) if names.is_empty())
    }

    /// The words one of which spells something of the target in a file that
    /// imports this one, where `names` are the target's.
    fn spelled<'a>(&'a self, names: &'a [String]) -> HashSet<&'a str> {
        let Self::Names(given) = self else {
            return HashSet::new();
        };
        let spelled = given.iter().flat_map(|given| match given {
            Binding::Source { name } | Binding::Member { name, .. } => {
                vec![name.split('.').next().unwrap_or(name)]
            }
            Binding::Glob => names.iter().map(String::as_str).collect(),
        });
        spelled.collect()
    }

    /// What `binding`, by which a file imports this one, is of the target,
    /// where `names` are the target's. `uses` says whether the file spells a
    /// name, after that of a module where one is given.
    fn of_target(
        &self,
        binding: &Binding,
        names: &[String],
        uses: &dyn Fn(Option<&str>, &str) -> bool,
    ) -> Vec<Binding> {
        let Self::Names(given) = self else {
            return vec![binding.clone()];
        };
        let whole = match binding {
            Binding::Source { name } => Some(name),
            Binding::Member { name, member } if member == DEFAULT => Some(name),
            _ => None,
        };
        let any_name = |module| names.iter().any(|name| uses(module, name));
        let of_one = |given: &Binding| {
            let Some(by) = given.name() else {
                return match binding {
                    Binding::Member { member, .. } if names.contains(member) => {
                        Some(binding.clone())
                    }
                    Binding::Glob => any_name(None).then_some(Binding::Glob),
                    _ => whole
                        .filter(|whole| any_name(Some(whole)))
                        .map(|whole| Binding::source(whole)),
                };
            };
            // `impl` of `mid.impl`: the target is in a module the file holds.
            let (first, inner) = by
                .split_once('.')
                .map_or((by, None), |(first, inner)| (first, Some(inner)));
            let renamed = |name: &str| match (given, inner) {
                (Binding::Member { member, .. }, _) => Some(Binding::member(name, member)),
                (_, None) => Some(Binding::source(name)),
                (_, Some(inner)) => {
                    uses(Some(name), inner).then(|| Binding::source(&format!("{name}.{inner}")))
                }
            };
            match binding {
                Binding::Glob => uses(None, by).then(|| given.clone()),
                Binding::Member { name, member } if member == first => renamed(name),
                Binding::Source { name } if by == DEFAULT => renamed(name),
                _ => whole.filter(|whole| uses(Some(whole), by)).map(|whole| {
                    // Files that pass one another on whole would make a path
                    // longer for ever, so it is of two names at most.
                    if matches!(given, Binding::Source { .. }) && inner.is_none() {
                        Binding::source(&format!("{whole}.{by}"))
                    } else {
                        Binding::source(whole)
                    }
                }),
            }
        };
        given.iter().filter_map(of_one).collect()
    }
}

/// What a file exports as a whole is a member of this name.
const DEFAULT: &str = "default";

/// Whether `text` spells `name` after `module`, or takes the module apart by
/// names: `const { till } = shop`.
fn is_reached_through(text: &str, module: &str, name: &str) -> bool {
    mentions_of(text, module).any(|at| {
        let after = text[at.end..].trim_start();
        let mut dots = ["?.", "::", "."].iter();
        if let Some(member) = dots.find_map(|dot| after.strip_prefix(dot)) {
            let rest = member.trim_start().strip_prefix(name);
            return rest.is_some_and(|rest| !rest.starts_with(is_word_char));
        }
        let before = text[..at.start].trim_end().strip_suffix('=');
        let names = before.and_then(|before| before.trim_end().strip_suffix('}'));
        let names = names.and_then(|names| Some(names.rsplit_once('{')?.1));
        names.is_some_and(|names| mentions(names.as_bytes(), name))
    })
}

/// `direct`, the files that import `target`, followed by every file that
/// imports what one of them passes on of it, as `search` finds them, and so on
/// up the chain. Each file once, with what all its imports of the target
/// and of the files that pass it on bind.
pub(super) fn with_reexport_importers(
    target: &Path,
    direct: Vec<Importer>,
    search: Search<'_>,
    skipped_large: &mut Vec<PathBuf>,
) -> Result<Vec<Importer>, TilthError> {
    let mut chain = Chain {
        places: HashMap::from([(target.to_path_buf(), None)]),
        importers: Vec::new(),
        next: Vec::new(),
    };
    chain.admit(direct);
    while !chain.next.is_empty() {
        let passing = std::mem::take(&mut chain.next);
        chain.admit(importers_of(&passing, search, skipped_large)?);
    }
    Ok(chain.importers)
}

/// The files that import the target, itself or through one another.
struct Chain {
    /// Where in `importers` each file is, by its canonical path. `None` for
    /// the target.
    places: HashMap<PathBuf, Option<usize>>,
    importers: Vec<Importer>,
    /// The files whose importers are looked up next, and what they pass on.
    next: Vec<(PathBuf, PassesOn)>,
}

impl Chain {
    /// Adds each of `found`. One already known gains what its newly found
    /// import binds, and what that passes on is followed in its turn.
    fn admit(&mut self, found: Vec<Importer>) {
        for mut importer in found {
            let path = canonical::path(&importer.path).unwrap_or_else(|_| importer.path.clone());
            let passes_on = std::mem::take(&mut importer.passes_on);
            let place = match self.places.get(&path) {
                Some(None) => continue,
                Some(&Some(place)) => {
                    self.importers[place].bindings.extend(importer.bindings);
                    place
                }
                None => {
                    self.places.insert(path.clone(), Some(self.importers.len()));
                    self.importers.push(importer);
                    self.importers.len() - 1
                }
            };
            let new = self.importers[place].passes_on.add(passes_on);
            if !new.is_nothing() {
                self.next.push((path, new));
            }
        }
    }
}

/// How an importer walk looks for importers.
#[derive(Clone, Copy)]
pub(super) struct Search<'a> {
    pub(super) walk: Walk<'a>,
    /// The project manifests every resolution of the call reads.
    pub(super) manifests: &'a Manifests,
    /// The names of the file whose importers are looked for.
    pub(super) names: &'a [String],
    /// The imports of the files read so far: a file is parsed once, however
    /// many files pass the target on.
    pub(super) known: &'a DashMap<PathBuf, Arc<FileImports>>,
    /// The targets are files that pass it on, and each importer records the
    /// one it imports as its `via`.
    pub(super) through: bool,
}

/// The files `search` walks that import what one of `targets` (canonical
/// paths) passes on, sorted by path. A file is parsed only when its text names
/// a target's module and can name what it passes on, so the walk parses few
/// files. Files over the size cap whose text holds a target's `module_name` as
/// a word are added to `skipped_large`.
pub(super) fn importers_of(
    targets: &[(PathBuf, PassesOn)],
    search: Search<'_>,
    skipped_large: &mut Vec<PathBuf>,
) -> Result<Vec<Importer>, TilthError> {
    let wanted = targets.iter();
    let wanted: Vec<Wanted> = wanted
        .map(|(path, passes_on)| Wanted::new(path, passes_on, search))
        .collect();
    let files = crate::search::walk::walker(search.walk)?
        .collect(|| |file: &Path| ControlFlow::Continue(imports_one_of(file, &wanted, search)));
    let (found, too_large) = split_scans(files);
    skipped_large.extend(too_large);
    Ok(found)
}

/// A file whose importers a walk looks for, and the words that pre-filter it.
struct Wanted<'a> {
    /// Its canonical path.
    path: &'a Path,
    passes_on: &'a PassesOn,
    module_name: Option<String>,
    module_stems: Vec<String>,
    /// The directory of the files in its module, and what one's import of it
    /// says in place of a stem.
    around: Option<(PathBuf, &'static [&'static str])>,
    /// What a file that takes something of it spells one of, but for a file
    /// that passes everything on. `None` where it need spell none.
    spelled: Option<HashSet<&'a str>>,
}

impl<'a> Wanted<'a> {
    fn new(path: &'a Path, passes_on: &'a PassesOn, search: Search<'a>) -> Self {
        let spelled = match passes_on {
            PassesOn::Module => None,
            PassesOn::Names(_) => Some(passes_on.spelled(search.names)),
        };
        let around = import_rules_of(path).and_then(|rules| rules.around.as_ref());
        Self {
            path,
            passes_on,
            module_name: module_name(path, search.manifests),
            module_stems: module_stems(path, search.manifests),
            around: around
                .and_then(|around| Some(((around.holds)(path, search.manifests)?, around.words))),
            // An importer gives a default a name of its own.
            spelled: spelled.filter(|spelled| !spelled.contains(DEFAULT)),
        }
    }

    /// Whether `file`, with the text `content`, can import it.
    fn can_be_taken_by(&self, file: &Path, content: &str, manifests: &Manifests) -> bool {
        let holds =
            |word: &str| memchr::memmem::find(content.as_bytes(), word.as_bytes()).is_some();
        let around = self.around.iter().filter(|(dir, _)| file.starts_with(dir));
        let mut words = around.flat_map(|(_, words)| words.iter());
        let is_named =
            self.module_stems.iter().any(|stem| holds(stem)) || words.any(|word| holds(word));
        is_named
            && self.spelled.as_ref().is_none_or(|spelled| {
                let mut spelled = spelled.iter();
                spelled.any(|name| mentions(content.as_bytes(), name))
                    || import_rules_of(file)
                        .and_then(|rules| rules.reexports.as_ref())
                        .is_some_and(|rules| (rules.may_pass_all)(file, content, manifests))
            })
    }
}

/// `file` as an `Importer` of one of the `wanted` targets, if its imports
/// name one.
fn imports_one_of(
    file: &Path,
    wanted: &[Wanted<'_>],
    search: Search<'_>,
) -> Option<Scan<Importer>> {
    let resolvable = matches!(
        detect_file_type(file),
        FileType::Code(lang) if resolves_imports(lang)
    );
    if !resolvable {
        return None;
    }
    let meta = std::fs::metadata(file).ok()?;
    if meta.len() > crate::source::MAX_FILE_SIZE {
        let modules = wanted.iter().filter_map(|w| w.module_name.as_deref());
        let modules: Vec<&str> = modules.collect();
        return crate::source::file_mentions(file, &modules).then_some(Scan::TooLarge);
    }
    importer_from(file, wanted, search).map(Scan::Read)
}

/// `file`, under the size cap, as an `Importer` of one of the `wanted`
/// targets.
fn importer_from(file: &Path, wanted: &[Wanted<'_>], search: Search<'_>) -> Option<Importer> {
    let content = crate::source::read_source(file).ok().flatten()?;
    let wanted = wanted.iter();
    let wanted: Vec<&Wanted> = wanted
        .filter(|wanted| wanted.can_be_taken_by(file, &content, search.manifests))
        .collect();
    if wanted.is_empty() {
        return None;
    }
    let known = search.known.get(file).map(|known| Arc::clone(&known));
    let read = known.or_else(|| {
        let read = Arc::new(FileImports::read(file, &content, search.manifests)?);
        search.known.insert(file.to_path_buf(), Arc::clone(&read));
        Some(read)
    })?;
    let text: Vec<&str> = content.lines().collect();
    let uses = |module: Option<&str>, name: &str| {
        module.map_or_else(
            || mentions(content.as_bytes(), name),
            |module| is_reached_through(&content, module, name),
        )
    };
    let mut importer = Importer {
        path: file.to_path_buf(),
        lines: Vec::new(),
        statements: String::new(),
        bindings: Vec::new(),
        declares: false,
        via: None,
        passes_on: PassesOn::default(),
    };
    let own_path = canonical::path(file).ok()?;
    for import in &read.imports {
        let named_by = |taken: &Taken| {
            let files = taken.files.iter();
            let mut files = files
                .filter(|file| {
                    wanted
                        .iter()
                        .any(|w| w.path.file_name() == file.file_name())
                })
                .map(|file| canonical::path(file).unwrap_or_else(|_| file.clone()))
                .filter(|file| *file != own_path);
            files.find_map(|file| wanted.iter().find(|wanted| wanted.path == file).copied())
        };
        let Some(from) = import.taken.iter().find_map(named_by) else {
            continue;
        };
        let taken = import.taken.iter();
        let bound = taken.filter(|taken| named_by(taken).is_some_and(|w| w.path == from.path));
        let bound: Vec<&Binding> = bound.flat_map(|taken| &taken.bindings).collect();
        let of_target = |binding| from.passes_on.of_target(binding, search.names, &uses);
        let bindings: Vec<Binding> = bound.iter().copied().flat_map(of_target).collect();
        let exports = read.exports_of(import, &bound);
        let mut passes_on = exports.through(from.passes_on, search.names);
        if read.passes_imports && import.is_of_file {
            let given = bound.iter().copied();
            let given = given.filter(|binding| import.gives(binding));
            passes_on.add(PassesOn::Names(given.flat_map(of_target).collect()));
        }
        let statement = import.lines.of(&text).join("\n");
        // `require("./target").till()` binds nothing.
        let is_named = || {
            let mut spelled = from.passes_on.spelled(search.names).into_iter();
            bound.is_empty() && spelled.any(|name| mentions(statement.as_bytes(), name))
        };
        let takes_any = *from.passes_on == PassesOn::Module || !bindings.is_empty();
        if !takes_any && passes_on.is_nothing() && !is_named() {
            continue;
        }
        importer.lines.push(ImportLine {
            line: import.lines.first(),
            in_test: import.in_test,
        });
        if search.through {
            importer.via.get_or_insert_with(|| from.path.to_path_buf());
        }
        importer.passes_on.add(passes_on);
        importer.statements.push_str(&statement);
        importer.statements.push('\n');
        importer
            .bindings
            .extend(bindings.into_iter().map(|binding| ScopedBinding {
                binding,
                bound_in: import.bound_in.clone(),
            }));
        importer.declares |= import.declares;
    }
    if importer.lines.is_empty() {
        return None;
    }
    importer.lines.sort_unstable();
    importer.lines.dedup();
    Some(importer)
}

/// What the imports of a file take, whatever is looked for in them.
pub(super) struct FileImports {
    imports: Vec<FileImport>,
    /// It passes on every name its imports bind.
    passes_imports: bool,
    /// What it exports by statements that name no module.
    exported: Vec<Binding>,
}

/// A module an import of a file names.
struct FileImport {
    lines: LineRange,
    /// The names it gives the file.
    names: Vec<String>,
    taken: Vec<Taken>,
    passes: Passes,
    /// The names it binds are the file's.
    is_of_file: bool,
    /// It sits in test code inside the file.
    in_test: bool,
    /// It is a Rust `mod name;`.
    declares: bool,
    /// Where the names it binds hold.
    bound_in: BoundIn,
}

impl FileImports {
    /// Those of `file`, whose text is `content`.
    fn read(file: &Path, content: &str, manifests: &Manifests) -> Option<Self> {
        let FileType::Code(lang) = detect_file_type_with_content(file, content) else {
            return None;
        };
        let parsed = Parsed::new(content.to_owned(), lang)?;
        let reexports = spec(lang).imports.reexports.as_ref();
        let exported = reexports.map(|rules| (rules.exported)(parsed.root(), content));
        let statements = Names::new(&parsed).into_imports().into_iter();
        let imports = statements.flat_map(|statement| {
            let (is_of_file, in_test, scope) =
                (statement.is_of_file(), statement.in_test, statement.scope);
            statement.names.into_iter().map(move |reference| {
                let inline = reference.binding_scope().is_some_and(|s| s.inline);
                let bound_in = if inline {
                    BoundIn::Inline(scope.clone())
                } else {
                    BoundIn::Scope(scope.clone())
                };
                FileImport {
                    lines: reference.lines(),
                    names: reference.bound().map(str::to_owned).collect(),
                    taken: reference.takes(file, lang, manifests),
                    is_of_file,
                    in_test,
                    declares: matches!(reference, Reference::Mod(_)),
                    passes: reference.into_passes(),
                    bound_in,
                }
            })
        });
        Some(Self {
            imports: imports.collect(),
            passes_imports: reexports.is_some_and(|rules| (rules.passes_imports)(file, manifests)),
            exported: exported.unwrap_or_default(),
        })
    }

    /// What `import`, one of these, passes on of its module by a statement that
    /// says so, where it has `bound` these names of it.
    fn exports_of(&self, import: &FileImport, bound: &[&Binding]) -> PassesOn {
        let mut passed = match &import.passes {
            Passes::CommonJs(CommonJsExport::Module) => return PassesOn::Module,
            Passes::Names(names) => names.clone(),
            // Which name of the exports it is, is not read.
            Passes::CommonJs(_) => vec![Binding::Glob],
            Passes::Bound | Passes::Nothing => Vec::new(),
        };
        let bound = bound.iter().copied();
        // An inline module passes on too: `pub mod shop { pub use crate::Till; }`.
        if matches!(import.passes, Passes::Bound) {
            passed.extend(bound.clone().filter(|one| import.gives(one)).cloned());
        }
        if import.is_of_file {
            let exported = self.exported.iter();
            passed.extend(exported.flat_map(|one| bound.clone().filter_map(|b| given_as(one, b))));
        }
        PassesOn::Names(passed)
    }
}

impl FileImport {
    /// Whether `binding` is by a name the import gives the file, not by the
    /// path to it as code can write it out: Rust's `use a::b` gives `b` and
    /// not `a`.
    fn gives(&self, binding: &Binding) -> bool {
        let is_given = |name: &str| self.names.iter().any(|given| given == name);
        binding.name().is_none_or(is_given)
    }
}

/// What `exported`, a name of a file with the `member` it is there, passes on
/// where that member is the name `bound` binds.
fn given_as(exported: &Binding, bound: &Binding) -> Option<Binding> {
    let Binding::Member {
        name,
        member: local,
    } = exported
    else {
        return None;
    };
    match bound {
        Binding::Member { name: by, member } if by == local => Some(Binding::member(name, member)),
        Binding::Source { name: by } if by == local => Some(Binding::source(name)),
        _ => None,
    }
}

/// The words an import of `path` contains one of: its module's name, and
/// what an import that names the file itself spells of it. That is its name
/// up to the first dot, as TypeScript names `types.d.ts` by `./types.js`. A
/// file of a language whose imports name packages is named by the others,
/// which spell all of it.
fn module_stems(path: &Path, manifests: &Manifests) -> Vec<String> {
    let names_packages = import_rules_of(path)
        .and_then(|rules| rules.package.as_ref())
        .is_some_and(|package| matches!(package.members, Members::Directory { .. }));
    let spelled = if names_packages {
        path.file_name()
    } else {
        path.file_prefix()
    };
    let mut stems: Vec<String> = module_name(path, manifests)
        .into_iter()
        .chain(spelled.and_then(|s| s.to_str()).map(str::to_string))
        .collect();
    stems.dedup();
    stems
}

/// The name an import gives `path`'s module (`ImportRules::module_name`), and
/// the whole name of a file in no language.
fn module_name(path: &Path, manifests: &Manifests) -> Option<String> {
    match import_rules_of(path) {
        Some(rules) => (rules.module_name)(path, manifests),
        None => path.file_name()?.to_str().map(str::to_string),
    }
}

/// The import rules of the language `path` names.
fn import_rules_of(path: &Path) -> Option<&'static ImportRules> {
    match detect_file_type(path) {
        FileType::Code(lang) => Some(&spec(lang).imports),
        _ => None,
    }
}
