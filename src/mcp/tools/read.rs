//! `tilth_read`'s door: reads a call's arguments into a request to `read`,
//! and refuses the combinations that request cannot hold.

use std::path::Path;

use serde_json::Value;

use crate::config::Config;
use crate::read::{Related, Show, View};
use tilth_core::program::cache::OutlineCache;

use super::args::Args;

/// The most files one call reads, which bounds its I/O.
const MAX_PATHS: usize = 20;
/// The most ranges of a file one call reads.
pub(super) const MAX_SECTIONS: usize = 20;

/// What a `tilth_read` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    path: Option<&'a Path>,
    paths: Option<Vec<&'a str>>,
    section: Option<&'a str>,
    sections: Option<Vec<&'a str>>,
    full: bool,
    mode: Mode,
    budget: Option<u64>,
    root: Option<&'a Path>,
}

/// How a read shows a file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Full,
    Signature,
    Stripped,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        const MODES: [(&str, Mode); 4] = [
            ("auto", Mode::Auto),
            ("full", Mode::Full),
            ("signature", Mode::Signature),
            ("stripped", Mode::Stripped),
        ];
        Ok(Self {
            path: args.string("path")?.map(Path::new),
            paths: args.strings("paths")?,
            section: args.string("section")?,
            sections: args.strings("sections")?,
            full: args.boolean("full")?.unwrap_or(false),
            mode: args.one_of("mode", &MODES)?.unwrap_or(Mode::Auto),
            budget: args.whole_number("budget", 1)?,
            root: args.root()?,
        })
    }

    /// The read this call asks for, or why its arguments name none: the
    /// combinations [`crate::read::Request`] cannot hold are refused here.
    fn read(self, config: &Config, edit_mode: bool) -> Result<crate::read::Request, String> {
        let budget = Some(self.budget.unwrap_or(crate::fit::DEFAULT_BUDGET));
        // Signature and stripped win over `full`, so `full: true` beside
        // `mode: signature` yields signatures, not the whole file.
        let view = match self.mode {
            Mode::Signature => View::Signature,
            Mode::Stripped => View::Stripped,
            Mode::Full => View::Full {
                cap: config.full_size_cap,
                anchors: edit_mode,
            },
            Mode::Auto if self.full => View::Full {
                cap: config.full_size_cap,
                anchors: edit_mode,
            },
            Mode::Auto => View::Auto { anchors: edit_mode },
        };

        if let Some(paths) = self.paths {
            if paths.len() > MAX_PATHS {
                return Err(format!(
                    "batch read limited to {MAX_PATHS} files (got {})",
                    paths.len()
                ));
            }
            // `paths` names every file of a batch, so a `path` beside it would
            // be dropped, and the caller not told.
            if self.path.is_some() {
                return Err(
                    "`path` cannot be combined with `paths`: put every file in `paths`."
                        .to_string(),
                );
            }
            // A section names lines of one file; applied to each file of a batch
            // it is rarely what the caller means, and dropped it is a silent loss.
            let with = if self.section.is_some() {
                Some("section")
            } else {
                self.sections.as_ref().map(|_| "sections")
            };
            if let Some(name) = with {
                return Err(format!(
                    "`paths` cannot be combined with `{name}`: a section names lines of one file. \
                     Read each file with its own `path` and `section`, or several ranges of one \
                     file with `path` and `sections`."
                ));
            }
            // The deadline is checked between files, so a single massive file can
            // still exceed it. The per-request timeout (handle_tool_call) catches
            // that case. A deadline beyond the range of Instant means no batch limit.
            let deadline = std::time::Instant::now().checked_add(config.batch_timeout);
            let paths = paths
                .iter()
                .map(|path| super::resolve_read_path(Path::new(path), self.root))
                .collect::<Result<_, _>>()?;
            return Ok(crate::read::Request::Batch {
                paths,
                view,
                budget,
                deadline,
            });
        }

        let path = self
            .path
            .ok_or("missing required parameter: path (or use paths for batch read)")?;
        let path = super::resolve_read_path(path, self.root)?;

        if self.section.is_some() && self.sections.is_some() {
            return Err("provide either section (single) or sections (array), not both".into());
        }

        // signature/stripped reshape the whole file; a section selection has no
        // meaning there. Error rather than silently dropping the mode.
        if matches!(view, View::Signature | View::Stripped)
            && (self.section.is_some() || self.sections.is_some())
        {
            let mode = if view == View::Signature {
                "signature"
            } else {
                "stripped"
            };
            return Err(format!(
                "mode={mode} cannot be combined with section/sections — \
                 {mode} reshapes the whole file. Drop section/sections or pick mode=auto/full."
            ));
        }

        let show = if let Some(ranges) = self.sections {
            if ranges.len() > MAX_SECTIONS {
                return Err(format!(
                    "sections limited to {MAX_SECTIONS} per call (got {})",
                    ranges.len()
                ));
            }
            Show::Sections {
                ranges: ranges.into_iter().map(str::to_owned).collect(),
                anchors: edit_mode,
            }
        } else if let Some(range) = self.section {
            Show::Section {
                range: range.to_owned(),
                anchors: edit_mode,
            }
        } else {
            Show::View {
                view,
                related: Related::AsRead,
            }
        };
        Ok(crate::read::Request::One { path, show, budget })
    }
}

pub(in crate::mcp) fn tool_read(
    args: &Value,
    cache: &OutlineCache,
    edit_mode: bool,
    config: &Config,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?.read(config, edit_mode)?;
    crate::read::read(&request, cache).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
