//! `tilth_write`: reads the call into a [`write::Request`] and hands it on.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::args::{Args, refusal};
use super::definitions::{EDIT_TAKES, FILE_TAKES};
use crate::anchor::Anchor;
use crate::fit::DEFAULT_BUDGET;
use crate::scope::{ScopeError, ServerRoot, default_dir};
use crate::timeout::TimeLimit;
use crate::write::edit::Edit;
use crate::write::place::Boundary;
use crate::write::print::print;
use crate::write::{self, Call, Entry, Op, Refused};
use tilth_core::program::shown;
use tilth_core::{BloomFilterCache, WalkConfig};

/// The most files one call writes.
pub(super) const MAX_FILES: usize = 20;

/// The arguments of a `tilth_write` call. Each entry of `files` is read
/// after them, so a bad entry fails its own file alone.
pub(super) struct Request<'a> {
    files: &'a [Value],
    diff: bool,
    root: Option<&'a Path>,
    scope: Option<&'a Path>,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            files: args
                .objects("files")?
                .ok_or("missing required parameter: files (array of {path, mode, ...})")?,
            diff: args.boolean("diff")?.unwrap_or(false),
            root: args.root()?,
            scope: args.string("scope")?.map(Path::new),
        })
    }

    /// The writes the call asks for, or why it is refused whole.
    fn read(&self, server_root: Option<&ServerRoot>) -> Result<write::Request, String> {
        let count = self.files.len();
        if count > MAX_FILES {
            return Err(format!(
                "batch write limited to {MAX_FILES} files (got {count})"
            ));
        }
        let server_dir = server_root.map(ServerRoot::dir);
        let base = self.root.map_or_else(|| default_dir(server_root), Ok);
        let boundary = Boundary::of(self.scope, self.root.or(server_dir));
        let is_named = self.scope.or(self.root).is_some();
        let named = boundary.dir().filter(|_| is_named);
        let callers_in = named
            .map_or_else(|| base.clone(), Ok)
            .map(Path::to_path_buf);
        Ok(write::Request {
            entries: (0..)
                .zip(self.files)
                .map(|(i, file)| read_entry(i, file, &base))
                .collect(),
            call: Call {
                boundary,
                callers_in,
                server_root: server_dir
                    .filter(|_| self.root.is_none())
                    .map(Path::to_path_buf),
                diff: self.diff,
            },
        })
    }
}

pub(in crate::mcp) fn tool_write(
    args: &Value,
    bloom: &Arc<BloomFilterCache>,
    walk: WalkConfig,
    server_root: Option<&ServerRoot>,
    limit: &TimeLimit,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?.read(server_root)?;
    let report = write::write(request, bloom, walk, limit);
    let text = print(&report, DEFAULT_BUDGET);
    if report.is_error() {
        Err(text)
    } else {
        Ok(text)
    }
}

/// The entry `files[index]`. Of two things wrong with it, the first in this
/// order is the one reported: an argument it does not take, no path, a path
/// with nothing to anchor it, a path outside the call's boundary or a file
/// another entry names (both checked when its turn to be written comes), its
/// mode, an argument of another mode, its content or edits.
fn read_entry(
    index: usize,
    file: &Value,
    base: &Result<&Path, ScopeError>,
) -> Result<Entry, Refused> {
    let unnamed = || format!("files[{index}]");
    let args = Args::new(file).map_err(|reason| Refused {
        label: unnamed(),
        reason,
    })?;
    let given = required(args.string("path"), "path");
    let label = given
        .as_ref()
        .map_or_else(|_| unnamed(), |given| shown::path(given).to_string());
    let (path, given) = FILE_TAKES
        .refuse_unknown(file)
        .and(given)
        .and_then(|given| Ok((resolve_write_path(given, base)?, given)))
        .map_err(|reason| Refused { label, reason })?;
    Ok(Entry {
        path,
        given: given.to_owned(),
        op: read_op(&args),
    })
}

/// What a reader found for `name`, which cannot be left out.
fn required<T>(read: Result<Option<T>, String>, name: &str) -> Result<T, String> {
    read?.ok_or_else(|| format!("missing '{name}'"))
}

