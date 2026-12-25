//! The command line: its arguments, one function per command, and the one
//! place an answer is written to stdout and a failure turned into words
//! and an exit code.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::io::{self, IsTerminal, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{self, ExitCode};
use std::time::{Instant, SystemTime};

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser};
use clap_complete::Shell;
use tilth::config::{Config, env_var, launch_dir};
use tilth::diff::{DEFAULT_BUDGET, DiffError};
use tilth::error::Error;
use tilth::exit::Exit;
use tilth::install::InstallError;
use tilth::scope::ScopeError;
use tilth::{Kind, diag, scope};
use tilth_core::program::cache::OutlineCache;
use tilth_core::{BloomFilterCache, Walk, WalkConfig};

/// tilth — Tree-sitter indexed lookups, smart code reading for AI agents.
/// One tool replaces `read_file`, grep, glob, `ast_grep`, and find.
#[derive(Parser)]
#[command(name = "tilth", version, about, after_long_help = exit_codes())]
#[expect(
    clippy::struct_excessive_bools,
    reason = "by design: clap derives the CLI from this struct, one bool per on/off flag"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// File path, symbol name, glob pattern, /regex/ or text to search.
    ///
    /// Its shape decides which; --kind overrides that. A regex is written
    /// /pattern/, or /pattern/flags with flags among i, m, s, x and U.
    ///
    /// Piped output prints a large file whole, where a terminal prints its
    /// outline.
    query: Option<String>,

    /// Directory to search within or resolve relative paths against: the
    /// current one when not given, or with --mcp the project the client names.
    #[arg(long)]
    scope: Option<PathBuf>,

    /// Respect .gitignore, .ignore, and Git exclude files while walking.
    #[arg(long)]
    respect_gitignore: bool,

    /// Line range, line number or markdown heading (e.g. "45-89", "45" or "## Architecture"). Bypasses smart view.
    #[arg(long)]
    section: Option<String>,

    #[arg(long, help = format!(
        "Max tokens in response. Reduces detail to fit: {DEFAULT_BUDGET} when not given, \
         except for a file read and --map, which have no default"
    ))]
    budget: Option<u64>,

    /// Force full output (effect depends on query type — see --help).
    ///
    /// File path: return the whole file instead of an outline (bypass smart view).
    ///
    /// Symbol / text / regex: raise the match cap from 10 to 100 and inline
    /// source for the top 50 matches. Explicit `--expand=N` sets the
    /// inline-source count only and leaves the raised cap in place, so
    /// `--full --expand=0` lists up to 100 matches with no source. Output
    /// stays bounded by `--budget`.
    ///
    /// `--callers`: raise the call-site cap from 10 to 100.
    ///
    /// `--deps`: list every dependent, every row of each and every name
    /// used from a local import, where the default stops at a cap for each.
    ///
    /// Glob: no effect (glob queries already return a flat file list).
    #[arg(long)]
    full: bool,

    /// Wrap the result in JSON: {"query": ..., "output": ...}, where
    /// output is the text the command prints without the flag. --map
    /// ignores it.
    #[arg(long)]
    json: bool,

    /// Run as MCP server (JSON-RPC on stdio).
    #[arg(long, group = "mode")]
    mcp: bool,

    /// Enable edit mode, with --mcp only: hashline output + tilth_write tool.
    #[arg(long)]
    #[expect(
        clippy::doc_markdown,
        reason = "by design: clap prints this comment as --help text, where backticks would show"
    )]
    edit: bool,

    /// Disable project fingerprint in MCP init, with --mcp only.
    #[arg(long)]
    no_overview: bool,

    /// Inline source for top N search matches (default 2 when flag bare).
    /// The value needs the equals sign: --expand=5.
    ///
    /// Applies to symbol / text / regex queries. Without the flag the
    /// result is just the outline summary, except that `--callers` and a
    /// comma-separated list of names show the source of 2. `--full`
    /// upgrades this to the top 50 matches (subject to `--budget`);
    /// explicit `--expand=N` wins over `--full`, but only for the inline
    /// source — `--full`'s raised match cap still stands. No effect on
    /// file-path or glob queries.
    #[arg(long, num_args = 0..=1, default_missing_value = "2", require_equals = true)]
    expand: Option<usize>,

    /// File pattern filter (e.g. "*.rs", "!*.test.ts", "*.{go,rs}").
    #[arg(long)]
    glob: Option<String>,

    /// Search for this kind of thing, whatever the query looks like.
    ///
    /// symbol: the definitions of a name, or of each in a comma list of up
    /// to five, and its usages. content: literal text. regex: a pattern,
    /// with or without the slashes. callers: the same as --callers.
    #[arg(long, group = "mode", conflicts_with = "section", value_parser = kinds())]
    kind: Option<Kind>,

    /// Find all callers of a symbol, or of each in a comma list of up to five.
    #[arg(long, group = "mode", conflicts_with = "section")]
    callers: bool,

    /// Analyze blast-radius dependencies of a file.
    #[arg(long, group = "mode", conflicts_with = "section")]
    deps: bool,

    /// Generate a structural codebase map.
    #[arg(long, group = "mode", conflicts_with_all = ["expand", "section", "full"])]
    map: bool,

    /// Print shell completions for the given shell.
    #[arg(long, value_name = "SHELL")]
    completions: Option<Shell>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Install tilth into an MCP host's config.
    #[command(after_help = format!("Supported hosts: {}", tilth::install::hosts()))]
    Install {
        /// MCP host to configure.
        host: String,

        /// Enable edit mode (hashline output + tilth_write tool).
        #[arg(long)]
        #[expect(
            clippy::doc_markdown,
            reason = "by design: clap prints this comment as --help text, where backticks would show"
        )]
        edit: bool,
    },
    /// Show structural diff with function-level change summaries.
    Diff(DiffArgs),
    /// Show the project fingerprint (what MCP init would inject).
    Overview,
    /// Grok a symbol — one call returns def + doc + callees + callers + siblings + tests.
    ///
    /// Target accepts: bare symbol (`parse_unified_diff`), path:line
    /// (`src/diff/parse.rs:7`), or qualified name (`Type::method`).
    Grok(GrokArgs),
}

