//! What a file reaches by a package and a name, in a language whose imports
//! name no file: the files of the project that define it. Each is read for
//! what the file takes of it, as [`super::dependents`] reads the files that
//! use a target, so that the two answers agree.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use super::names::{Exports, Meaning, Parts, Reading, hides, parts, shares_names, source_of};
use super::taken::Defined;
use super::{Link, WalkConfig};
use crate::canonical;
use crate::error::TilthError;
use crate::imports::references;
use crate::lang::detect_file_type;
use crate::lang::import_rules::{Import, Reference};
use crate::lang::table::spec;
use crate::parsed::Parsed;
use crate::search::callee_query::each_callee;
use crate::search::callers::{CallerMatch, call_sites};
use crate::search::scope::is_word_char;
use crate::search::walk::{Walk, walker};
use crate::source::{MAX_FILE_SIZE, mentions, mentions_of, read_source};
use crate::types::FileType;

/// What a file reaches by package and name.
#[derive(Default)]
pub(super) struct Reached {
    /// The names it takes of each file, by the file's path.
    pub(super) files: BTreeMap<PathBuf, BTreeSet<String>>,
    /// What those of its imports name that lead to something of the project,
    /// as it spells them.
    pub(super) led: HashSet<String>,
}

/// What the file at `path` reaches of the project around it: the repository,
/// or `scope` where that is wider or there is none. Nothing in a language
/// whose files do not say what they are in.
pub(super) fn reached(
    path: &Path,
    parsed: &Parsed,
    scope: &Path,
    config: WalkConfig,
) -> Result<Reached, TilthError> {
    if spec(parsed.lang()).imports.opens.is_empty() {
        return Ok(Reached::default());
    }
    let repository = path.ancestors().find(|dir| dir.join(".git").exists());
    let root = repository.filter(|root| scope.starts_with(root));
    let references = references(parsed);
    let reader = Reader::new(path, parsed, &references);
    let found = walker(Walk::new(root.unwrap_or(scope), config))?
        .collect(|| |file: &Path| ControlFlow::Continue(reader.read(file)));
    let found: Vec<(PathBuf, Found)> = found
        .into_iter()
        .filter_map(|(file, found)| Some((canonical::path(file.path()).ok()?, found)))
        .collect();

    let mut holding: HashMap<&str, HashSet<&Parts>> = HashMap::new();
    for (package, word) in found.iter().flat_map(|(_, found)| &found.types) {
        holding.entry(word).or_default().insert(package);
    }
    let is_nearer = |word: &str, packages: &[Parts]| {
        let holding = holding.get(word);
        holding.is_some_and(|holding| packages.iter().any(|package| holding.contains(package)))
    };
    let own = Exports::of(path, parsed);
    let is_own = |source: &Parts| {
        let named = own.as_ref().map(|own| own.named_by(source, parsed.lang()));
        named.is_some_and(|named| !named.is_empty())
    };
    let mut reached = Reached {
        led: reader.led_by(is_own).into_iter().collect(),
        ..Reached::default()
    };
    for (file, found) in &found {
        reached.led.extend(found.led.iter().cloned());
        let Some(names) = found.names(is_nearer) else {
            continue;
        };
        reached.files.entry(file.clone()).or_default().extend(names);
    }
    Ok(reached)
}

/// The file whose names are looked for, and what it says of them.
struct Reader<'a> {
    path: &'a Path,
    parsed: &'a Parsed,
    /// What its imports name, in parts.
    imports: Vec<(&'a Import, Parts)>,
    /// Every word in it. The last name of each package it reaches is one.
    words: HashSet<&'a str>,
    /// Its calls.
    sites: Vec<(String, CallerMatch)>,
    /// What it defines itself.
    own: Defined,
}

/// What one file of the project holds of the names looked for.
#[derive(Default)]
struct Found {
    led: Vec<String>,
    /// The names that an import spells. `None` where none names it.
    imported: Option<Vec<String>>,
    /// The names its packages give, each with what it means.
    tied: Vec<(String, Meaning)>,
    reading: Reading,
    /// The types it defines, each with its package.
    types: Vec<(Parts, String)>,
}

impl Found {
    /// The names taken of the file, if any or an import of it. `is_nearer`
    /// says whether one of some packages has a type of a name.
    fn names(&self, is_nearer: impl Fn(&str, &[Parts]) -> bool) -> Option<BTreeSet<String>> {
        let is_taken = |meaning: &Meaning| match meaning {
            Meaning::Target(link) => *link != Link::ByName,
            Meaning::UnlessNearer(_, place) => {
                let nearer = &self.reading.nearer[*place];
                !is_nearer(&nearer.word, &nearer.packages)
            }
            _ => false,
        };
        let tied = self.tied.iter().filter(|(_, meaning)| is_taken(meaning));
        let imported = self.imported.iter().flatten();
        let names: BTreeSet<String> = tied
            .map(|(name, _)| name)
            .chain(imported)
            .cloned()
            .collect();
        (self.imported.is_some() || !names.is_empty()).then_some(names)
    }
}

