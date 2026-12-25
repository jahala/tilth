//! What a diff changed, as data: the files, the symbols in them and the lines
//! of each.

use std::path::{Path, PathBuf};

use tilth_core::{LineRange, OutlineKind};

use super::error::Unread;
use super::gaps::ViewLine;
use super::parse::{FileStatus, ModeChange};

/// What the old file, the new file or both have of one symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Versions<T> {
    Old(T),
    New(T),
    /// The old one, then the new one.
    Both(T, T),
}

impl<T: Copy> Versions<T> {
    pub(crate) fn before(self) -> Option<T> {
        match self {
            Self::Old(old) | Self::Both(old, _) => Some(old),
            Self::New(_) => None,
        }
    }

    pub(crate) fn after(self) -> Option<T> {
        match self {
            Self::New(new) | Self::Both(_, new) => Some(new),
            Self::Old(_) => None,
        }
    }

    pub(super) fn map<U>(self, f: impl Fn(T) -> U) -> Versions<U> {
        match self {
            Self::Old(old) => Versions::Old(f(old)),
            Self::New(new) => Versions::New(f(new)),
            Self::Both(old, new) => Versions::Both(f(old), f(new)),
        }
    }
}

#[derive(Debug)]
pub(crate) struct SymbolChange {
    pub name: String,
    /// As [`tilth_core::OutlineEntry::binds`].
    pub binds: Vec<String>,
    /// The enclosing types and modules, joined by `::`. Empty at top level.
    pub parent: String,
    pub kind: OutlineKind,
    pub change: ChangeType,
    pub match_confidence: MatchConfidence,
    /// Where the symbol was in the old file and is in the new one, which are
    /// two files for a move.
    pub spans: Versions<LineRange>,
    pub old_sig: Option<String>,
    pub new_sig: Option<String>,
    /// The patch lines inside this symbol and inside no smaller changed one,
    /// and what lies between them.
    pub lines: Vec<ViewLine>,
}

impl SymbolChange {
    /// `Type::method` for a member, the bare name at top level. Two methods
    /// of the same name in different types stay apart.
    pub fn qualified_name(&self) -> String {
        qualified(&self.parent, &self.name)
    }

    /// Whether `name` names this symbol: its qualified name, spelled with
    /// `::` or `.`, or its bare name.
    pub fn answers_to(&self, name: &str) -> bool {
        self.is_named(name) || self.is_at(&name.replace('.', "::"))
    }

    /// Whether `name` is its bare name, or one of several it binds.
    pub(super) fn is_named(&self, name: &str) -> bool {
        self.names().any(|own| own == name)
    }

    /// Whether `path` is its qualified name, by any name it binds.
    pub(super) fn is_at(&self, path: &str) -> bool {
        self.names().any(|own| qualified(&self.parent, own) == path)
    }

    pub fn is_changed(&self) -> bool {
        !matches!(self.change, ChangeType::Unchanged)
    }

    fn names(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.name).chain(&self.binds)
    }

    /// Whether [`Self::span`] is in the new file.
    pub fn is_in_new_file(&self) -> bool {
        self.spans.after().is_some() && !self.change.moved_away()
    }

    /// The span to show, in the file that shows the change: the new one, or
    /// the old one for a symbol that is gone from there.
    pub fn span(&self) -> LineRange {
        match self.spans {
            Versions::Both(old, _) if self.change.moved_away() => old,
            Versions::Old(shown) | Versions::New(shown) | Versions::Both(_, shown) => shown,
        }
    }
}

/// A symbol's name after its enclosing types and modules.
pub(super) fn qualified(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}::{name}")
    }
}

/// What an edit of a symbol reaches: its callers, or its body alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edit {
    Signature,
    Body,
}

#[derive(Debug, Clone)]
pub(crate) enum ChangeType {
    Added,
    Deleted,
    Edited(Edit),
    /// The symbol has another name, or is in another type or module.
    Renamed {
        old_name: String,
        /// Its enclosing types and modules then, as in [`SymbolChange`].
        old_parent: String,
        edit: Option<Edit>,
    },
    /// The symbol is in another file now. Both files show the change.
    Moved {
        other: OtherEnd,
        edit: Option<Edit>,
    },
    Unchanged,
}

/// The file at the other end of a move, from the one that shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OtherEnd {
    From(PathBuf),
    To(PathBuf),
}

impl ChangeType {
    /// What changed in a symbol that is on both sides, besides its name and
    /// its place.
    pub(crate) fn edit(&self) -> Option<Edit> {
        match self {
            Self::Edited(edit) => Some(*edit),
            Self::Renamed { edit, .. } | Self::Moved { edit, .. } => *edit,
            Self::Added | Self::Deleted | Self::Unchanged => None,
        }
    }

    /// Whether the file that shows this change lost the symbol to another.
    pub(crate) fn moved_away(&self) -> bool {
        matches!(
            self,
            Self::Moved {
                other: OtherEnd::To(_),
                ..
            }
        )
    }
}

/// How an old and a new symbol were found to be one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MatchConfidence {
    /// By their identity. A symbol nothing was found for has it too.
    Exact,
    /// By texts of the same structure.
    Structural,
    /// By texts that are alike.
    Fuzzy,
    /// Several symbols fit equally well, so none is paired.
    Ambiguous,
}

#[derive(Debug)]
pub(crate) struct FileOverlay {
    pub path: PathBuf,
    /// The old side's path, when it differs from `path`.
    pub old_path: Option<PathBuf>,
    pub status: FileStatus,
    pub mode: Option<ModeChange>,
    pub symbol_changes: Vec<SymbolChange>,
    /// Patch lines outside every changed symbol: all of them for a file
    /// with no outline. What lies between them stands there too.
    pub other_lines: Vec<ViewLine>,
    /// `None` for a binary file, and for an untracked one that was not read.
    pub lines: Option<LineCounts>,
    /// The merge conflicts in the new file, where that is the working tree's.
    pub conflicts: Vec<Conflict>,
    /// A lockfile or other generated file, summarized by its line counts.
    pub is_generated: bool,
    pub is_binary: bool,
    /// Why the file has no symbols when a side of it could not be read.
    pub read_error: Option<Unread>,
}

impl FileOverlay {
    /// The path the old side has the file at.
    pub(crate) fn path_before(&self) -> &Path {
        self.old_path.as_deref().unwrap_or(&self.path)
    }

    pub(crate) fn changed_symbols(&self) -> impl Iterator<Item = &SymbolChange> {
        self.symbol_changes.iter().filter(|c| c.is_changed())
    }
}

/// Added and removed lines in a file's patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineCounts {
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug)]
pub(crate) struct Conflict {
    pub line: u32,
    pub ours: String,
    pub theirs: String,
    pub enclosing_fn: Option<String>,
}