#[derive(clap::Args)]
struct DiffArgs {
    /// Diff source: uncommitted (default), staged, or a git ref (e.g. HEAD~1, main..feat).
    #[arg(default_value = "uncommitted")]
    source: String,

    /// Restrict diff to a specific file or directory.
    #[arg(long)]
    scope: Option<String>,

    /// First file for file-to-file diff (requires --b).
    #[arg(long)]
    a: Option<PathBuf>,

    /// Second file for file-to-file diff (requires --a).
    #[arg(long)]
    b: Option<PathBuf>,

    /// Path to a .patch file to parse.
    #[arg(long)]
    patch: Option<PathBuf>,

    /// Git log range for per-commit summaries (e.g. HEAD~5..HEAD).
    #[arg(long)]
    log: Option<String>,

    /// Filter output to symbols or files matching this substring.
    #[arg(long)]
    search: Option<String>,

    /// Show blast-radius warnings for signature-changed symbols.
    #[arg(long)]
    blast: bool,

    /// Show the changed lines of the first N changed symbols below the overview.
    #[arg(long, default_value_t = 0)]
    expand: usize,

    /// Max tokens in response; 0 for no limit.
    #[arg(long, default_value_t = DEFAULT_BUDGET)]
    budget: u64,

    /// Wrap the result in JSON: {"query": ..., "output": ...}, where query
    /// is what was compared.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct GrokArgs {
    /// Symbol name or path:line.
    target: String,

    /// Restrict search to a subdirectory.
    #[arg(long, default_value = ".")]
    scope: PathBuf,

    /// Widen output caps (more callers, callees, siblings, tests).
    #[arg(long)]
    full: bool,

    #[arg(long, help = format!(
        "Max tokens in response. Reduces detail to fit: {DEFAULT_BUDGET} when not given"
    ))]
    budget: Option<u64>,

    /// Wrap the result in JSON: {"query": ..., "output": ...}.
    #[arg(long)]
    json: bool,
}

