//! One tool call: what every call shares, the time limit it runs within, and
//! the tool its name stands for.

use std::sync::Arc;
use std::time::SystemTime;

use serde_json::Value;
use tilth_core::program::cache::OutlineCache;
use tilth_core::{BloomFilterCache, Cancel, WalkConfig};

use super::tools::{
    tool_deps, tool_diff, tool_grok, tool_list, tool_read, tool_search, tool_takes, tool_write,
};
use crate::config::Config;
use crate::scope::ServerRoot;
use crate::timeout::{SpawnFailure, ThreadTracker, TimeLimit, spawn_with_timeout};

/// Shared dependencies passed through the request → dispatch pipeline.
///
/// Each tool call runs on a clone, so it keeps the `root` it started with
/// even when a roots/list answer replaces the server's root mid-call.
#[derive(Clone)]
pub(super) struct Services {
    pub(super) cache: Arc<OutlineCache>,
    pub(super) bloom: Arc<BloomFilterCache>,
    pub(super) tracker: Arc<ThreadTracker>,
    /// Stops the call's walks: set when its time limit runs out.
    pub(super) cancel: Cancel,
    pub(super) config: Config,
    pub(super) edit_mode: bool,
    /// The project root: what a call without `root` resolves against, and
    /// what it searches when it names no scope. `None` when the launch
    /// directory could not be read and no other root has arrived.
    pub(super) root: Option<ServerRoot>,
}

impl Services {
    pub(super) fn new(config: Config, edit_mode: bool, root: Option<ServerRoot>) -> Self {
        Self {
            cache: Arc::new(OutlineCache::new()),
            bloom: Arc::new(BloomFilterCache::new()),
            tracker: Arc::new(ThreadTracker::new()),
            cancel: Cancel::default(),
            config,
            edit_mode,
            root,
        }
    }
}

/// Call `tool` with `args`: its answer, or the error to send in its place. A
/// server with too many abandoned calls still running refuses the call.
pub(super) fn call(tool: &str, args: &Value, services: &Services) -> Result<String, String> {
    if services.tracker.is_at_cap() {
        return Err(
            "server busy: too many prior operations still running after timeout. \
             Wait or set TILTH_TIMEOUT=<seconds> higher."
                .into(),
        );
    }
    run(tool, args, services)
}

/// Why a call that panicked has no result.
const PANICKED: &str = "tool panicked during execution";

/// Run one tool call within the server's time limit, abandoning it when the
/// limit runs out. A write is never abandoned: once it may have landed, an
/// error saying it timed out would send the caller to write it again. So it
/// runs here to the end and bounds only its blast-radius walk, which it
/// leaves out with a note when the limit runs out.
fn run(tool: &str, args: &Value, services: &Services) -> Result<String, String> {
    if tool == "tilth_write" {
        return std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(feature = "panic-probe")]
            panic_probe(args);
            dispatch_tool(tool, args, services)
        }))
        .unwrap_or_else(|_| Err(PANICKED.into()));
    }
    let timeout = services.config.request_timeout;
    let services_worker = services.clone();
    let tool_worker = tool.to_string();
    let args_worker = args.clone();

    let outcome = spawn_with_timeout(&services.tracker, timeout, move |cancel| {
        #[cfg(feature = "panic-probe")]
        panic_probe(&args_worker);
        let services = Services {
            cancel: cancel.clone(),
            ..services_worker
        };
        dispatch_tool(&tool_worker, &args_worker, &services)
    });

    match outcome {
        Ok(inner) => inner,
        Err(SpawnFailure::Timeout) => Err(format!(
            "tool timed out after {}s — the operation took too long. \
             Try: reduce scope, use section instead of full, or set \
             TILTH_TIMEOUT=<seconds> to increase the limit.",
            timeout.as_secs()
        )),
        Err(SpawnFailure::Panic) => Err(PANICKED.into()),
    }
}

/// Panic when a call's arguments hold `panic_probe`, so
/// `tests/mcp/panic.rs` can check that the server survives a panic on each
/// path a call runs. Only that test enables the feature.
#[cfg(feature = "panic-probe")]
fn panic_probe(args: &Value) {
    assert!(args.get("panic_probe").is_none(), "the call asked to panic");
}

/// Run `tool` with `args`, with no time limit. An argument the tool's schema
/// does not list is refused before the tool runs.
pub(super) fn dispatch_tool(
    tool: &str,
    args: &Value,
    services: &Services,
) -> Result<String, String> {
    let config = &services.config;
    let edit_mode = services.edit_mode;
    let Some(takes) = tool_takes(tool, edit_mode) else {
        return Err(format!("unknown tool: {tool}"));
    };
    takes.refuse_unknown(args)?;
    let walk = WalkConfig {
        cancel: &services.cancel,
        ..config.walk
    };
    let root = services.root.as_ref();
    match tool {
        "tilth_read" => tool_read(args, &services.cache, edit_mode, config),
        "tilth_search" => tool_search(args, &services.cache, &services.bloom, walk, root),
        "tilth_list" => tool_list(args, walk, root),
        "tilth_deps" => tool_deps(args, &services.bloom, walk, root),
        "tilth_grok" => tool_grok(args, &services.bloom, walk, config, root),
        "tilth_diff" => tool_diff(args, walk, root, SystemTime::now()),
        "tilth_write" if edit_mode => tool_write(
            args,
            &services.bloom,
            walk,
            root,
            &TimeLimit::starting_now(Arc::clone(&services.tracker), config.request_timeout),
        ),
        _ => Err(format!("unknown tool: {tool}")),
    }
}
