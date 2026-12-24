//! A file's dependencies and dependents: the request both doors build,
//! `answer`, which does every read, and the printer, which reads nothing.

pub(crate) mod print;

use std::path::PathBuf;

use crate::error::Error;
use tilth_core::search::walk::WalkConfig;
use tilth_core::{canonical, BloomFilterCache, DepsResult};

use crate::budget::DEFAULT_BUDGET;
use crate::scope::Fallback;

/// One question to [`deps`], as both doors ask it.
#[derive(Debug)]
pub struct Request {
    /// The file whose imports and dependents are asked for.
    pub path: PathBuf,
    /// The directory dependents are looked for in.
    pub scope: PathBuf,
    /// Set when an MCP call's `scope` did not exist and `scope` is its
    /// `root` instead; the answer opens with it.
    pub fallback: Option<Fallback>,
    /// List every dependent, where the default lists the first ones.
    pub full: bool,
    /// Tokens the whole response may take; `None` is the default, 24,000.
    pub budget: Option<u64>,
}

/// What a deps question answers, before it is printed.
#[derive(Debug)]
pub(crate) struct Answer {
    result: DepsResult,
    /// The request's scope, canonical as the result's paths are: they are
    /// shown relative to it.
    scope: PathBuf,
    full: bool,
}

/// Answer `request` and print the answer.
pub fn deps(
    request: &Request,
    bloom: &BloomFilterCache,
    walk: WalkConfig,
) -> Result<String, Error> {
    let budget = request.budget.unwrap_or(DEFAULT_BUDGET);
    answer(request, bloom, walk)
        .map(|answer| print::print(&answer, request.fallback.as_ref(), budget))
}

/// Answer `request`. Every read happens here, none in the printer.
pub(crate) fn answer(
    request: &Request,
    bloom: &BloomFilterCache,
    walk: WalkConfig,
) -> Result<Answer, Error> {
    if request.path.is_dir() {
        return Err(Error::IsDirectory {
            path: request.path.clone(),
        });
    }
    let result = tilth_core::analyze_deps(&request.path, &request.scope, bloom, walk)?;
    let scope = canonical::path(&request.scope).unwrap_or_else(|_| request.scope.clone());
    Ok(Answer {
        result,
        scope,
        full: request.full,
    })
}