/// The parser of `--kind`, which takes the names the MCP tool takes.
fn kinds() -> impl TypedValueParser<Value = Kind> {
    PossibleValuesParser::new(Kind::NAMED.map(|(name, _)| name)).try_map(|given| {
        let named = Kind::NAMED.into_iter().find(|(name, _)| *name == given);
        named.map(|(_, kind)| kind).ok_or("not a kind")
    })
}

/// The table of exit codes that ends `--help`.
fn exit_codes() -> String {
    let mut table = String::from(
        "Exit codes:\n  0  the command did its work; a search without matches is an answer too",
    );
    for exit in Exit::ALL {
        let _ = write!(table, "\n  {}  {}", exit as u8, exit.meaning());
    }
    table
}

impl Cli {
    /// Where a query looks.
    fn scope(&self) -> &Path {
        self.scope.as_deref().unwrap_or_else(|| Path::new("."))
    }
}

/// The command line. A command reads only the arguments after it, so one
/// before it is an error, except `--respect-gitignore`, which sets how every
/// walk goes. A flag of the MCP server is an error without it.
fn parse() -> Result<Cli, clap::Error> {
    let line: Vec<OsString> = std::env::args_os().collect();
    let matches = Cli::command()
        .try_get_matches_from(&line)
        .map_err(|refusal| with_tip(refusal, &line))?;
    if let Some(command) = matches.subcommand_name() {
        let mut cli = Cli::command();
        cli.build();
        let given = |id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);
        let unread = cli
            .get_arguments()
            .find(|arg| arg.get_id() != "respect_gitignore" && given(arg.get_id().as_str()));
        if let Some(arg) = unread {
            let message = format!(
                "'{arg}' does nothing before the command '{command}'; \
                 `tilth {command} --help` lists what goes after it"
            );
            return Err(cli.error(ErrorKind::ArgumentConflict, message));
        }
    }
    let cli = Cli::from_arg_matches(&matches)?;
    let of_the_server = [
        (
            cli.edit,
            "'--edit' goes with '--mcp': it adds the tool that writes files and the line \
             anchors that tool takes, and a query on the command line cannot write",
        ),
        (
            cli.no_overview,
            "'--no-overview' goes with '--mcp': it leaves out the overview an MCP session \
             opens with, and an answer on the command line has none",
        ),
    ];
    for (given, message) in of_the_server {
        if given && !cli.mcp {
            return Err(Cli::command().error(ErrorKind::MissingRequiredArgument, message));
        }
    }
    Ok(cli)
}

/// `refusal` of the command `line`, with how to write what was probably meant
/// where it is a word too many: the value of the flag before it
/// (`--expand 2`), or the query of a flag whose name stands first
/// (`tilth deps src/main.rs`).
fn with_tip(mut refusal: clap::Error, line: &[OsString]) -> clap::Error {
    let tip = match refusal.get(ContextKind::InvalidArg) {
        Some(ContextValue::String(word)) if refusal.kind() == ErrorKind::UnknownArgument => {
            tip(line, word)
        }
        _ => None,
    };
    if let Some(tip) = tip {
        let tips = ContextValue::StyledStrs(vec![tip.into()]);
        refusal.insert(ContextKind::Suggested, tips);
    }
    refusal
}

/// How to write `line`, which holds a word `unexpected`, as one tilth takes.
fn tip(line: &[OsString], unexpected: &str) -> Option<String> {
    let takes = |line: &[OsString]| Cli::command().try_get_matches_from(line).is_ok();
    let at = line.iter().skip(2).position(|word| word == unexpected)? + 2;
    let before = line[at - 1].to_str()?;
    if before.starts_with("--") {
        let flag = format!("{before}={unexpected}");
        let mut joined = line.to_vec();
        joined.splice(at - 1..=at, [OsString::from(&flag)]);
        if takes(&joined) {
            return Some(format!("a value follows this flag after '=': '{flag}'"));
        }
    }
    let name = line[1].to_str()?;
    let flag = format!("--{name}");
    let mut flagged = line.to_vec();
    flagged[1] = OsString::from(&flag);
    takes(&flagged).then(|| format!("'{name}' is a flag: '{flag} {unexpected}'"))
}

