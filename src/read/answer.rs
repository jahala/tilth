//! What a read answers, as data: what `answer` found, which `print` writes
//! without reading anything.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::outline::FileOutline;
use crate::error::Error;
use crate::types::ViewMode;
use tilth_core::{FileType, LineRange, Unit};

/// What a read found, before it is printed, with the budget it is cut to.
pub(crate) enum Answer<'r> {
    One {
        file: FileAnswer,
        /// The local imports the "Related:" hint names, in import order;
        /// none where the read asks for no hint, or the budget leaves it no
        /// room.
        units: Vec<Unit>,
        related: &'r Related,
        budget: Option<u64>,
    },
    Batch {
        batch: Batch,
        budget: Option<u64>,
    },
}

/// What a batch read found, file by file, in the order asked.
pub(crate) struct Batch {
    pub(super) files: Vec<Result<FileAnswer, (PathBuf, Error)>>,
    /// How many files were asked for: more than `files` holds when the
    /// deadline stopped the batch.
    pub(super) asked: usize,
}

/// What a read found in one file, before it is printed.
pub(crate) struct FileAnswer {
    pub(super) head: Head,
    pub(super) body: Body,
}

impl FileAnswer {
    pub(super) fn decoded(mut self, lossy: bool) -> Self {
        self.head.lossy = lossy;
        self
    }
}

/// What a header says of the file.
pub(super) struct Head {
    pub path: PathBuf,
    /// The file's length.
    pub bytes: u64,
    pub lines: u32,
    pub lossy: bool,
}

/// What a read holds of one file, so it can print without reading it again.
pub(super) enum Body {
    /// A directory: a line per entry.
    Listing(Vec<String>),
    /// An empty file, or a pipe, socket or device.
    Empty,
    Binary {
        mime: &'static str,
    },
    /// A generated or minified file, shown by its header in this mode.
    Bare(ViewMode),
    /// The line ranges asked for, in the order given, each line under its
    /// number, or its hash anchor where `anchors` is set.
    Ranges {
        blocks: Vec<Block>,
        anchors: bool,
    },
    /// A full read within its cap: the file's lines at any budget.
    Whole(Whole),
    /// A full read over its cap: the outline, under a banner.
    OverCap {
        cap: u64,
        outline: FileOutline,
    },
    /// A file small enough to show whole where it fits. Where it does not,
    /// a smart view shows its outline (see [`FileAnswer::add_outline`]), and
    /// without one the start of it.
    Small {
        whole: Whole,
        outline: Option<Outlined>,
    },
    /// A file large enough to outline. `whole` is held where the file was
    /// read whole, for when the outline saves too little.
    Large {
        outline: Outlined,
        whole: Option<Whole>,
    },
    /// A code file with nothing for the view it was to show in: whole where
    /// it fits, else the start of it.
    Unoutlined(Whole),
    /// A code file's text and what it declares, for the signature view.
    Signature {
        text: String,
        outline: Arc<tilth_core::Outline>,
    },
    /// A code file's text without its byte-order mark, and the lines the
    /// stripped view leaves out.
    Stripped {
        text: String,
        skip: HashSet<u32>,
    },
}

/// One resolved range and its lines.
pub(super) struct Block {
    /// None of them past the end of the file.
    pub lines: LineRange,
    pub text: String,
}

/// A file's text as the full view prints it.
pub(super) struct Whole {
    pub text: String,
    /// Prefix each line with its hash anchor.
    pub anchors: bool,
}

/// An outline and the header mode it shows under: keys for structured
/// data.
pub(super) struct Outlined {
    pub outline: FileOutline,
    pub mode: ViewMode,
}

impl Outlined {
    pub(super) fn of(file_type: FileType, outline: FileOutline) -> Self {
        let mode = match file_type {
            FileType::StructuredData => ViewMode::Keys,
            _ => ViewMode::Outline,
        };
        Self { outline, mode }
    }
}

/// How the "Related:" hint names the files a file imports, if the read asks
/// for one.
#[derive(PartialEq, Eq)]
pub(crate) enum Related {
    Off,
    /// By the path they were found at.
    AsRead,
    RelativeTo(PathBuf),
}

/// The answer `body` of `path`.
pub(super) fn answered(path: &Path, bytes: u64, lines: u32, body: Body) -> FileAnswer {
    let head = Head {
        path: path.to_path_buf(),
        bytes,
        lines,
        lossy: false,
    };
    FileAnswer { head, body }
}

/// The answer of an empty file, and of a pipe, socket or device.
pub(super) fn empty(path: &Path) -> FileAnswer {
    answered(path, 0, 0, Body::Empty)
}