/// Resolve a write path: a relative `path_str` is anchored under `base` (the
/// call's `root`, else the server's [`default_dir`]); absolute paths are used
/// as-is.
fn resolve_write_path(path_str: &str, base: &Result<&Path, ScopeError>) -> Result<PathBuf, String> {
    let p = PathBuf::from(path_str);
    if p.is_absolute() {
        return Ok(p);
    }
    match base {
        Ok(base) => Ok(base.join(p)),
        Err(e) => Err(e.to_string()),
    }
}

/// What `entry` does to its file.
fn read_op(entry: &Args) -> Result<Op, String> {
    let mode = entry.one_of("mode", &MODES)?.unwrap_or(Mode::Hash);
    refuse_other_modes(entry, mode)?;
    let content = || required(entry.text("content"), "content").map(str::to_owned);
    Ok(match mode {
        Mode::Hash => Op::Hash(read_edits(entry)),
        Mode::Overwrite => Op::Overwrite {
            content: content()?,
            replace: entry.boolean("overwrite")?.unwrap_or(false),
        },
        Mode::Append => Op::Append {
            content: content()?,
        },
    })
}

/// How a `files` entry writes its file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Hash,
    Overwrite,
    Append,
}

impl Mode {
    /// Its name in full, which messages use.
    const fn name(self) -> &'static str {
        match self {
            Self::Hash => "hash",
            Self::Overwrite => "overwrite",
            Self::Append => "append",
        }
    }
}

/// What `mode` accepts.
const MODES: [(&str, Mode); 6] = [
    (Mode::Hash.name(), Mode::Hash),
    ("h", Mode::Hash),
    (Mode::Overwrite.name(), Mode::Overwrite),
    ("w", Mode::Overwrite),
    (Mode::Append.name(), Mode::Append),
    ("a", Mode::Append),
];

/// The arguments of an entry that not every mode reads: each with the modes
/// that do, and its default, `null` for none.
const MODE_ARGUMENTS: [(&str, &[Mode], Value); 3] = [
    ("edits", &[Mode::Hash], Value::Null),
    ("content", &[Mode::Overwrite, Mode::Append], Value::Null),
    ("overwrite", &[Mode::Overwrite], Value::Bool(false)),
];

/// Refuse an entry of `mode` that sets an argument only another mode reads:
/// the caller meant one of the two, and the wrong one can destroy work.
fn refuse_other_modes(entry: &Args, mode: Mode) -> Result<(), String> {
    let refusals: Vec<String> = MODE_ARGUMENTS
        .iter()
        .filter(|(name, modes, default)| !modes.contains(&mode) && entry.sets(name, default))
        .map(|(name, modes, _)| {
            let modes: Vec<&str> = modes.iter().map(|mode| mode.name()).collect();
            format!(
                "\"{name}\" is an argument of mode {}; this entry's mode is {}",
                modes.join(" or "),
                mode.name()
            )
        })
        .collect();
    if refusals.is_empty() {
        Ok(())
    } else {
        Err(refusals.join("\n"))
    }
}

/// The `edits` of a hash-mode entry. One that cannot be read fails them
/// all, so a file is never edited in part.
fn read_edits(entry: &Args) -> Result<Vec<Edit>, String> {
    entry
        .objects("edits")?
        .ok_or("missing 'edits': mode hash needs at least one")?
        .iter()
        .enumerate()
        .map(|(i, edit)| read_edit(edit).map_err(|reason| format!("edit[{i}]: {reason}")))
        .collect()
}

/// One entry of `edits`.
fn read_edit(edit: &Value) -> Result<Edit, String> {
    EDIT_TAKES.refuse_unknown(edit)?;
    let edit = Args::new(edit)?;
    let start = required(read_anchor(&edit, "start"), "start")?;
    let end = read_anchor(&edit, "end")?.unwrap_or(start);
    Ok(Edit {
        start,
        end,
        content: required(edit.text("content"), "content")?.to_owned(),
    })
}

/// The anchor `name` of an edit.
fn read_anchor(edit: &Args, name: &'static str) -> Result<Option<Anchor>, String> {
    let accepts = "an anchor from tilth_read, such as 42:a3f";
    edit.string(name)?
        .map(|sent| Anchor::parse(sent).ok_or_else(|| refusal(name, accepts, &Value::from(sent))))
        .transpose()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: tests set up and read the files they check directly"
)]
mod tests;