fn main() -> ExitCode {
    let ended = match parse() {
        Ok(cli) => run(cli).and_then(print),
        // clap words its own refusals, and prints them on stderr.
        Err(refusal) if refusal.use_stderr() => {
            let _ = refusal.print();
            return Exit::Refused.into();
        }
        Err(help_or_version) => written(help_or_version.print()),
    };
    match ended {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            diag::emit(format_args!("{failure}"));
            failure.exit().into()
        }
    }
}

/// Why a run failed. Its `Display` is what stderr says.
enum Failure {
    /// The command line asks for nothing.
    NoQuery,
    /// `--scope`, or `--glob` with it, cannot be used.
    Scope(ScopeError),
    /// A query or `--deps` failed.
    Query(Error),
    /// `grok` failed.
    Grok(Error),
    /// `install` failed.
    Install(InstallError),
    /// `diff` failed.
    Diff(DiffError),
    /// The working directory, which `command` starts from, has no path.
    LaunchDir {
        command: &'static str,
        source: io::Error,
    },
    /// The MCP server stopped.
    Mcp(io::Error),
    /// The overview had nothing to print.
    NoOverview,
    /// Stdout did not take the output.
    Output(io::Error),
}

impl Failure {
    fn exit(&self) -> Exit {
        match self {
            Self::NoQuery => Exit::Refused,
            Self::Scope(e) => e.exit(),
            Self::Query(e) | Self::Grok(e) => e.exit(),
            Self::Install(e) => e.exit(),
            Self::Diff(e) => e.exit(),
            Self::LaunchDir { .. } | Self::Mcp(_) | Self::NoOverview | Self::Output(_) => {
                Exit::Failed
            }
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoQuery => {
                f.write_str("usage: tilth <query> [--scope DIR] [--section N-M] [--budget N]")
            }
            Self::Scope(e) => write!(f, "{e}"),
            Self::Query(e) => write!(f, "{e}"),
            Self::Grok(e) => write!(f, "grok error: {e}"),
            Self::Install(e) => write!(f, "install error: {e}"),
            Self::Diff(e) => write!(f, "diff error: {e}"),
            Self::LaunchDir { command, source } => write!(f, "{command} error: {source}"),
            Self::Mcp(e) => write!(f, "mcp error: {e}"),
            Self::NoOverview => f.write_str("No project fingerprint could be generated."),
            Self::Output(e) => write!(f, "output error: {e}"),
        }
    }
}

/// What a run leaves for stdout.
enum Output {
    /// Shown in the pager on a terminal it does not fit.
    Paged(String),
    /// Written as it is.
    Plain(String),
    /// Nothing: an install reports on stderr, and the MCP server has
    /// answered on its own.
    Nothing,
}

impl Output {
    /// The answer to `query`, wrapped in an object with it under `--json`.
    fn answer(query: &str, text: String, json: bool) -> Self {
        if json {
            // `{:#}` is serde_json's pretty printer, the same one
            // `to_string_pretty` uses, without its impossible error.
            let json = serde_json::json!({ "query": query, "output": text });
            Self::Plain(format!("{json:#}"))
        } else {
            Self::Paged(text)
        }
    }
}

/// Run what the command line asks for.
fn run(cli: Cli) -> Result<Output, Failure> {
    // A flag overrides its variable.
    let mut config = Config::from_env(env_var);
    config.walk.respect_gitignore |= cli.respect_gitignore;
    config.overview &= !cli.no_overview;
    configure_thread_pools(config.walk.threads);
    let launch_dir = launch_dir();

    if let Some(shell) = cli.completions {
        return Ok(Output::Plain(completions(shell)));
    }
    if let Some(command) = cli.command {
        return match command {
            Command::Install { host, edit } => tilth::install::run(&host, edit)
                .map(|()| Output::Nothing)
                .map_err(Failure::Install),
            Command::Overview => overview(config.walk, launch_dir).map(Output::Plain),
            Command::Grok(args) => grok(args, &config),
            Command::Diff(args) => diff(&args, config.walk, launch_dir),
        };
    }
    if cli.mcp {
        return mcp(&cli, config, launch_dir).map(|()| Output::Nothing);
    }
    if cli.map {
        return map(&cli, config.walk).map(Output::Paged);
    }

    let Some(query) = &cli.query else {
        return Err(Failure::NoQuery);
    };
    let output = if cli.deps {
        deps(query, &cli, config.walk, launch_dir)?
    } else {
        answer(query, &cli, &config)?
    };
    Ok(Output::answer(query, output, cli.json))
}

