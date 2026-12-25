//! `tilth_search`'s door: reads a call's arguments, and hands them on as a
//! query to `search`.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use tilth_core::program::cache::OutlineCache;
use tilth_core::{BloomFilterCache, WalkConfig};

use super::args::Args;
use super::walk_for_call;
use crate::scope::{self, ServerRoot, anchor_path};
use crate::search::{self, Door, Kind, Query};

/// What a `tilth_search` call asks for, read from its arguments.
pub(super) struct Request<'a> {
    query: &'a str,
    kind: Kind,
    scope: Option<&'a str>,
    root: Option<&'a Path>,
    glob: Option<&'a str>,
    context: Option<&'a Path>,
    expand: usize,
    full: bool,
    budget: u64,
    gitignore: Option<bool>,
}

impl<'a> Request<'a> {
    pub(super) fn parse(args: &Args<'a>) -> Result<Self, String> {
        Ok(Self {
            query: args
                .string("query")?
                .ok_or("missing required parameter: query")?,
            kind: args.one_of("kind", &Kind::NAMED)?.unwrap_or(Kind::Symbol),
            scope: args.string("scope")?,
            root: args.root()?,
            glob: args.string("glob")?,
            context: args.string("context")?.map(Path::new),
            expand: args
                .whole_number("expand", 0)?
                .map_or(2, |n| usize::try_from(n).unwrap_or(usize::MAX)),
            full: args.boolean("full")?.unwrap_or(false),
            budget: args
                .whole_number("budget", 1)?
                .unwrap_or(crate::fit::DEFAULT_BUDGET),
            gitignore: args.boolean("gitignore")?,
        })
    }
}

pub(in crate::mcp) fn tool_search(
    args: &Value,
    cache: &OutlineCache,
    bloom: &Arc<BloomFilterCache>,
    config: WalkConfig,
    server_root: Option<&ServerRoot>,
) -> Result<String, String> {
    let request = Request::parse(&Args::new(args)?)?;
    let config = walk_for_call(request.gitignore, config);
    let root = request.root;
    let (scope, fallback) =
        scope::mcp(request.scope, root, server_root, config).map_err(|e| e.to_string())?;
    let context = request
        .context
        .map(|context| anchor_path(context, root, "context"))
        .transpose()
        .map_err(|e| e.to_string())?
        .map(|context| scope.as_walked(&context));
    let walk = scope
        .walk(request.glob, config)
        .map_err(|e| e.to_string())?;
    let query = Query {
        find: request
            .kind
            .find(request.query)
            .map_err(|e| e.to_string())?,
        door: Door::Mcp,
        walk,
        context: context.as_deref(),
        full: request.full,
        expand: request.expand,
        budget: request.budget,
        fallback,
    };
    search::answer(&query, cache, bloom).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