impl<'a> Reader<'a> {
    fn new(path: &'a Path, parsed: &'a Parsed, references: &'a [Reference]) -> Self {
        let rules = &spec(parsed.lang()).imports;
        let imports = references.iter().filter_map(Reference::import);
        let mut called = HashSet::new();
        each_callee(parsed, None, |_, name| {
            called.insert(name.to_owned());
        });
        Self {
            path,
            parsed,
            imports: imports
                .filter_map(|import| Some((import, source_of(import, rules)?)))
                .collect(),
            words: parsed.text().split(|c| !is_word_char(c)).collect(),
            sites: call_sites(path, &called, parsed),
            own: Defined::of([parsed]),
        }
    }

    /// What `file` holds of the names looked for. `None` for one that no name
    /// can lead to.
    fn read(&self, file: &Path) -> Option<Found> {
        let FileType::Code(lang) = detect_file_type(file) else {
            return None;
        };
        if file == self.path || !shares_names(self.parsed.lang(), lang) {
            return None;
        }
        let text = read_source(file).ok().flatten()?;
        let opened = opened(&text, spec(lang).imports.opens);
        let is_small = text.len() as u64 <= MAX_FILE_SIZE;
        let is_opened = |source: &Parts| {
            // One too large to parse may define what it mentions.
            let may_define = |name: &Parts| {
                let (last, package) = source.split_last().unzip();
                !is_small
                    && package == Some(name.as_slice())
                    && last.is_some_and(|last| mentions(text.as_bytes(), last))
            };
            let mut opened = opened.iter();
            opened.any(|name| name.starts_with(source) || may_define(name))
        };
        let mut found = Found {
            led: self.led_by(is_opened),
            ..Found::default()
        };
        let is_named = opened
            .iter()
            .filter_map(|name| name.last())
            .any(|last| self.words.contains(last.as_str()));
        // A name of one part is of no package, and a file of none says so by
        // no word.
        let bare = self.imports.iter().filter(|(_, source)| source.len() == 1);
        let holds_bare = || {
            let mut bare = bare.clone();
            bare.any(|(_, source)| mentions(text.as_bytes(), &source[0]))
        };
        if is_small
            && (is_named || holds_bare())
            && let Some(parsed) = Parsed::new(text, lang)
        {
            self.read_names(file, &parsed, &mut found);
        }
        let is_any = !found.led.is_empty() || !found.types.is_empty() || !found.tied.is_empty();
        is_any.then_some(found)
    }

    /// The imports that `leads` holds for, as the file spells them.
    fn led_by(&self, leads: impl Fn(&Parts) -> bool) -> Vec<String> {
        let led = self.imports.iter().filter(|(_, source)| leads(source));
        led.map(|(import, _)| import.source.clone()).collect()
    }

    /// Adds what `parsed`, the text of `file`, defines of the names looked for.
    fn read_names(&self, file: &Path, parsed: &Parsed, found: &mut Found) {
        let Some(exports) = Exports::of(file, parsed) else {
            return;
        };
        found.types = exports.types_in_packages().collect();
        found
            .led
            .extend(self.led_by(|source| exports.is_within(source)));
        let lang = self.parsed.lang();
        for (import, source) in &self.imports {
            let named = exports.named_by(source, lang);
            if named.is_empty() {
                continue;
            }
            found.led.push(import.source.clone());
            if !hides(import, &spec(lang).imports) {
                let imported = found.imported.get_or_insert_default();
                imported.extend(named);
            }
        }

        let defined = Defined::of([parsed]);
        let sites = self.sites.iter().map(|(name, site)| (name.as_str(), site));
        let sites: Vec<_> = sites.filter(|(name, _)| defined.has(name)).collect();
        let Some(mut reading) = exports.read(self.path, self.parsed, &sites, &[]) else {
            return;
        };
        for ((name, site), meaning) in sites.iter().zip(&reading.calls) {
            let is_bare = site.qualifier.is_none() && site.head.as_deref() == Some(*name);
            let is_of_package = *meaning == Meaning::Unsaid
                && is_bare
                && reading.same_package
                && exports.has_function(name)
                && !self.own.has(name);
            let meaning = if is_of_package {
                Meaning::Target(Link::SamePackage)
            } else {
                *meaning
            };
            found.tied.push(((*name).to_owned(), meaning));
        }
        let members = std::mem::take(&mut reading.members).into_iter();
        let members = members.filter(|(name, _)| defined.has(name));
        let uses = reading.uses.iter();
        let uses = uses.map(|(call, meaning)| (call.name.clone(), *meaning));
        found.tied.extend(members.chain(uses));
        found.reading = reading;
    }
}

/// The packages and modules that `text` opens by one of `words`, each as it is
/// spelled there. A comment can hold such a word too.
fn opened(text: &str, words: &[&str]) -> Vec<Parts> {
    let places = words.iter().flat_map(|word| mentions_of(text, word));
    let names = places.map(|at| {
        let name = text[at.end..].trim_start_matches([' ', '\t']);
        let is_name = |c: char| is_word_char(c) || matches!(c, '.' | '\\');
        let end = name.find(|c| !is_name(c)).unwrap_or(name.len());
        parts(&name[..end])
    });
    names.filter(|name| !name.is_empty()).collect()
}

#[cfg(test)]
mod tests;