/// The completion script for `shell`.
fn completions(shell: Shell) -> String {
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut Cli::command(), "tilth", &mut script);
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: clap writes the completion script as UTF-8"
    )]
    let script = String::from_utf8_lossy(&script);
    script.into_owned()
}

fn overview(walk: WalkConfig, launch_dir: io::Result<PathBuf>) -> Result<String, Failure> {
    let cwd = launch_dir.map_err(|source| Failure::LaunchDir {
        command: "overview",
        source,
    })?;
    let overview =
        tilth::overview::fingerprint(&cwd, walk, Instant::now() + tilth::overview::LIMIT);
    if let Some(note) = overview.deadline_note() {
        diag::emit(format_args!("{note}"));
    }
    if overview.text.is_empty() {
        return Err(Failure::NoOverview);
    }
    Ok(overview.text)
}

fn grok(args: GrokArgs, config: &Config) -> Result<Output, Failure> {
    let request = tilth::grok::Request {
        target: args.target,
        scope: scope::cli(&args.scope, config.walk).map_err(Failure::Scope)?,
        fallback: None,
        full: args.full,
        budget: args.budget,
    };
    let text = tilth::grok::grok(&request, &BloomFilterCache::new(), config.walk, config)
        .map_err(Failure::Grok)?;
    Ok(Output::answer(&request.target, text, args.json))
}

fn diff(
    args: &DiffArgs,
    walk: WalkConfig,
    launch_dir: io::Result<PathBuf>,
) -> Result<Output, Failure> {
    let ask = tilth::diff::Ask::new(
        Some(&args.source),
        args.a.as_deref(),
        args.b.as_deref(),
        args.patch.as_deref(),
        args.log.as_deref(),
        args.scope.as_deref(),
        args.search.as_deref(),
        args.blast.then_some(walk),
        args.expand,
        SystemTime::now(),
    )
    .map_err(Failure::Diff)?;
    let query = ask.label();
    let request = tilth::diff::Request {
        base: launch_dir.map_err(|source| Failure::LaunchDir {
            command: "diff",
            source,
        })?,
        budget: (args.budget != 0).then_some(args.budget),
        ask,
    };
    let text = tilth::diff::diff(&request).map_err(Failure::Diff)?;
    Ok(Output::answer(&query, text, args.json))
}

/// Serve MCP, JSON-RPC on stdio, until the client leaves.
fn mcp(cli: &Cli, config: Config, launch_dir: io::Result<PathBuf>) -> Result<(), Failure> {
    // A scope that is not a directory stops the launch: the server used to
    // ignore it and serve the directory it happened to start in.
    let role = "the server serves a project directory";
    let scope = cli
        .scope
        .as_deref()
        .map(|scope| cli_dir(scope, role, config.walk))
        .transpose()
        .map_err(Failure::Scope)?;
    tilth::mcp::run(config, cli.edit, scope, launch_dir).map_err(Failure::Mcp)
}

fn map(cli: &Cli, walk: WalkConfig) -> Result<String, Failure> {
    let scope =
        cli_dir(cli.scope(), "--map draws a directory's tree", walk).map_err(Failure::Scope)?;
    let walk = Walk {
        glob: cli.glob.as_deref(),
        ..Walk::new(&scope, walk)
    };
    tilth::map(walk, cli.budget).map_err(Failure::Query)
}

/// The dependencies of the file `query` names.
fn deps(
    query: &str,
    cli: &Cli,
    walk: WalkConfig,
    launch_dir: io::Result<PathBuf>,
) -> Result<String, Failure> {
    let scope = cli_dir(
        cli.scope(),
        "--deps analyzes the file named by the query, and scope is the directory \
         it looks for that file's dependents in",
        walk,
    )
    .map_err(Failure::Scope)?;
    let path = if Path::new(query).is_absolute() {
        PathBuf::from(query)
    } else {
        let scope_path = scope.join(query);
        if scope_path.exists() {
            scope_path
        } else {
            // An unreadable working directory offers no second place to
            // look, so the scope path stands and analyze_deps reports it.
            match launch_dir.map(|cwd| cwd.join(query)) {
                Ok(cwd_path) if cwd_path.exists() => cwd_path,
                _ => scope_path,
            }
        }
    };
    let request = tilth::deps::Request {
        path,
        scope,
        fallback: None,
        full: cli.full,
        budget: cli.budget,
    };
    tilth::deps::deps(&request, &BloomFilterCache::new(), walk).map_err(Failure::Query)
}

/// The answer to `query`: a file, a list of files or a search.
fn answer(query: &str, cli: &Cli, config: &Config) -> Result<String, Failure> {
    let scope = scope::cli(cli.scope(), config.walk).map_err(Failure::Scope)?;
    let walk = scope
        .walk(cli.glob.as_deref(), config.walk)
        .map_err(Failure::Scope)?;

    // Scripts expect a file's raw content, so a pipe gets it whole, as
    // `--full` does. Of the queries only a file read asks this.
    let whole_file = cli.full || !stdout_is_terminal();

    // `--full` on a search also shows the source of its matches. That goes by
    // the flag as typed and not by the pipe, so that subprocess / pipeline
    // callers (Claude Code's Bash tool, CI scripts, `tilth foo | rg`) still
    // receive the concise outline they want. Explicit `--expand=N` still
    // wins, 0 included.
    // We over-apply to all query types: `tilth::run` reads `expand` only for
    // a search, so a read or a glob ignores it.
    let expand = compute_expand(cli.expand, cli.full);

    let flags = tilth::Flags {
        kind: if cli.callers {
            Some(Kind::Callers)
        } else {
            cli.kind
        },
        section: cli.section.as_deref(),
        full_cap: whole_file.then_some(config.full_size_cap),
        expand,
        full: cli.full,
        budget: cli.budget,
    };
    tilth::run(query, walk, flags, &OutlineCache::new()).map_err(Failure::Query)
}

/// [`scope::cli`] for a mode that takes only a directory; `role` says what
/// the directory is for, in the refusal of a file.
fn cli_dir(raw: &Path, role: &'static str, walk: WalkConfig) -> Result<PathBuf, ScopeError> {
    scope::cli(raw, walk)?.into_dir(raw, role)
}

/// Print what a run left for stdout.
fn print(output: Output) -> Result<(), Failure> {
    match output {
        Output::Paged(text) => {
            if page(&text) {
                Ok(())
            } else {
                write_stdout(&text)
            }
        }
        Output::Plain(text) => write_stdout(&text),
        Output::Nothing => Ok(()),
    }
}

/// Show `output` in $PAGER when stdout is a terminal it does not fit. False
/// when nothing was shown: there is no need for a pager, or it did not start.
fn page(output: &str) -> bool {
    if !stdout_is_terminal() || output.lines().count() <= terminal_height() {
        return false;
    }
    let Some(Ok(mut child)) =
        pager(env_var("PAGER")).map(|mut pager| pager.stdin(process::Stdio::piped()).spawn())
    else {
        return false;
    };
    if let Some(ref mut stdin) = child.stdin.take() {
        // Quitting the pager before the end closes this pipe; the person
        // has seen what they wanted, so a failed write is no error.
        let _ = stdin.write_all(output.as_bytes());
    }
    // Waiting only keeps the prompt from returning under the pager. If the
    // wait fails, the pager has already gone and the output was shown; there
    // is nothing left to do.
    let _ = child.wait();
    true
}

/// The program that `variable`, the text of `$PAGER`, names, with the flags it
/// gives; `less` without one, and none when it is empty.
#[expect(
    clippy::disallowed_methods,
    reason = "by design: the pager is the one program besides git that tilth starts"
)]
fn pager(variable: Option<String>) -> Option<process::Command> {
    let command = variable.unwrap_or_else(|| "less".into());
    let mut parts = command.split_whitespace();
    let mut pager = process::Command::new(parts.next()?);
    pager.args(parts);
    Some(pager)
}

/// Write a whole response to stdout, the one sink every CLI path prints
/// through.
fn write_stdout(output: &str) -> Result<(), Failure> {
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: this is the CLI's one stdout sink"
    )]
    let stdout = io::stdout();
    written(write_output(&mut stdout.lock(), output))
}

/// How a write to stdout ends a run. A reader that went away early
/// (`tilth big.rs --full | head -1`) ends it quietly with exit 0, as Unix
/// tools do. `print!` panicked there instead. Any other failure, such as a
/// full disk, is reported.
fn written(result: io::Result<()>) -> Result<(), Failure> {
    match result {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(Failure::Output(e)),
        _ => Ok(()),
    }
}

/// Whether results go to a terminal, which decides the pager and the default
/// view. It reads stdout's kind and writes nothing.
fn stdout_is_terminal() -> bool {
    #[expect(
        clippy::disallowed_methods,
        reason = "by design: a query on stdout; writes go through write_stdout"
    )]
    let stdout = io::stdout();
    stdout.is_terminal()
}

/// Conventional CLI output ends with a newline so the next shell prompt
/// starts on its own line. Most internal formatters terminate with `\n`,
/// but the search-result footer (e.g. `(~507 tokens)`) and a few other
/// paths do not — guard at the sink rather than auditing every formatter.
fn write_output(writer: &mut impl Write, output: &str) -> io::Result<()> {
    writer.write_all(output.as_bytes())?;
    if !output.ends_with('\n') {
        writer.write_all(b"\n")?;
    }
    writer.flush()
}

fn terminal_height() -> usize {
    // ioctl(TIOCGWINSZ) on stdout — the real terminal height. Bash maintains
    // $LINES as an unexported shell variable, so most subprocesses (us included)
    // never receive it; relying on it alone made tilth assume 24 rows in any
    // typical interactive shell and page nearly every result. Fall back to
    // $LINES then to 24 only if the ioctl is unavailable (tests, exotic TTYs).
    if let Some((_, terminal_size::Height(h))) = terminal_size::terminal_size() {
        return h as usize;
    }
    env_var("LINES")
        .and_then(|lines| lines.parse::<usize>().ok())
        .unwrap_or(24)
}

/// Size the rayon global thread pool to limit CPU use, with the walks'
/// thread count (`None` lets rayon choose). This matters for long-lived MCP
/// sessions where back-to-back searches can sustain high CPU (see #27).
fn configure_thread_pools(threads: Option<NonZeroUsize>) {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.map_or(0, NonZeroUsize::get))
        .build_global()
        .ok();
}

/// Compute the effective `expand` value for a search query from the raw
/// CLI flags. A function of its own so the `--full` / `--expand` precedence
/// is unit-testable.
///
/// Precedence:
/// - Explicit `--expand=N` always wins (`cli_expand = Some(n)`), even alongside `--full`.
/// - Bare `--full` with no `--expand` → `FULL_EXPAND_CAP` (50).
/// - Neither flag → `None`: each search keeps its own default.
///
/// Critically, `cli_full` is the *parsed* `--full` flag, NOT the `whole_file` of
/// `answer`, which a pipe sets too. Subprocess / pipeline callers
/// (Claude Code's Bash tool, CI scripts, `tilth foo | rg`) must keep the
/// concise outline by default; expand-all is opt-in via explicit `--full`.
fn compute_expand(cli_expand: Option<usize>, cli_full: bool) -> Option<usize> {
    /// `--full` lists up to 100 matches, and the source of each one shown is
    /// read and parsed before `--budget` cuts the answer. The first half,
    /// best first, bounds that work; an explicit `--expand=N` goes past it.
    const FULL_EXPAND_CAP: usize = 50;
    match (cli_expand, cli_full) {
        (Some(n), _) => Some(n),
        (None, true) => Some(FULL_EXPAND_CAP),
        (None, false) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin `--expand=N` precedence — explicit value always wins, including
    /// when combined with `--full`.
    #[test]
    fn explicit_expand_wins_over_full() {
        assert_eq!(compute_expand(Some(2), false), Some(2));
        assert_eq!(compute_expand(Some(2), true), Some(2));
        assert_eq!(compute_expand(Some(0), false), Some(0));
        assert_eq!(compute_expand(Some(0), true), Some(0));
        assert_eq!(compute_expand(Some(99), true), Some(99));
    }

    /// Pin `--full` → expand=50 when no explicit `--expand`.
    #[test]
    fn bare_full_promotes_to_full_expand_cap() {
        assert_eq!(compute_expand(None, true), Some(50));
    }

    /// Pin the default — neither flag leaves `expand` unset.
    #[test]
    fn neither_flag_leaves_expand_unset() {
        assert_eq!(compute_expand(None, false), None);
    }

    /// `PAGER=cat` got a flag of `less`, `-R`, and printed its refusal of it
    /// in place of the answer. A `PAGER` with flags did not start at all.
    #[test]
    fn a_pager_gets_the_flags_its_variable_gives() {
        for (variable, started) in [
            (None, vec!["less"]),
            (Some("cat"), vec!["cat"]),
            (Some("less -F -X"), vec!["less", "-F", "-X"]),
        ] {
            let command = pager(variable.map(str::to_owned)).unwrap();
            let program = std::iter::once(command.get_program());
            let parts: Vec<_> = program.chain(command.get_args()).collect();
            assert_eq!(parts, started, "{variable:?}");
        }
        assert!(pager(Some(String::new())).is_none());
    }

    /// Pin the regression that 16212fc was authored to prevent: a piped
    /// invocation (where `answer` sets `full = true` for `FilePath`
    /// queries) must still leave `expand` unset here. `compute_expand` only
    /// sees the parsed `cli.full`, never the piped-derived bool — so a
    /// future refactor that conflates the two would have to change this
    /// function's signature, making the violation visible.
    #[test]
    fn piped_invocation_does_not_auto_expand() {
        // Simulating: user ran `tilth foo` (no --full) but stdout is piped.
        // `answer` will set `full = true` for downstream FilePath
        // handling, but cli.full stays false. compute_expand must return None.
        let cli_full = false; // user did NOT pass --full
        assert_eq!(compute_expand(None, cli_full), None);
    }

    /// A sink that fails after `room` bytes, or on flush.
    struct FullSink {
        room: usize,
        fail_flush: bool,
    }

    impl Write for FullSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.room == 0 {
                return Err(io::ErrorKind::StorageFull.into());
            }
            let n = buf.len().min(self.room);
            self.room -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                return Err(io::ErrorKind::StorageFull.into());
            }
            Ok(())
        }
    }

    /// A failure in the body, the trailing newline or the flush reaches the
    /// caller, so `write_stdout` can report it instead of exiting 0 on a
    /// truncated response.
    #[test]
    fn write_output_returns_every_write_failure() {
        for (room, fail_flush) in [(0, false), (2, false), (4, false), (usize::MAX, true)] {
            let mut sink = FullSink { room, fail_flush };
            let err = write_output(&mut sink, "body").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::StorageFull, "room {room}");
        }
    }

    #[test]
    fn write_output_ends_with_exactly_one_newline() {
        for output in ["body", "body\n"] {
            let mut bytes = Vec::new();
            write_output(&mut bytes, output).unwrap();
            assert_eq!(bytes, b"body\n");
        }
    }

    /// #515: a mode that takes only a directory refuses a file `--scope`,
    /// naming the directory.
    #[test]
    fn cli_dir_takes_a_directory_and_refuses_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = tilth_core::program::canonical::path(dir.path()).unwrap();
        let file = dir.path().join("x.py");
        std::fs::write(&file, "").unwrap();
        assert_eq!(
            cli_dir(dir.path(), "why", WalkConfig::default()),
            Ok(canonical)
        );
        assert_eq!(
            cli_dir(&file, "why", WalkConfig::default()),
            Err(ScopeError::IsFile {
                scope: file,
                role: "why",
            })
        );
    }
}
