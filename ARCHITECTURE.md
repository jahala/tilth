# Tilth — architectural review

This document walks a reader unfamiliar with the source through tilth's
subsystems, data flow, key types, and extension points. The intent is
to capture the *durable* shape — the type alphabet, dispatch flow, and
extension seams — not file sizes or specific commits, which decay
faster than they can be re-checked.

Tilth is a Rust binary that exposes two surfaces: a CLI (`tilth`) and
an MCP server (`tilth --mcp`). Both speak to the same core: a query
classifier, a tree-sitter-driven search engine, a smart file reader,
and supporting subsystems for diff, edit, blast-radius analysis, and
codebase mapping. There's also an `install/` that writes MCP-host
configs, and an npm wrapper that fetches a prebuilt binary on
`npm install`.

The repository is a Cargo workspace of two crates:

- **`crates/tilth-core`** is the parsing substrate as a library:
  language detection and the per-language spec table, tree-sitter
  outline entries, test structure, import resolution, the shared
  directory walker, call sites, callees, enclosing scopes, file-level
  dependency analysis, the bloom pre-filter, the outline cache, and
  the error type. It returns data and renders nothing.
- **The root package, `tilth`,** is the binary: CLI, MCP server, and
  everything that turns that data into text (outlines, search results,
  caller buckets, deps reports, grok bundles, diffs) plus symbol
  search, ranking, editing and install.

The line between them is data versus rendering, so a change to what a
tool prints stays in the binary. Other crates depend on `tilth-core`,
so the items re-exported at its root are a public API, pinned by
`crates/tilth-core/tests/api.rs`. Its modules are private. What the
binary uses beyond that API is named item by item in one hidden module,
`tilth_core::program`, which carries no promise to anyone else, so the
compiler reports a function in the library that nothing uses. The two
crates share one version; `release.yml` publishes `tilth-core` first.

The single most useful function for orienting yourself is
`search::answer`: every search, from the CLI or over MCP, funnels
through it. A CLI query enters at `lib.rs::run`, which classifies it
and reads, lists or searches; an MCP search enters at
`mcp/tools/search.rs::tool_search`.

## Layout map

```
crates/tilth-core/src/
├── lib.rs           The public API: re-exports at the crate root
├── program.rs      What the binary uses beyond that API, item by item
├── types.rs         Shared types, plain data: Lang, FileType, OutlineEntry,
│                    OutlineKind, TestEntry, TestKind
├── error.rs         TilthError, what the library itself raises: a query
│                    it cannot use, a file it cannot read
├── cache.rs         OutlineCache: per file, the parse (Parsed), the
│                    outline (Outline) and the text outlines made of
│                    one text, kept until the file holds another
├── fingerprint.rs   Fingerprint: a text's length and hash, by which a
│                    cache tells whether an entry is of the text asked
│                    about
├── canonical.rs     canonical::path, the one way a path is resolved on
│                    disk: on Windows it spells `\\?\C:\…` as `C:\…`
│                    wherever that names the same file, so git can open
│                    it and it prints as a path Windows takes back.
│                    normalize_path collapses `.` and `..` by the text
│                    alone
├── lines.rs         LineRange: the lines from a first to a last, from 1,
│                    both included. line_of, lines_of and lines_between
│                    make one of a node or two points; no other file
│                    turns a row into a line
│                    (tests/structure/lines.rs)
├── parser.rs        The one parser: a text and a grammar give a tree,
│                    bounded by the work it does and the levels of its
│                    tree (clippy.toml forbids tree_sitter::Parser::new
│                    elsewhere)
├── parsed.rs        Parsed, a text with its language and its tree;
│                    Parsed::new is the one door to a parse of code
├── outline.rs       Outline: what a file declares, imports and tests.
│                    node_to_entry builds an entry from what
│                    lang/definitions.rs says a node defines
├── markdown.rs      Markdown: the headings of a text, each with its
│                    level, text and the lines of its section, and how
│                    many fenced code blocks it has
├── bloom.rs         BloomFilterCache: a Bloom filter of each file's names,
│                    for a fast "may this file hold the name?"
├── conflict.rs      Merge conflicts in a text: the one place their
│                    markers are recognised, and the ranges a parse
│                    reads without them
├── data/            DataOutline: the keys and list items of a JSON, YAML
│   │                or TOML text, each with its lines
│   ├── mod.rs           The types, and what the formats share
│   ├── json.rs          What each grammar's tree says of keys, items
│   ├── yaml.rs          and documents; yaml.rs reads past the lines
│   └── toml.rs          its grammar stops at
├── imports/         Imports as data. Never asks which language it reads:
│   │                each language's ImportRules answers
│   ├── mod.rs           extract_imports: the walk over a file's import
│   │                    statements, one Import per module named, with
│   │                    its bindings; import lines
│   └── resolve.rs       From references to the files and packages
│                        (Unit) they name
├── manifests.rs     Manifests: the go.mod, Cargo workspace manifests,
│                    gemspecs and Gemfile import resolution reads, each
│                    found and read once per value; a workspace's members
├── test_structure.rs test_entries: the suites and cases of a test file
├── source.rs        OpenFile, the one way tilth opens a file to read
│                    it; into_text, the one rule for text and binary
│                    (is_binary);
│                    read_source: reads a file's text for parsing or
│                    search without its byte-order mark; MAX_FILE_SIZE,
│                    the one size limit every parse shares; SKIP_DIRS,
│                    the directories no walk enters; LineBlocks,
│                    the streamed text that text and regex search read
├── shown.rs         shown::path, the one way a path becomes text: prints
│                    `/` between components on every platform, and quotes
│                    and escapes a name holding a control character, so
│                    it cannot end its line and forge a result line.
│                    The binary's renderers and every error share it
│
├── search/          Cross-file queries
│   ├── walk.rs          Walker and ignore policy (WalkConfig, .tilthignore,
│   │                    gitignore switch, glob filter, the Cancel flag
│   │                    that stops a walk)
│   ├── callers.rs       find_callers_batch: call sites of N symbols in one walk
│   ├── callees.rs       Tie the calls inside a definition to what they
│   │                    can mean
│   ├── callee_query.rs  Per-language tree-sitter call-expression queries,
│   │                    shared by callers and callees
│   ├── deps/            mod.rs: analyze_deps → DepsResult; offers.rs: the
│   │                    names a file offers, and which are searched for;
│   │                    dependents.rs: who uses them, and by what tie;
│   │                    importers.rs:
│   │                    the files that import the target, itself or
│   │                    through what others pass on; names.rs: what
│   │                    the names in a file mean of the target; taken.rs:
│   │                    what a file takes from what it imports, asked by
│   │                    callees too; bound.rs: whether a file gives a name
│   │                    a meaning of its own, asked by leads too;
│   │                    definers.rs: how many other files define a name
│   ├── leads.rs         find_callers: call sites of N symbols, each with
│   │                    where the imports of its file lead it
│   ├── bloom_walk.rs    Shared walker preamble (size gating, bloom
│   │                    filter) factored out of callers/callees
│   ├── siblings.rs      resolve_siblings: the members of its type a
│   │                    definition reaches through self, this or its
│   │                    Go receiver
│   └── scope.rs         `enclosing_definition_at` — walks up the AST
│                        from a match to find the enclosing
│                        definition, used by both `callers` annotation and
│                        the search-time `[in foo]` suffix; Caller,
│                        the scope a call sits in
│
└── lang/            Language detection + tree-sitter wrapper, and all that
    │                is true of one language alone
    ├── mod.rs           What a path, a name or a text says of a language:
    │                    detect_file_type, outline_language (its grammar),
    │                    is_test_file, package_root
    ├── table.rs         spec, the one dispatch from a Lang to its LangSpec
    ├── <lang>.rs        One LangSpec per language, or `<lang>/` where its
    │                    import rules have a file of their own
    ├── spec.rs          LangSpec, what a language is to tilth, and the
    │                    types of its fields
    ├── entries.rs       header, header_end and doc_comment: what most
    │                    languages' outline entries say of a node, and where
    │                    its header stops and its code starts
    ├── test_calls.rs    called_tests: the describe/it/test calls most
    │                    languages' test files are made of
    ├── definitions.rs   Definitions, the table in which a language says what
    │                    its nodes define; Thing, what a definition is, with
    │                    its label, its weight, its kind of outline entry and
    │                    whether it holds members;
    │                    Reader, who asks
    ├── import_rules.rs  ImportRules, how a language's files name other
    │                    modules, share a package and pass names on, and which
    │                    imports leave the project; Import and the other data its reader
    │                    gives; the node helpers the readers share
    ├── detection.rs     Generated / minified detection
    └── treesitter.rs    extract_definition_name, bound_parts (the names in a
                         pattern), one_line (a node's text without its
                         comments), the kinds that wrap definitions,
                         compiled_query (the compiled-`Query` cache)

src/
├── lib.rs           Public API: run (classify a CLI query, then read,
│                    list or search)
├── main.rs          CLI binary (clap parser → lib calls or mcp::run)
├── scope.rs         Scope (a directory or one file) and the rule each
│                    door resolves it by: scope::cli, scope::mcp
├── exit.rs          Exit: the exit codes and what each tells a script
├── error.rs         Error: why a read, a search, --deps or grok has no
│                    answer; path_error, the words for a path that is
│                    missing or may not be read
├── config.rs        Config: built once from the environment and the
│                    flags, then passed down; env_var, the one read of
│                    the environment
├── mcp/             MCP server
│   ├── mod.rs           run(): the loop over stdin; the instructions
│   ├── message.rs       Request, Response: what goes over the wire
│   ├── connection.rs    Connection: one client's session, message by
│   │                    message
│   ├── roots.rs         The project root a client names, and the one of a
│   │                    server without
│   ├── calls.rs         One tool call: its time limit, dispatch_tool, and
│   │                    the Services every call shares
│   └── tools/           One tool_* per tool; the schemas
│                        (definitions.rs); argument reading (args.rs);
│                        unknown argument names (unknown.rs)
├── list/            Which files are here: tilth_list's tree and the
│   │                CLI's flat list of a glob query, from one walk
│   ├── mod.rs           Request, Ask; list() walks once into an answer
│   │                    (Tree, Map or Files)
│   ├── fit.rs           Cuts either answer to its budget
│   └── print.rs         Writes the tree and the flat list; reads no
│                        file (a test in it holds that)
├── timeout.rs       Per-request time limit: worker thread, bounded
│                    channel, walk cancel on expiry, abandoned-thread cap
├── classify.rs      CLI query string → Classified (precedence ladder)
├── types.rs         Binary types: ViewMode, Hit, HitKind,
│                    SearchResult, FacetKind, FacetTotals
├── anchor.rs        Anchor: a line by its number and a hash of its text
├── format.rs        Output headers, line numbering, the wording several
│                    tools print
├── folders.rs       Holds: what a folder's name says of the files below
│                    it, for a search's ranking and the overview
├── strip.rs         Which lines of a source text are noise: plain
│                    comments, debug logs, repeated blank lines
├── blast.rs         The callers an edit may have broken
├── git.rs           The one git runner: Git, GitError
├── fit.rs           What every fit shares: DEFAULT_BUDGET, fits, the
│                    left-out line, prefix, longest, fair_share
│
├── install/         `tilth install`: adds tilth to a host's own config
│   ├── mod.rs           run(): one read, one write
│   ├── hosts.rs         The 23 hosts, a row each: where its config is and
│   │                    the key its servers are under
│   └── config.rs        tilth's entry in a JSON or TOML text, the rest of
│                        it kept as its owner wrote it; no reads
│
├── overview/        The project fingerprint that opens an MCP session
│   ├── mod.rs           fingerprint(): its lines, one function each, and
│   │                    the deadline they share
│   ├── sample.rs        The walks: how many source files, and a sample of
│   │                    the top that says where they are
│   └── manifest.rs      What the project's manifest says of it
│
├── write/           File writes (`tilth_write`)
│   ├── mod.rs           Request; write() does every read and write into a
│   │                    Report, an Outcome per file
│   ├── direct.rs        Overwrite and append
│   ├── edit.rs          Hash-anchored line edits, and a call's batch of
│   │                    them
│   ├── parse_check.rs   The ERROR/MISSING nodes an edit introduced
│   ├── place.rs         Where a path lands (Place), whether the call may
│   │                    write there (Boundary) and names it once
│   │                    (Named); the warning for a write in another
│   │                    worktree
│   └── print.rs         Writes a Report to its budget; reads nothing (a
│                        test in it holds that)
│
├── search/          Search engine
│   ├── mod.rs           Query, Find and answer(): dispatch, several
│   │                    names in sections, the token footer
│   ├── answer.rs        The answer as data: Part, Layout, Facet,
│   │                    Entry, Section, Body, Fence; Callers,
│   │                    CallerPart, CallSites, Site, CallerBody,
│   │                    Impact
│   ├── enrich.rs        Every read an answer needs past the search:
│   │                    scopes, bodies, callees, siblings, sections,
│   │                    the file overview
│   ├── print.rs         Writes an answer, callers included; reads no
│   │                    file (a test in it holds that)
│   ├── locations.rs     Where every match is, for an answer that does not
│   │                    show them all: the form its list takes
│   ├── fit.rs           Cuts an answer to a budget: every part's steps
│   │                    in one order, taken until one does not fit
│   ├── symbol/          Symbol search: the walk, the usages and the
│   │   │                counts
│   │   └── definitions.rs  What in one file defines a name: the tree's
│   │                    declarations, or a Markdown text's headings
│   ├── content.rs       Literal content search (ripgrep internals)
│   ├── rank.rs          Hit scoring: definition weight, boosts, penalties
│   ├── shape.rs         What a query's text looks like: a name, a list
│   │                    of names, or a pattern
│   ├── facets.rs        Group matches into definitions /
│   │                    implementations / tests / usages_local /
│   │                    usages_cross
│   ├── truncate.rs      Diverse-line selection inside long expanded bodies
│   ├── window.rs        A long line as a window around its first hit
│   └── callers.rs       Caller search (`tilth_search kind:callers`)
│                        up to its answer: ranking, each expanded
│                        caller's source, the 2nd hop
│
├── read/            Read engine
│   ├── mod.rs           Request (One, Batch; Show, View); answer()
│   │                    reads each file once into a FileAnswer; read()
│   │                    is answer() then print()
│   ├── answer.rs        The answer as data: FileAnswer (Head, Body),
│   │                    Batch, Related
│   ├── print.rs         Writes an Answer to its budget; reads nothing
│   │                    (a test in it holds that)
│   ├── fit.rs           Cuts what a read prints of one file to its
│   │                    budget: a text by its lines, naming those left
│   │                    out, an outline or a listing by its rows
│   ├── file.rs          One file whole or as its outline: by its header,
│   │                    by its first and last lines, or by its text
│   ├── views.rs         The signature and stripped views, as answers
│   ├── sections.rs      Lines of a file, by ranges or headings
│   ├── headings.rs      The lines a heading names, and the headings
│   │                    closest to one that names none
│   ├── open.rs          What stands at a path: a file with lines, a
│   │                    directory's entries, or nothing to show
│   ├── related.rs       The local files a file imports, for the hint
│   ├── size.rs          Whether a file shows whole or as its outline
│   ├── stream.rs        A file's bytes in pieces: line count and UTF-8
│   │                    check
│   ├── ends.rs          A text's first and last lines and line count,
│   │                    from memory or a stream
│   └── outline/
│       ├── mod.rs       Dispatch by FileType
│       ├── code.rs      Tree-sitter outline for code, tests included
│       ├── markdown.rs  A Markdown text's headings as rows
│       ├── data.rs      A DataOutline as rows, cut level by level
│       ├── tabular.rs   CSV/TSV head/tail + column count
│       └── fallback.rs  Last-resort head/tail
│
├── deps/            File-level deps (`tilth_deps`, `--deps`)
│   ├── mod.rs           Request; answer() runs analyze_deps and resolves
│   │                    the scope into an Answer; deps() is answer()
│   │                    then print::print()
│   └── print.rs         Writes an Answer to its budget; reads nothing
│                        (a test in it holds that)
│
├── grok/            One-call symbol bundle (`tilth_grok`)
│   ├── mod.rs           Request; answer() resolves the target and does
│   │                    every read into an Answer; grok() is answer()
│   │                    then print::print()
│   ├── answer.rs        The answer as data: Answer and what it holds
│   ├── target.rs        The target's text to its definition and its file
│   ├── calls.rs         Its callers and tests, in one walk
│   ├── fit.rs           Cuts an Answer to its budget
│   └── print.rs         Writes an Answer; reads nothing (a test in it
│                        holds that)
│
└── diff/            Structural diff
    ├── mod.rs           Request, Ask; answer() reads into an Answer; diff() is
    │                    answer() then format::print()
    ├── error.rs         DiffError: why a diff has no answer; Unread: why a
    │                    file of one shows no symbols
    ├── sides.rs         Source, the two sides it compares, the patch git makes
    │                    of them, and what each side holds of a file
    ├── parse.rs         Parse unified diff text → FileDiff structs
    ├── gaps.rs          What a view leaves out between two of its lines:
    │                    shown if short, else counted
    ├── change.rs        What changed, as data: FileOverlay, SymbolChange
    ├── symbols.rs       The symbols of one side of a file, and the hashes that
    │                    say when two are the same
    ├── matching.rs      Which symbol of the old side became which of the new
    ├── overlay.rs       FileDiff + its two sides → the FileOverlay of one file
    ├── untracked.rs     The files git does not track, as added ones
    ├── moves.rs         Symbols that went from one file to another
    ├── scope.rs         Which files and which function a scope names
    ├── warnings.rs      A signature changed in several files; the callers of
    │                    each that changed
    ├── conflicts.rs     The merge conflicts in a file
    ├── log.rs           A diff for each commit of a range
    ├── answer.rs        The answer as data
    ├── format.rs        Answer → human-readable output; reads nothing (a
    │                    test in it holds that)
    └── fit.rs           Cuts that output to a budget: the order its items
                         are kept in
```

## The order of the modules (`tests/structure/layers.rs`)

A module uses only the modules below it, and the modules of one line do
not use each other. The orders are data in `tests/structure/layers.rs`.

The program's is `PROGRAM`, with the reason for each line beside it: what
tilth says and measures with, then the cut of an answer, then the tools,
then the doors.

So a tool can be read, tested and changed with what lies below it in
mind and nothing else. What two tools share goes below both: wording to
`format`, a cut to `fit`. What needs two tools goes above both, as
`blast` does with `diff` and `search`.

Two of its folders have an order of their own. In `diff` (`DIFF`) the two
sides, the patch and `change`, which says what became of a file and its symbols,
come first. What tells of the changes (`warnings`, `answer`, `scope`,
`format`) stands on `change` and below what finds them (`symbols`,
`matching`, `overlay`, `moves`), so no wording can depend on how a change
was found. `log`, a diff for each commit, is above them all.

In `read` (`READ`) the rules about bytes, sizes and budgets come first, then
what an outline is made of. `answer`, what a read holds of its files, and
`print` stand on those and below all that opens a file (`open`, `related`,
`file`, `sections`, `views`), so the printing cannot depend on the reading.

The library's is `LIBRARY`, from the bottom up:

1. `lines`: a range of lines, and the step from a tree's rows to lines.
2. `types`, `canonical`, `shown`, `conflict`, `fingerprint`: plain data, and
   rules about a path or a text.
3. `error`, `source`: what fails, and how a file is read.
4. `parser`: a grammar and a text give a tree. It knows no language.
5. `data`: the keys and items of a data file. It knows no language either.
6. `manifests`: what a project's manifests say, which import rules read.
7. `lang`: what is true of each language, and the table that finds it.
8. `parsed`: a text with its language and its tree.
9. `test_structure`, `imports`, `index`: one question each about one file.
10. `outline`: the entries, the imports and the tests of a file together.
11. `cache`: the parses and outlines kept between questions.
12. `search`: the questions asked across files.
13. `program`: the list of what the binary uses beyond the API.

Two of its folders have an order of their own. In `lang` (`LANG`) the shared
pieces come first, then `spec`, which is made of them, then the languages,
then `table`. So no language's file can ask the table, and none reads
another's rules but those that share a family: C++ reads C's, Kotlin
Java's, TypeScript and TSX JavaScript's. In `search` (`SEARCH`) `callers`
builds on `scope` and the walk, `deps` on `callers`, `callees` on the
part of `deps` that says what a file takes from its imports, and `leads` on
all of them.

The test reads each module's production code through its syntax tree,
`use` lines and paths alike. It fails with the file, the line and the
module named, when a path does not go down the order, and when a module
is missing from it. A new module gets its place there.

## Two entry surfaces

Both surfaces produce the same string outputs from the same internals.
The CLI is a thin shell around `lib.rs`; the MCP server is a thicker
shell with its own concurrency model.

### Configuration (`src/config.rs`)

`main` builds one `Config` before it dispatches, from the environment
(`Config::from_env`) and the flags that override it
(`--respect-gitignore`, `--no-overview`). It passes the `Config`, or the
one field a function needs, down as a parameter; the MCP server keeps it
in `Services`. A `tilth_search` or `tilth_list` call's `gitignore`
argument changes the walk settings for that call alone. The field docs on `Config` list each
`TILTH_*` variable and what it does. A value that does not parse falls
back to its default.

`config::env_var` is the only read of the process environment, and
nothing writes it. `clippy.toml` forbids `std::env::var`, `var_os`,
`vars`, `vars_os`, `set_var` and `remove_var` everywhere else. Besides
the `Config`, `env_var` reads the CLI's `PAGER` and `LINES` and the
installer's `APPDATA` on Windows. Those locate things on the host, as
`HOME` does, so they stay at their one use.

The walk settings are `tilth_core::WalkConfig` (threads, gitignore, and
the `Cancel` flag that stops the walk). A walk takes them in a
`tilth_core::Walk`, with the directory it starts from and an optional
glob, so library users set them the same way. The flag is checked in the
shared walker alone: its entry filter refuses every entry once the flag
is set, and `walker`'s `ParallelWalk::collect` makes each visitor quit at its
next entry, since a parallel walk hands its visitors files it queued
before the filter could refuse them. The CLI's walks carry a flag nothing
sets.

`config::launch_dir` is the only read of the working directory, and
nothing changes it: `clippy.toml` forbids `std::env::current_dir`,
`set_current_dir` and `std::path::absolute`. `main` calls it once. The
CLI uses that directory as its root (the overview, the `--deps`
fallback, the diff's checkout), and the relative paths it hands the OS
resolve against the same directory. The MCP server derives its root from
it, keeps the root in `Services`, and passes it to every tool. A missing
root fails a call with one error, `ScopeError::NoServerRoot`, and one too
wide to look through unasked with another, `ScopeError::WideServerRoot`.

### CLI (`src/main.rs`)

A clap `derive`-style parser (`Cli` struct) accepts a free-form `query`
plus flags. `--kind`, `--callers`, `--deps`, `--map` and `--mcp` pick a
mode (clap's group `mode`) and exclude each other; `--edit` needs
`--mcp`, since only the server writes files, `--kind` refuses
`--section`, and `--map` refuses `--expand`, `--section` and `--full`.
The other flags combine (`--full --expand=0` is one combination). Four
subcommands sit alongside the free-form path:

- `tilth install <host>` — delegates to `install::run`.
- `tilth diff [<source>]` — bypasses `lib.rs` entirely: it builds a
  `diff::Request` through `diff::Ask::new`, as `tilth_diff` does, and
  calls `diff::diff` (answer, then print).
- `tilth overview` — prints the project fingerprint that opens an MCP
  session.
- `tilth grok <target>` — builds a `grok::Request`, as `tilth_grok`
  does with its scope note, and calls `grok::grok` (answer, then print).

The default (no-subcommand) mode dispatches into `lib::run` with the
active flags as `lib::Flags` (or `lib::map` for `--map`). `--deps`
builds a `deps::Request`, as `tilth_deps` does, and calls `deps::deps`
(answer, then print). The output is printed
verbatim to stdout. `--json` wraps that same text in a JSON object,
`{"query": ..., "output": ...}`; it carries no structured fields, and
`--map` ignores it. `grok` and `diff` take it too: a diff's `query` is what
it compared, as the first line of its answer names it (`Ask::label`).

`main` parses the arguments and hands them to `run`, which calls one
function per command or mode. What comes back is a `Failure`, or an
`Output`, which says where the text goes: through the pager, to stdout as
it is, or nowhere. `Output::answer` is the one place that wraps in JSON.
Then `print` writes it, and `main` alone reports a failure and returns the
exit code. `Failure` holds the error
of the part that failed, as a type (see [Errors](#errors)), and gives
the words for stderr (its `Display`) and the code (`Failure::exit`).

A code has one meaning, whichever command gives it. `Exit` in `src/exit.rs`
holds the codes and those meanings, and the end of `tilth --help` prints
them; a test compares the README's table with it. Each error type says which
code a failure of it is, in an `exit` method whose `match` has no catch-all
arm: a new variant does not compile until it has one. clap words its own
refusals, and `main` ends them with `Exit::Refused`.

A reader that closes the pipe early ends a run with 0, except for the MCP
server, which exits 1. The tables in `tests/cli_output.rs` hold how each
kind of run ends, and `clippy.toml` forbids `std::process::exit`.

`main.rs` also handles two operational concerns the MCP path doesn't
touch: it detects terminal height via `TIOCGWINSZ` (so paging respects
the actual terminal, not a stale 24-row fallback) and writes shell
completions (`--completions <shell>`) using `clap_complete`.

### MCP server (`src/mcp/`)

Invoked as `tilth --mcp` (or `tilth --mcp --edit` for edit mode). The
binary becomes a JSON-RPC server speaking newline-delimited messages
over stdio. The body is a hand-rolled loop, not a framework.

Startup (`Connection::new`) resolves a project root in priority order:
explicit `--scope` argument > MCP `roots/list` response > nearest
`package_root(cwd)` > `cwd`. The root is a value in `Services`: a call
with no `scope` and no `root` searches it. The process's working directory
never changes. This was added specifically to handle MCP hosts (Codex was
the documented case) that launch tilth with `cwd=/`.

The root of the file system and the user's home folder hold every
project, so neither is one (`scope::Wide`, the one rule; #530). A server
that ends up in one of them, by its launch directory or by the only root
its client offers, keeps it as a `ServerRoot` marked wide, and
`scope::default_dir`, which every tool asks for its default folder,
refuses it at once: a walk of `/` would only end at the call's time
limit. A call that names a folder in `root` or `scope`, wide or not, is
answered, and so is one whose absolute paths are all it needs (a read, a
write, a diff of two files). `--scope` names the folder too, so there any
folder is the default. A manifest in a wide folder makes no package: with
a `package.json` at home, a server started in `~/work` has `~/work` as its
root.

A `--scope` that is not a directory stops the launch with a usage error
naming the close directories (`missing_scope_hint`). When the launch
directory cannot be read and no other root arrives, the server warns on
stderr once it knows none is coming, and each call that needs the root
fails with the words of `ScopeError::NoServerRoot` in its result.

A call's `root` is an absolute path, judged once, where the arguments are
read (`Args::root`). A relative path or scope is placed by it
(`scope::anchor_path`) and refused without one, since the server cannot see
the caller's working directory. `tilth_write` alone then places it in the
server's root, and warns when that is another worktree.

Both doors resolve a scope in `src/scope.rs`, each by its own rule:
`scope::cli` and `scope::mcp`. Per call, a `scope` that does not exist
falls back to the caller's `root`, when the call passes one, with
a warning that carries the same hint (`scope::Fallback`,
which prints itself), so a typo still finds the answer and the next
call can narrow. With no `root` there is no safe directory to
fall back to, so the call fails with that hint. The CLI refuses a
missing `--scope` with that hint instead of answering "0 matches".
A `scope` that names a file resolves to `Scope::File`: search, list,
grok and the CLI's queries walk that file alone, shown relative to its
directory, and the header names the file. A `glob` with a file scope
is refused, since it could only repeat the file or hide it. `tilth_deps`,
`--deps`, `--map` and the server's launch `--scope` take a directory
only and refuse a file, saying what the directory is for.
The hint lists directories for close names only inside the project (the
CLI's working directory or the call's `root`) or a checkout (a `.git` or
package manifest above it); above those, such as at `/` or a mount
point, it names the nearest existing directory and lists nothing. It
lists them with `base_walk_builder` and the caller's `WalkConfig`, three
levels down and at most 10,000 entries, so it never names a directory a
search would skip.

The request loop in `mcp::run` takes each line from a thread that reads
stdin, and a `Connection` parses it as JSON and acts on it. It answers
`initialize`, `tools/call`, `tools/list` and `ping`; anything else returns a
JSON-RPC `method not found` error. The methods worth describing in detail:

- `initialize` — emits `protocolVersion`, capabilities, `serverInfo`,
  and an `instructions` string. The instructions are the
  `SERVER_INSTRUCTIONS` constant, loaded at compile time via
  `include_str!("../../prompts/mcp-base.md")` and rewritten on `fd3de77`
  as a pre-flight gate naming the exact Bash commands and host tools to
  avoid, with concrete `<bad>→<good>` rewrites. When
  `Config::overview` is on (no `TILTH_NO_OVERVIEW`, no `--no-overview`),
  `overview::fingerprint(root, walk, deadline)` is prepended — a project
  summary that stops at a 250 ms deadline and leaves out what it had not
  finished, and names the directory it describes. It describes what the
  server knows at `initialize`: `--scope` when given, else the project
  the server was launched in, when the launch directory is inside a
  checkout (`scope::in_a_checkout`: a `.git` or a package manifest at or
  above it, in a folder that is not `scope::Wide`). Launched outside any
  project, there is no overview, even when the client names a root later.
  No tool result carries it (#437).
- `tools/list` — returns the tool schemas. Each also declares the longest
  answer the host is to show whole (`anthropic/maxResultSizeChars` in its
  `_meta`): without it Claude Code replaces an answer of over 50,000
  characters by a short preview, where the default budget allows 96,000
  bytes (#537).
- `tools/call` — the workhorse. `Connection::answer_call` runs it through
  `calls::call` and opens the result with what changed its root, if
  anything did.

Tool dispatch is routed by name through `dispatch_tool` to
`tool_read` / `tool_search` / `tool_list` / `tool_deps` / `tool_grok` /
`tool_diff` / `tool_write` (the last only in edit mode), each in its
own file under `src/mcp/tools/`.
`tilth_map` is no longer reachable through MCP — its schema is omitted
from `tools/list` and the dispatch stub has been removed. The CLI
still has `tilth --map`; the MCP boundary was retired after testing
showed that agents overused structural maps.

Concurrency: each `tools/call` spawns a worker thread
(`src/timeout.rs`), which sends its answer on a crossbeam `bounded(1)`
channel, and the loop waits for it with `select!` and a deadline. The
default per-tool
timeout is `Config::request_timeout`, 90s unless `TILTH_TIMEOUT` sets it. On timeout, the response
goes back immediately with an `isError: true` payload; the worker thread
is **abandoned** (not joined, not killed) — this is the safest option in
Rust since cancelling a thread mid-tree-sitter-parse is unsound. The
timeout sets the call's `Cancel`, which `dispatch_tool` puts in every
walk the call makes, so its walks stop at their next entry and the thread
ends once the work in hand is done; work that is not a walk (a git
command, one parse) runs to its end. A
`ThreadTracker`, owned by `Services`, counts the abandoned workers
still running: stderr says so once when the count reaches 3, and at 8
(`MAX_ABANDONED_THREADS`) the server refuses new calls until some
finish. `tilth_write` is the exception: a write that has
landed must be reported, so it runs to the end and only its blast-radius
walk is bounded by the time limit (see the per-request thread model
below).

Edit mode (`--edit`) appends an `EDIT_MODE_EXTRA` instruction block
describing `tilth_write` and unlocks the `tilth_write` dispatch arm.

## Query pipeline

Every search, from either door, is one call to `search::answer` with a
`search::Query`: what to find (`Find`), the door it came through, the
walk, the context file, the `full` match cap, how many hits `expand`
shows, and the token budget.
It is the single most useful place to set a breakpoint when learning
the codebase.

```
   CLI: lib::run(query, walk, Flags)        MCP: tool_search(args)
                    │                                │
   --kind, --callers? declared(query)     Kind::find(query) → Find::Symbol
   else classify(query) → Classified             / Text / Regex / Callers
        │             │           │                  │
      Read          Glob       Search(Find)          │
        │             │           │                  │
   read::read    list::list       └──────┬───────────┘
        │             │                  ↓
        │             │          search::answer(&Query)
        │             │          (fitted to the budget)
        ↓             ↓
  each fits and cuts its own budget
```

`answer` dispatches on `Find`: a symbol search of one name or of
several, a text or regex search, callers of one target or of several,
and the CLI's `Guess`. Each door applies its own defaults first: the
CLI shows no source unless `--expand` or `--full` is given, except for
callers and several names, which show two; MCP shows two. With no
budget given, both pass `DEFAULT_BUDGET` for the whole answer. The MCP door
takes the tokens of its scope fallback note off the budget, since the
note prints above the answer.

`Kind` holds the four kinds and the names both doors take for them, and
`Kind::find` makes the `Find` of one. On the command line a declared kind
overrides every guess from the query's shape, with one rule of its own
(`classify::declared`): a regex may stand between slashes, as it does
without a kind, and a search for a name refuses a query written so.

`Find::Guess` is a CLI query of no declared kind, which MCP never
builds. `answer` searches it by a cascade:

- **Word** (`Guess::Word`, a lowercase identifier): a symbol search; if
  it found definitions, accept; otherwise a text search; otherwise any
  usages the symbol search found; otherwise the standard `0 matches`
  result, with a similar-file hint when one exists.
- **Path** (`Guess::Path`, path-shaped but no such file): any symbol
  hit, else a text search (`/x/` is a regex there), else `NotFound`,
  because that query really named a missing path. A text search that
  names a file with a hit past the line bound, or that finds something
  when the query is read as a pattern (below), counts as an answer.
- **Phrase** (`Guess::Phrase`, two to four simple words): an exact
  text search; on no hits, each word escaped into a relaxed regex
  (`a.*b|b.*a` for two words; full OR for 3+). Ranking's
  `multi_word_boost` then does the relevance lifting.

- **File** (`Guess::File`, a file's name that names no file:
  `nosuch.go`, `Makefile`): any symbol hit, else a text search. When both
  find nothing, the answer says that no file has the path, and which
  files below the scope have the name.

`expand` has no part in this: it says how much source an answer shows,
and never what is searched.

A comma list of names follows one rule, `search::Names::parse`, in both
doors and for both symbol and callers searches: the pieces are trimmed,
empty and repeated ones are dropped, and the rest stay in the order
given. One name is searched alone, two to five get a section each, and
six or more are an `InvalidQuery` error. MCP's `kind` says a query is a
list. The CLI must tell a list from text, so `classify` takes a query
as a list only when it has two or more pieces and each is a symbol name
(per `search::shape::is_symbol_name`: an identifier or a `::` path of them).
This gate prevents collisions with regex (`/foo,bar/`) and brace globs
(`*.{rs,ts}`). `--callers` and `--kind symbol` always read their query as
a list. A text search never splits its query. Each name's own header shows that a query
was read as a list; `/TODO, FIXME/` searches for the text.

A text or one-name search that finds nothing tries the query's other
reading (`other_reading`): as a pattern when it holds a sign of one
(`search::shape::has_pattern_sign`: `^use `, `a|b`, `\w`), or as a list when it
is names with commas between them, which only a declared `content` still
holds. That is one more text search over the same walk, so it keeps the
call's scope, glob and `Cancel`. When it finds something, the answer says
in one line how the query was read, how to ask for the other reading in
the words of the caller's `Door`, and how many matches that has; when it
finds nothing, the answer is a bare `0 matches`, or, for a guess of a
file, the line that no file has that path (`OtherReading::File`). The
signs are few because a query pays for the second search whenever it holds one.

A search's answer is data before it is text: `enrich` reads what the
hits show (scopes, bodies, callees, siblings, Markdown sections, the
file overview) into a `Part` per name, and `print` writes it without
touching the disk. A caller search does the same: `callers::answer`
reads each expanded caller's source and walks the 2nd hop into
`Callers`, and `print::callers` writes it. Between the two, `fit` cuts
the answer to the budget, and nothing cuts it after.

Every hit shows the line it matched, at any `expand`: in the source under
its heading, or above it where that source does not hold the line. The
heading says where the hit is. For a definition it names the type or
module that holds it, and for a usage the innermost scope around it.
Consecutive usages share an entry only while they are in one such scope,
told from another of the same name by the line it starts on. `expand`
counts places to show: a usage shows ten lines either side, a second one
within them adds its own to the same fence, and one further away spends
the next slot. Source shows once in an answer. A later definition that
lies in it, or a later call from it, reads `[shown above]`, and a later
usage shows its line alone. What a definition calls and the members it uses
(`Uses`) show once too, under its source or under that pointer. A small file shows whole under the first hit in
it, so its other hits repeat none of it. A fence that leaves lines out holds
no hit but its own.

A part that shows fewer matches than it found holds `Locations`: where
every match is, the shown ones too, a row per file. `locations.rs`
chooses its form before any budget, the first that fits 1,000 tokens:
every location (`src/a.rs:12,40-42`), each file with its count, most
first, or the first of those rows and a line that counts the rest. The
parts of one answer share the 1,000 tokens (`fit::fair_share`), and the
heading says which form it is. It prints after the matches, under a
heading of its own, so it never reads as part of a facet. A definition is
listed at the line of its name, which its heading's range holds.

An answer that fits its budget whole is returned whole. Otherwise each
part orders its steps once: the first hit, then its body, the other
hits in print order and the location list row by row, then the file
overview or second hop and the other bodies. A group gives up its hits
one by one. A hit that prints longer than all the other hits together
waits behind them, and so does a first body longer than all the hits
after the first; one longer than the location list waits behind that
too. The list comes after the hits because no match may give way to it,
and before the overview and the other bodies because it says more in
fewer tokens. A caller search
lists every call site, then the location list, before any caller's
source.

The fit then takes steps across the parts (the names of a several-name
search, the targets of a caller search): each time, of every part's next
step, the one that leaves its part shortest, until the first that does
not fit. Each length is measured by printing the part with the step.
A pointer to a body shown above waits until that body is taken, and its part's other steps go on. The order of
takes does not depend on the budget, so a larger budget keeps every
hit, row and body a smaller one kept. It also keeps every one that
cutting each part alone to an equal share of the budget would keep, but
a pointer whose body is not kept, unless that share holds the part
whole. Every part keeps its header, so below
the headers and left-out lines together the answer is exactly those,
over the budget. The printer writes each header and facet count from
what the cut answer holds, and a cut part ends in one line that counts
what was left out of it.

Every tool says what it left out in the one line `fit::left_out` writes:
what and how much, the budget when that is what cut it, and how to get it.
The budget it names is always the one of the call. A part of an answer has
a `fit::Room`: the tokens it may take, and that budget. So a note above an
answer, or the other files of a batch, takes room and changes no number.
`fit::lines_left_out` is the same line for lines of a file that an answer
shows the lines around of.

## Classification (`src/classify.rs`)

Tilth's "what kind of CLI query is this" decision is a byte-pattern
ladder that returns a `Classified`: a file to `Read`, a `Glob`, or a
`Search` with its `Find`. In priority order:

1. **Slash-wrapped regex** — `/pattern/` with regex metacharacters
   or a space inside, or `/pattern/flags`, whose flags become an inline group
   (`/week/i` is `(?i)week`) and need no metacharacter. Must come
   before glob detection because `[`, `{`, `*` overlap. The metachar
   guard means `/src/` isn't misclassified as regex when it's actually
   a path, and an existing path whose last part spells flags (`/tmp/s`)
   stays a path. An unknown flag is refused (`/week/q`, `/a|b/gi`). Where
   the letters may as well end a path (`/usr/bin`), it is one.
2. **Glob** — contains `*`, `?`, `{`, or `[` and no spaces. The
   no-spaces guard distinguishes real globs from content like
   `import { X }`. A query in this shape that also uses syntax no file
   glob needs (`|`, a leading `^`, `.*` between name characters as in
   `Searcher.*Builder`, a `+` or `{n}` quantifier, a backslash escape)
   is a regex instead (`is_regex_shaped`).
3. **Path** — starts with `./` or `../`, or contains `/` without
   spaces. If the resolved path exists, returns `Read`; otherwise
   `Guess::Path` so the symbol/content cascade still gets a shot.
4. **Dotfile** — starts with `.`; check the filesystem for an exact
   match (catches `.gitignore` etc.).
5. **Pure numeric** — all ASCII digits → text search (HTTP codes,
   error numbers).
6. **Bare filename** — has an extension or is a known
   extensionless-name (README, Makefile, etc.); check the filesystem. One
   that names no file is a `Guess::File` when its type is one tilth knows
   (`is_file_name`), so `Auth.validate` goes on as a symbol.
7. **Identifier vs concept** — starts with letter/underscore/$/@, no
   whitespace. `looks_like_exact_symbol` (case + length heuristics)
   splits a symbol search from a `Guess::Word`.
8. **Multi-word phrase** — 2-4 simple words → `Guess::Phrase`.
9. **List of names** — two or more comma-separated symbol names → a
   symbol search of each; one distinct name is classified alone; six
   or more are refused.

When nothing else matches, the catch-all is a text search (the query
was typed by a user who didn't quote it, but it doesn't look like a
path, glob, identifier, or short concept phrase, so treat it as
literal text). The narrower `Guess::Path` is reserved for queries that
*did* look path-shaped (rule 3) but failed to resolve on disk.

Classification is deliberately syntactic — no regex engine, no fuzzy
matching — so adding a query type means adding a variant and one
rule. The ordering encodes the precedence policy ("globs
before paths," "regex first if metachars present," "filesystem only
checked when the shape suggests a file").

## Search subsystem (`src/search/`, `crates/tilth-core/src/search/`)

The search subsystem is the largest area of code. Symbol search,
content search, ranking, faceting and every formatter live in the
binary's `src/search/`. The cross-file queries that return data live in
`tilth-core`'s `search/`: the walker, call sites, callees, sibling
members, enclosing scopes and dependency analysis. The walker preamble
(size gating + bloom filter) is factored into `bloom_walk.rs` so
all relational paths share it; AST-scope walking is in `scope.rs`; the
call-expression queries live in `callee_query.rs`.

Every tree-sitter `Query` tilth matches with (call sites, callees,
siblings, the Go receiver, import statements) comes from
`lang::treesitter::compiled_query`. It compiles each query on first use
and leaks it, so it hands out a `&'static Query` and the lock covers only
the lookup. Threads in a parallel walk then match side by side. The leak
is one query per grammar and query text, a fixed set.

### Walker and ignore policy (`tilth-core` `search/walk.rs`)

`walker(walk)` builds an `ignore::WalkParallel` with tilth's opinionated
defaults from a `Walk`: the scope, an optional file in it to visit
alone, an optional glob, and the run's `WalkConfig`. A file, like the
scope, is a root the caller named: no ignore file hides it and the glob
does not apply to it. `base_walk_builder(scope, config)` builds the same walker,
without the glob, for the sequential overview and scope-hint walks;
`narrow` leaves entries out of one. `walk_builder(walk)`
is the glob-narrowed builder `walker` runs; a search's basename "File
overview" fallback walks it in order, six levels deep, and the list
bounds it to its `depth` and runs it in parallel through
`ParallelWalk::new`. A parallel walk has one way to give its results:
`ParallelWalk::collect` builds a visitor per thread, gives it each file,
and returns what the visitors found, each with its file, in path order. So
no caller shares a lock between threads to gather the files' results, or
can forget to sort them. A visitor that breaks ends the walk, wherever the
threads are by then. A walk whose answer must not depend on that takes its
files from `rounds`, in path order, and reads each round with `read_each`. What a
caller walk adds up across files (the top N sites of each lead, the
openings of a name) is still merged under a lock as they arrive: a call
site holds its file's text, and only the kept ones may stay in memory.
`clippy.toml` forbids
`ignore::WalkBuilder::new` and `ignore::Walk::new` outside `walk.rs`, so
every walk visits files by the same policy:

- **Always-skipped directories** (`source::SKIP_DIRS`): build artifacts,
  dependency caches, VCS internals — `.git`, `node_modules`, `target`,
  `dist`, `build`, `__pycache__`, `vendor`, `.next`, `.venv`,
  `site-packages`, `.mypy_cache`, etc. ~30 entries.
- **`.tilthignore`** files are always honored, at the scope and above it.
- **`.gitignore`, global gitignore, `.git/info/exclude` and `.ignore`
  files are off by default**, because grep-style queries need to see
  gitignored but locally relevant files (docs, configs, generated code,
  per-engineer agent state). `WalkConfig::respect_gitignore` turns them
  on (`TILTH_RESPECT_GITIGNORE` or `--respect-gitignore`), and the
  `gitignore` argument of a `tilth_search` or `tilth_list` call overrides
  it for that call.
- **Symlinks are followed** (`follow_links(true)`). This is the
  upstream `feat: follow symlinks in all file walkers (#46)` change
  and creates a known duplicate-match problem when a path is reachable
  via multiple symlink chains — see [Open
  threads](#open-architectural-threads).
- **Threads**: `WalkConfig::threads`, from `TILTH_THREADS`, or by
  default `available_parallelism / 2` clamped to `[2, 6]`. `0` lets the
  walker choose. The rayon pool gets the same count.

The glob filter, when present, is parsed by `OverrideBuilder` —
gitignore-style with whitelist, negation (`!`), and brace expansion —
and applied as an entry filter on either gitignore setting. It only
narrows the walk: it never brings back a file or directory that an
ignore file or `SKIP_DIRS` hides. Handing it to the builder's
`overrides` would, because an override whitelist outranks every
ignore file (#381).

### Symbol search (`symbol/`)

1. **`search()`** (`mod.rs`) — top-level entry. One walk via `walker` reads each
   file once (cap: `MAX_FILE_SIZE`), finds its definitions with the right
   per-language extractor and its usages with a word-boundary scan,
   and drops a usage that sits on a definition's line. The walk always
   runs to the end, so the totals are exact and the same query gives
   the same result on every run. Each file is counted in full, by
   facet, and gives the line of each match; only its first N in display
   order are kept whole. The order (`rank::sort`) ends on path and line,
   so it is total, and a match in the overall top N is in its own file's top
   N; the bound loses nothing. `FacetTotals` are summed from the per-file counts,
   and a file that holds the name but was not searched is listed in
   `skipped`, by why: too large, or minified (`Skip`). A file too large
   is always named; a minified one only when nothing was found, since it
   is built from a source elsewhere. `skipped` also lists each side of a
   merge conflict that the parse left out and that defines the name (see
   "Caches and indexes"), which is always named. Returns a `SearchResult`.
2. **What a file defines** (`definitions.rs`):
   - `find_defs_treesitter` walks the tree-sitter tree and picks
     definitions whose name equals the query. What a node defines, and
     under what name, comes from the language's table,
     `spec(lang).defines` (see "What a node defines" below). It holds
     what a language declares without code of its own too: a field of a
     class or struct, a case of a Swift enum, a property or constant a type declares, a C++
     member function declared in its class, a Python or Ruby name
     bound by assignment at module or class level, and a JavaScript
     member set to a function. A declaration defines each name it
     binds: `a` and `b` of `let a = 1, b = 2`, and those a pattern takes a
     value apart into, `const { a, at: b } = pair`. A Python or Ruby
     assignment defines only plain names (in Ruby constants), and a
     name only at its first binding in its scope
     (`treesitter::rebinds`). Fields and properties weigh 70, below the
     functions and types that may share their name. The walk stops
     three nesting levels down, so declarations nested deeper are
     locals. Only real nesting counts: `WRAPPER_KINDS` (`export`,
     decorators, `declare`), namespaces and modules, pass-through nodes
     (`#ifdef`, `extern "C"`, templates, and the `ERROR` around what a
     grammar could not read), a statement at the top of a
     file that defines nothing (`if`, `try`, `with`), and the body of a
     type (`Definitions::is_type`) are free. A
     variable declared in a function body (`Definition::is_local`) is
     never a definition; in Bash only `local`, `declare` and `typeset`
     make one local, and a flag with `g` in it (`-g`, `-gA`) makes it
     global. A wrapper is not a definition of its own; the declaration
     it wraps is. A definition's line is the line of its name, its
     range is the whole declaration, and that opens with the
     decorators or attributes beside it
     (`treesitter::decorators_start`), so its name line is not also a
     usage and an expanded result shows its decorators. A Rust `impl`
     implements the trait its path ends with, `Store` in
     `impl a::Store<u8> for B {}`.
   - A qualified query (`B::run`, `B.run`, `crate::m::B::run`) is split
     by `scope::split_qualified` into an owner and a bare name. Its
     definitions are those of the bare name that
     `scope::names_definition` matches: the query's segments agree,
     from the end, with the definition's owner (`scope::definition_owner`:
     the enclosing type, the type of a Rust `impl`, a Go receiver, the
     class in a C++ out-of-line declarator, or the object a JavaScript
     function is set on) followed by its own name, so
     an Elixir `defmodule MyApp.Accounts` or a Ruby `class Admin::User`
     is found by its full name. `Self`, `self`, `this` and `cls` match
     any owner, and never a definition with none. A top-level definition also matches when the qualifier
     names its module (`scope::names_module`: the file's stem, its
     directory, or a Go package clause), as in `gin.New`. Its usages are
     the qualified text itself, so a call through a receiver (`e.run()`)
     is not one; `UsagesAre::QualifiedName` puts a line under the
     header's usage count that says so and points at callers. When
     nothing matches, the definitions other owners hold come back in
     `other_owners`; grok lists them, and search notes them when one of
     them has an owner.
   - A language without a grammar (Dockerfile, Make) has no definitions:
     every mention there is a usage.
   - `headings_naming` gives a `HitKind::Heading` for each heading of a
     Markdown file that holds the query as a whole word, with the lines
     of its section up to the last that is not blank.
3. **Usage matching** — `matches_in_file` runs a whole-word matcher
   (`word_matcher`) over the same decoded text as the definition pass,
   so a substring is not a hit. Two definitions of one file at the same
   line, range and name are one hit, counted once: a C `typedef struct
   Foo { … } Foo;` is two grammar nodes of one definition. `enrich` labels each usage with its
   enclosing definition via `scope::enclosing_definition_at`. The `Stratum`
   in `rank.rs` puts code defs of any weight above doc-heading defs, so
   the display cap never drops one for a heading.

`tilth_core`'s `Markdown::of` is the one reader of Markdown's grammar.
Outlines, section reads, the headings a missed one is close to, heading
hits and the section a usage is labelled with are each a look through its
list. A `#` in a code block is no heading, and a setext heading (`Title`
over `===`) is not listed: the grammar opens no section at it.

### Content / regex search (`content.rs`, regex paths)

Both layers use the ripgrep crates (`grep-regex`, `grep-searcher`).
Content search escapes the query into a regex literal and runs a
case-sensitive search by default; regex search passes through verbatim
with the `/pattern/` wrapper stripped. Both read a file of any size: it
streams through `tilth_core::program::source::LineBlocks` in blocks of whole
lines (1 MiB, so a smaller file is one block), and the searcher runs on
each block, so a file costs a block of memory per thread. A line longer
than `MAX_LINE_LEN` (500 KB, the parse limit, so no line of a parseable
file is cut) is searched in its first 500 KB, and the renderer shows a
matched line as a 400-character window around its first hit
(`window.rs`). A file whose line search cut a line is checked for a hit
that ends past a line's first 500 KB (`hit_past_bound`: one more
streamed read in 64 KB windows that stops at the first such hit), and
one that holds such a hit is named with the result, beside any matches
it has (``> 1 file holds `q` past the first 500 KB of a line, which a
text search does not read: …``). A match in a
file over the parse limit shows its line only: `enrich` expands a
match, labels the scope around it or outlines a file only within the
limit (`within_parse_limit`). Binary files (a NUL in the first 512
bytes) are skipped at any size. Minified and generated files are
searched like any other. Both paths return a
`SearchResult` with `definitions = 0` and all matches in `usages`. They
do not populate `FacetTotals` (the `Default` zero-value is correct here
because the renderer suppresses facet headers on zero totals).

### Ranking (`rank.rs`)

`sort(matches, query, scope, context, now)` gives each match one
integer score, and lists them by `Stratum`, then score. A hit starts at
ten times its `Hit::weight` (a usage weighs 0, a heading 30, an impl
80); an exact match adds 500, a file under 200 lines 50. A rule that
reads a path reads the part below the scope (`below`), as `is_test_file`
does: the folders above it say where the project is checked out. The
named boosts and penalties add the rest:

- `basename_boost` — files whose basename matches the query rank
  higher.
- `definition_name_boost` — exact-vs-fuzzy match between the
  definition's name (an impl's label) and query.
- `query_intent_boost` — a type's line for a capitalised query, a
  function's for a lowercase one.
- `exported_api_boost` — public/exported defs outrank internals.
- `multi_word_boost` — for relaxed multi-word queries, reward matches
  containing more of the words.
- `Place::penalty` — what a hit loses by what its file is, below.
- `incidental_text_penalty` — the word appearing in a comment but not as
  a symbol.
- `scope_proximity` and `context_proximity` — closer-to-the-edited-file
  matches outrank distant ones (the MCP `context` argument feeds this).
- `recency` — recently-modified files outrank stale ones.

A `Place` is what a path says its file is: whether it is in the tests
(`is_test_file`), and what it `Holds`. That is the first of these that fits:
vendored code (`venv`; the walk skips the other folders of foreign code),
documentation (`docs/`, `docs_src/`, prose), an example (`examples/`,
`samples/`, fixtures, mocks), generated code (a `generated/` folder,
`schema.generated.ts`, `monster_generated.h`), or the project's own code. The
folder names are in `src/folders.rs`, which the overview reads too: its `dirs`
line leaves out each folder named there, tooling included (`scripts/`,
`bench/`), which a search ranks as the project's code. A file in the
tests loses 120, unless the query asks for tests by one of its words
(`asks_for_tests`), and what it holds costs it up to 250.

The score alone does not decide a symbol search. A definition in the
project's own code comes before every one in an example or a test, whatever
they score: what the code only declares weighs 50 and a body 100, and that is
worth more than the 90 an example loses or the 120 of a test. `Stratum` says
so: definitions by their `Place`, then headings, then usages.

### Faceting and truncation (`facets.rs`, `truncate.rs`, `src/strip.rs`)

`facet` partitions the hits into the five `FacetKind`s: definitions,
implementations, tests, usages in the primary definition's package,
other usages. A usage is a test when its file is a test file below the
search's scope (`tilth_core::is_test_file`, the rule ranking, grok
and blast use too) or its line holds a test marker (`#[test]`,
`def test_`, `it("`). "Local" means same package root as the primary
definition (`lang::package_root`). Faceting applies above 5 matches.
It partitions the matches the search kept, so the display cap is the
search's match cap (10, or 100 with `full`), not a limit per facet.
`print::part` renders each facet under its kind's heading. Two
display behaviors worth knowing:

- `FacetTotals` on `SearchResult` lets the renderer print
  `displayed/total` headers (`Definitions (10/24)`).
- No line under a facet counts what it leaves out: the location list
  under them all says where every match is.

`src/strip.rs` ("cognitive load stripping") prunes line-level noise from
expanded source bodies — logging statements, redundant comments,
consecutive blank lines — to fit more useful content in the same
budget. What opens a comment is the language's `line_comment`, which the
ranking asks too. The logging calls and the doc comments it keeps follow each
language's `StripFamily` in `tilth-core`'s `lang/spec.rs` (Rust, Python, Go,
JS/TS, Java/Kotlin/C#, C/C++, Bash).

`truncate.rs` is a separate step: an expanded body over 80 lines keeps
at most 40 of them, chosen for variety and for holding the query
(`select_diverse_lines`).

`window.rs` decides how each printed line of a file looks, in search,
caller search and grok alike. A line of up to `LINE_WIDTH` (400)
characters prints whole. A longer one prints as a window of that width
around its first hit, the hit being what `SearchResult::hits` matches
(the pattern, or the bare name as a word), and ends with the line's
length and the count of further hits:
`…xxx needle xxx… [6011 chars, 2 more matches]`. Of a line cut at
`MAX_LINE_LEN` both are lower bounds, and each says `at least`. A line with no hit, or
a grok body line, shows its start. Cuts fall on grapheme boundaries.

### Relational queries (`callers.rs`, `callees.rs`, `siblings.rs`, `deps/`, `src/blast.rs`)

These produce derived views from the same walker + tree-sitter
machinery:

- **Callers** (`callers.rs`, both crates). `find_callers_batch`
  (`tilth-core`) is the single tree-sitter walk that resolves call sites for any number of target
  symbols (1 to N). `find_callers` (`leads.rs`) is the same walk, and says
  of each site where the imports of its file lead it (see Leads):
  `callers::answer` calls it once with every
  target of the query, and grok, the write's blast radius and the 2nd hop
  with their own set. The walk runs to the end
  unless the caller passes `limits`, a number of call sites per target;
  only the two blast paths do (see Blast). A target that reaches its limit
  is retired: the walk stops looking for it, goes on for the others, and
  ends once every target is retired. Such a walk reads the files in path
  order, `walk::ROUND` at a time, and retires a target only between two
  rounds, so what it counted by then is the same on any number of threads.
  It hands each file's call
  sites, in line order, to a function the caller passes, and returns
  that function's results in path order. Each caller counts there and
  keeps what it shows, merged into a running top N under a total
  order, and of the other sites the line alone, so totals are exact,
  output is the same on every run, and memory stays small on a large
  tree (each `CallerMatch` holds its
  file's text). A capped answer lists where every site is. Code files
  over `MAX_FILE_SIZE` are not parsed; the walk lists the ones whose
  text names a target, and callers, grok and deps name them in a note. Of a
  merge conflict that the grammar cannot read as it stands, one side is
  parsed; a side that was left out and calls a target is an `UnreadSide`,
  named in the same places (`format::unread_calls_notes`). Each caller is annotated with its enclosing scope via
  `scope::walk_to_enclosing_definition` so the user sees
  `[caller: foo]` instead of just a line number. A site's `Caller` is
  `Caller::Definition` with the `SymbolPath` of the nearest enclosing
  definition, a function, a type or a variable, but no variable declared
  in a function (`Definition::is_local`), or `Caller::TopLevel`. A
  `SymbolPath` holds the definition's owner and its name apart and prints
  them as `Service.run` or `Context.reset`; a `Caller` at the top level
  prints as `<top-level>`. Nothing parses that text back: the second hop, grok's
  recursion check and `scope::named_owner` read the parts. A call in
  `const result = target()` inside `outer` sits in `outer`. A caller
  passed back as a target is looked up by its bare name. Each site records the last name it is written through
  (`scope::call_qualifier`: `Engine` in `Engine::run()`, `e` in
  `e.run()`) and the first (`scope::call_head`); among a Rust macro's
  tokens, a call is bare unless a path stands right before it.
  `scope::matched_by_name` says whether its syntax leaves its owner
  open; `self`, `Self`, `this` and `cls` name the owner of the function
  the call sits in. When some site of a qualified target does, the
  header says `By name:`, and that what each call is called on is not
  checked. grok and the
  blast radius apply the same rule with the holder of the definition
  they resolved (`scope::definition_holder_at`): a member's owner, or
  else the names of a top-level definition's module
  (`scope::module_names`: the file's stem, its directory, a Go package
  clause). A top-level definition is called for certain by its bare name
  or through its module, so `c.New()` leaves a `New` of package `m`
  open and `m.New()` does not. grok judges its callers and its tests
  apart, and notes each section. The 2nd hop looks for the bare names of
  these labels, and counts a call only where it can mean one of those
  callers (`Sought::known`): in a language that calls into theirs
  (`LangSpec::calls_into`), and, for a type, written with no value before
  it, as `x.data()` calls a member and never the type `data`. It leaves out a caller that is a variable, which nothing
  calls (`CallerMatch::caller_is_callable`): the call in
  `app = make_app()` runs once, there. A variable whose function holds the
  call is followed, as in `const send = () => target()`. A call names a
  method without its type, so a method name that more than one type defines
  cannot be traced by name;
  `find_callers` finds the sites and those types in one walk
  and one parse. Its sites are counted on one line
  (`__init__: 21 call sites, not attributed (52 types define it)`) and
  left out of the functions affected. When one type defines it, its
  sites are counted, and the affected total ends in `(method calls by
  name)`. When the walk returns empty, a small
  `target_seen_in_scope` helper in the binary does a literal scan so
  `no_callers_message` can distinguish typo from "real symbol with no
  direct callers" (indirect dispatch, dead code, framework
  registration). Each target's part names only the skipped files that hold
  its own name. A target with no call site and such a file gets that note
  and the text search that reads the file, and none of those causes. When
  the second hop's walk did not read all that holds a caller's name, a note
  says so and each of its counts reads `at least`.
- **Leads** (`leads.rs`, `tilth-core`). A call is found by the name it
  calls, and `errors.New()` is no call of the project's `New` when the file
  imports the `errors` of Go's own library. One rule leaves such a call out
  of the callers, the tests, a write's blast radius and the second hop: an
  import of the file binds the first name the call is written through, and
  what it names is neither what is looked for nor anything that can lead to
  it. `Lead` is what the file says of a site: `Open`, `Outside` the project,
  or, where one file's definition is looked for (grok, a write), to
  `Another` file that defines the name, by the rule deps and callees ask
  (`User::reached`). The language's `Outside` says whose module an import
  names that no file was found for: its own library's, or a package that
  the manifests or the walk do not show the project to hold (a folder under
  `vendor`, a `replace`d module, a workspace member). Go, Rust, Python and
  JavaScript's `node:` modules can say so; in any other language each call
  stays.
  - A name the file binds again, as a variable, a parameter or a receiver
    does (`Names` in `deps/bound.rs`), or that an import of every name can
    give, leaves the call open.
    So does a member of an imported value, which can be of any type.
  - Code of the project can give another project's type or module the name:
    a trait's function (`PathBuf::from_engine()`), or a member that is set
    (`flag.Usage = Usage`). `Openings` collects these on the same walk, so
    whether a lead rules a call out is asked when it ends
    (`Leads::lead_away`). A name the project does not define, or a file too
    large to read, keeps the calls. A walk that stopped looking for a name
    cannot tell where such a lead goes (`Leads::is_unknown`), so its lower
    bound counts the open calls alone.
  - What is left out is counted in one line (`format::elsewhere_note`).
- **Callees** (`callees.rs`) — resolve outgoing calls inside a
  definition body. Drives the `-- calls --` footer under each
  expanded match and grok's callees. A call means what its form says
  (`Through`):
  - a bare name or a path is what the file's own scope defines, the
    nearest module first, or what its imports give, by the rule deps
    asks (`User::led` in `deps/taken.rs`). In Go the package's other
    files count as its own. A name passed on by a re-export is followed
    to its definition. Where a language's imports resolve to no file, as
    Java's, only the file itself is in reach.
  - a call on `self`, `this` or the Go receiver is a member of the type
    around it.
  - a call on a value says nothing of the value's type, so it is tied by
    name (`Reach::by_name`) and the row is marked. It is shown when one
    type in reach has the member: a body counts before a declaration,
    and a type the file names before one it does not. The type around
    the call counts only when the code names it. A member of a type with
    a base (`CallForms::bases`, empty for a language whose code writes no
    types for its values) needs the type or its base named too, since
    the other types of that base have the member. What is left out is
    counted.

  Of the definitions one call can mean, one with a body comes before a
  bodiless declaration (an interface or trait method, an abstract
  method, an overload). What a language's calls look like is in its
  `CallForms`.
- **Siblings** (`siblings.rs`, `tilth-core`) — `resolve_siblings`
  lists the members of the expanded definition's own type that it uses
  through `self`, `this` or its Go receiver, methods first: a Rust field
  stands in the `struct` and a Go method beside its type, so it asks each
  definition of the file for its owner. Drives the `-- siblings --` footer,
  which leaves out what `-- calls --` shows.
- **Deps** (`search/deps/` in `tilth-core`, `src/deps/` in the binary) — `analyze_deps` (`tilth-core`)
  is what `tilth_deps` runs. Returns a `DepsResult` with `Uses` (local
  + external) and every dependent in `Used by`. A dependent calls one
  of the file's names, uses one of its types, or imports the file. The
  names of a C or C++ header include those of the functions it only
  declares (`ImportRules::prototypes`), and an include of it ties their
  calls. A file that imports the target is searched for all its names, and
  any other for at most `MAX_EXPORTED_SYMBOLS`, chosen by what
  other files import by name, then names with a body before those an
  interface or a header only declares, and those last that a type in a
  namespace holds, then by length; the rest are named
  in the result. Where uses of types are read, the types come before all.
  To find the importers (`deps/importers.rs`), a walk resolves the imports of
  every file whose text names the file's module, or the file up to its
  first dot (`./types.js` is `types.d.ts`), then follows what those files
  pass on of it to their importers, at any depth. `PassesOn` holds those
  names, each under the name the file gives it. A statement passes on what
  its `Passes` says: Rust's `pub use`, `export … from`, `export * from`,
  and in CommonJS `exports.x = require(…)`,
  `module.exports = { x: require(…).x }`,
  `module.exports = { ...require(…) }` and
  `Object.assign(module.exports, require(…))`. A file also passes on what
  it imports by one statement and exports by a later one
  (`ReExports::exported`: `export { a as b }`, `export default a`,
  `module.exports = { a }`). A Python module passes on every name it
  imports, and a Rust file with modules below it does to those
  (`ReExports::passes_imports`). A file whose exports are the
  module (`module.exports = require(…)`, or TypeScript's
  `export = require(…)`) passes on every importer, as the module does. A
  file that imports a whole module is a dependent only where it writes a
  passed name after the module's (`shop.till`) or takes the module apart
  by it. `FileImports` holds what one file imports, read once for an
  analysis.
  An importer that reaches a name through properties of what it took
  (`n.inner.alpha()`) stays a dependent by name. Python absolute
  imports resolve where Python 3 looks: the importer's directories that
  are not packages, up to the project root, and their `src/`; without a
  root, only the nearest. `from pkg import mod` resolves to the
  submodule `pkg/mod.py` when there is one. A JavaScript or TypeScript
  `require("m")` call of one string literal, at any depth, is an
  import of `m` like an ES `import`, unless the file declares a
  function `require` in a scope around it. A specifier naming a
  JavaScript file that is not there names its TypeScript source, by the
  compiler's rule (`./types.js` is `types.ts`, `.mjs` is `.mts`), and in a
  TypeScript file it does so where both are there. A
  declaration file is found last, and beside a JavaScript file of the same
  name the import names both: the program runs one, the compiler reads the
  other. A Ruby `require`, `load` or `autoload` resolves on the load path
  of the importer's gem (its gemspec's `require_paths`), then on that of
  the nearest `Gemfile` (its `lib` and those of the gems it takes by
  path), then in the `spec` and `test` directories above the importer,
  which test runners add. `require_relative`, and a path with a leading
  dot, start at the importer's directory. A name of the standard library
  is one only when no file of the project has it. A PHP `include` or
  `require` resolves when the statement spells its path out, from
  `__DIR__`, `dirname(…)` or beside the file; a `use` resolves to no file.
  Rust
  imports resolve by the module tree: a bodiless `mod foo;` imports
  `foo.rs` or `foo/mod.rs` (or its `#[path]` file), beside a crate root
  or `mod.rs` and under `x/` for any other `x.rs`, and `self::` and
  `super::` start from the same directories. A crate root is a file Cargo
  finds by its name or that the package's `Cargo.toml` names (`[lib]`,
  `[[bin]]`, `[[test]]`, `[[example]]` and `[[bench]]` `path`), and
  `crate::` starts beside the nearest one above the file, or at the nearest
  `src/`. A path that starts with
  the name of a library of the Cargo workspace (each member's `[lib]`
  name, else its package name with `-` as `_`; a package no workspace
  claims is its own) resolves into that library's module tree, and to
  its root file for a name that is no module. A path that starts at
  `crate`, `self` or `super` and goes on with an item names the file of the
  module it starts at, and one that starts at a module the file declares
  goes into that module. A Go import resolves when
  it names a package of the module the nearest `go.mod` declares: every
  `.go` file of the package's directory but the tests. Where a reader
  sees what a file uses, a Go import is one `Unit::Package`, the
  package's directory, not its files (`Reference::takes`,
  `resolve_units`): `uses_local` holds one `LocalDep` per
  package, with the names the target takes from any of its files.
  `deps/taken.rs` finds those names from what the import binds in the
  file (`Taken`), and never by looking for a file that defines a name of
  the same spelling: a `Binding::Member` is a name itself, a
  `Binding::Source` gives the name written after the module, and a
  `Binding::Glob` gives those top-level names of the file that the target
  uses and does not define. From there a path goes on (`Till::open`) for
  as long as the file defines its next name. A resolver whose import can
  mean a file or a name in one, as Rust's and Python's can, says which
  (`Target::ByName`). A member of a value is left out, as nothing in the
  file says what the value's type is.
  Deps and a read's `Related:` hint show it as `dir/`. A file
  of the target's own package stays a file of its own. One `Manifests`
  per call reads each manifest once. The imports of Java, Kotlin, Scala,
  C#, PHP `use` and Elixir do not resolve to files: they name a type, a
  member or a package. `deps/names.rs` ties them, and the uses of the
  target's types, by name. `Exports` holds what the target defines at its
  top level, each with its package. For each file the caller walk parses,
  `Exports::read` finds each mention of a type's name (or of a name an
  import binds to one) in the text, keeps those the tree has where the
  language's `names_type` says a type can stand, and asks what each means:
  its own definition or type parameter, then the import that binds its
  first part, then the name written out from the root, then the packages
  around it (`Package::around`, the nearest first), then a wildcard
  import. A wildcard import counts only if no nearer package of the file
  has a type of the name, which is known when the walk ends (`Nearer`,
  `Found::settled`). The result is a tie to the target, another thing, which drops
  the call or the use, or nothing said, which leaves a call by name. A use
  is a `Call` of the type's name, once for each scope, and only where no
  call of it is found. The same meanings tie the calls written through a
  type (`Till.open()`), and a bare call an import binds. A C# name that
  nothing in its file ties is by name when any file of the walk has a
  `global using` of the target's namespace, since only a build says which
  files that holds for. In Swift and Ruby every use is by name
  (`Members::Program`), in Ruby but for a file that requires the target.
  `same_package` marks a Go file of the target's directory with the same
  `package` clause, a Java, Kotlin or Scala file that declares the same
  package, and a C# or PHP file in the same namespace. The target can be a file of any kind, as the walk
  needs only its path: one in no language is not read, and has no imports,
  names or package of its own. `importable` says whether what uses the
  target imports it, by an import tilth resolves: not in Java, Kotlin or
  Scala, nor in Ruby and PHP, where a loaded file's names reach every other
  file, nor for a Go test file or a Go file outside a module, nor for a
  C or C++ source file, whose header is what others include (an include
  of the source itself is found all the same). `deps::print` (binary)
  does the human output: each "Used by" section lists the dependents
  an import or the package confirms first, then those found by a name
  alone, by how many other files define it (`Dependent::other_definers`,
  of a file's names the one that the fewest define), fewest first. The
  walk for callers counts them (`deps/definers.rs`): it parses every file
  that spells a name searched for, and so every file that defines one. The
  names to search for are chosen before that walk, so their choice cannot
  ask for the counts. Each `Call` of a dependent has its own `Link`: `Imports` when
  an import of the target, or of a file that re-exports it, binds the
  first name the call is written with (`CallerMatch::head`: `json` in
  `json.API.Marshal()`, the called name in a bare call), or binds every
  name of the target and the call is bare or written through one of the
  target's top-level names, and the file gives that first name no other
  meaning there (`Names::is_own` in `deps/bound.rs`); `SamePackage` in the
  target's package; else `ByName`. A Go call written through another
  package (`os.Open()`) is of no name of the target, and no row. A path from `crate`, `self` or `super` to the target ties
  the call without an import. A Rust module binds its name for a path
  through it (`foo::run()`), never for a bare call, which reaches a
  function, nor for `foo.run()`, where `foo` is a value. A
  Rust name no item declares `pub` (trait members, and the names a
  `pub use` binds, count as `pub`) is not searched in files of another
  Cargo package, the nearest directory above a file with a `Cargo.toml`,
  unless the file declares the target as its module (through `#[path]`).
  A file that a second package compiles through `include!` belongs to
  both, so that package's calls of such names are lost. A file's rows
  follow its callers in line order, one per caller and kind of tie, a
  caller's rows on one line in the order of `Link`; a row says each name
  once, in line order, with its first line where that is not the row's
  and its count of calls past one; it shows its mark
  (`imports it`, `same package`, `by name`) where it differs from the
  row above, and a file whose imports tie none of its calls keeps a bare
  `imports it` line. It lists the first 15 of the first kind and 5 of
  the second, and says how many of each no row shows, and of those by name
  how many use one no other file defines, or else how many other files
  define theirs. Of one dependent it
  lists the first 10 rows, and one more for each kind of tie among the
  rest sums them up, so no name and no tie goes unsaid; of the names used
  from one local import it lists 25. `--full` (`full` on `tilth_deps`)
  lifts every one of these caps. Over its budget (`DEFAULT_BUDGET`
  when none is given, on the CLI too) it keeps the longest prefix that
  fits of one order: the local imports' paths, their symbols, the
  external imports, the "Used by" rows, the test rows. The scope
  warning, the header and the notes on names and files not searched
  print under any budget, and the last line counts what was left out.
  Where the target is not `importable`, it
  lists every dependent found by name, since real ones are among
  them. The header counts the dependents found by a name alone; the
  note that explains them shows only with that count and stays with it
  under any budget. A row is under "Used by (tests)" where its file is a
  test file, or its call or import sits in test code inside the file
  (`Call::in_test`, `ImportLine::in_test`), so one file can have rows in
  both sections. For a target without a grammar and without an
  importer, a note says that only imports were searched. The
  external-dep stdlib heuristic (`is_stdlib`) is per-language;
  module-path validation (`is_valid_module_path`) avoids treating
  relative paths as packages.
- **Blast** (`src/blast.rs`) — symbol-level blast radius, printed after
  an edit-mode write and counted by `tilth_diff --blast`. A write lists
  the callers of each function that existed before it and whose
  signature it changed, or that it removed or renamed (by its old
  name): `touched_symbols` pairs the functions of the text before and
  after as `tilth_diff` does (`match_symbols`). A function new in the
  write has no caller yet, and an edit inside a body breaks none, so
  neither lists any. A write must stay fast on any tree, so both
  walks stop looking for each touched symbol after `BLAST_STOP_AFTER`
  (50) of its call sites, and that symbol's count reads "at least N".
  The allowance is per symbol, so a busy name such as `new` leaves the
  others counted in full, and a symbol with no calls gets no line. In a
  write's blast radius, which counts production callers apart from
  tests, a symbol whose allowance went on test calls alone reads
  "callers not counted". A write's own file is no part of its blast radius, so its
  own calls of a symbol raise that symbol's allowance.
  A symbol whose production callers include one its holder's syntax
  leaves open (see callers above) gets the same `By name:` line
  as caller search and grok, and the calls its imports lead elsewhere
  (see Leads) are counted in the same line. `tilth_diff --blast` counts by
  the same rules, but for tests and calls in the changed files, which it
  counts with the others.

### List (`src/list/`)

Both doors list files through `list::list` with a `list::Request`: the
walk the door resolved and an `Ask`. `Ask::Tree` is `tilth_list`: up
to 20 patterns, a `depth` and a budget (the door makes none
`DEFAULT_BUDGET`; it takes the tokens of its scope fallback note off the
budget). `Ask::Files` is the CLI's glob query: one pattern, and
`--budget`, with the same default. `Ask::Map` is the CLI's `--map`,
which no MCP tool offers: the tree of every file up to four levels down,
where a code file's line also gives the names its outline lists, members
after their holder, with imports and the bindings of a `require` left
out, and says where a side of a merge conflict holds more. A line shows 80
characters of names and counts the rest. A map has
no default budget. One parallel walk serves all three: it bounds
itself by `depth`, matches each file's name and its path from the scope
against the patterns, and returns the matches in path order with every
extension it saw. The tree's answer holds every match with its size, and
the folders that lead to them, level by level; the flat list's holds the first 20 with their previews (size, and
whether the file is binary by content, read while answering) and the
count of all. The printers in `print.rs` read nothing.

An answer over its budget is cut in `fit.rs` to the longest prefix of its
steps that fits (`fit::prefix`). The tree's steps go level by level, and
within a level folders before files: a folder's line sums up all that is
below it, so a hidden folder hides more than a hidden file. Each entry
prints under its folder in tree order, whenever it was taken. A folder
that shows only some of its own entries counts the others, and the last
line counts every file and folder not shown. The flat list's steps are
its files in path order, and its header and last line count from what was
kept. The tree's root line, the flat list's header, the line saying
nothing matched and the last line print under any budget. The token
estimate comes from `estimate_tokens(byte_len)` — `bytes / 4` ceiling division.

### Grok (`src/grok/`)

Two limits shape a grok answer. The caps (`GrokCaps`, which `full`
raises) decide what the `Answer` holds of each section and of the body,
whose `Body` keeps the first two thirds and last third of its lines. The
budget then decides what of that prints: `fit.rs` orders it once and keeps
the longest prefix that fits. First comes one row of each section
(callers, callees, tests, siblings), then the body's lines, taken from
both ends in the same proportion, then the delegate body's, then the other
rows in turn. The order leans to the body because a grok is asked for to
understand a definition, and its body is most of that.

The header, the notes, the signature, the doc line and each section's
heading print under any budget. A heading, a "... and 3 more" line and a
body's elision count everything they do not show. The last line counts
what the budget left out, which a larger `budget` shows, apart from what
the caps did, which `full` raises.

A row of the tests section is a test, with the line of its first call and
how many calls it makes (`×3`), so the cap counts tests. The siblings a cap
keeps are those nearest the target, functions first, in the order of the
file. The header names the target as a caller's label does, with the type
that holds it (`Shape.area`). Where nothing calls the target, a symbol search
counts the other lines that use its name, and the callers section says so: a
function handed on as a value has no call to list.

## Read subsystem (`src/read/`)

Both doors build one `read::Request`. `Request::One` reads one file and
shows it as its `Show` says: a `View` (`Auto`, `Full { cap }`,
`Signature`, `Stripped`) with the rule for the related hint, one
`Section`, or several `Sections`. Hash anchors are asked for only where
they change the lines: `Auto`, `Full` and the sections.
`Request::Batch` reads up to 20 files in one `View`. The type cannot
hold a section beside a reshaping view, a hint beside a section, or a
batch beside a section;
the MCP door refuses those calls as it parses them, and the CLI builds
only `One` with `Auto`, `Full` (`--full`, or a piped read) or `Section`.
`read::read` is `answer`, then `print`. `answer` reads each file once
into a `FileAnswer`: its header facts, its `Body` (the text where the
whole file may show, the outline, the line ranges, or why there is
nothing to show); a lone read's answer
adds the local imports the related hint names. `print`
writes it and reads nothing: `read/print.rs` has a test that fails if
it or `read/fit.rs` names a read, another that fails if either takes from
the read module anything but `answer.rs`, `fit.rs`, `size.rs` and `outline/`,
and a test in `src/mcp/pinned_tests/read.rs` prints every kind of
answer again after deleting the tree it was read from. A line range
holds its lines; the printer numbers them or adds their hash anchors.

A view prints as one `print::Printed`: lines of the file (`full`,
`stripped`, `signature`, the ranges), an outline, the whole file or else
another view (its outline, or its start), a directory's listing, or a line
no budget shortens (an empty file, a binary, an error). `Printed::fit` cuts
each to a budget: the longest
prefix that fits, between a head and a last line that print under any
budget, so a larger budget shows every line or entry a smaller one did.
Nothing cuts a read after it.

Lines are a `fit::Text`, a head and blocks of lines that know their numbers
in the file, kept in the order asked (`Text::cut`). The last line names
the lines left out as the argument that reads them, `section "25-131"` or `sections ["25-100", "110-112"]`: the rest of
a range shown in part, and each range after it. A signature view says
from which line on declarations are left out. When the next line would
not show in a read from it on in the budget of the call, the last line
gives a budget that shows it and the lines to read after it. An outline is cut by `outline::shown` (step 9
below) and a listing by whole entries, counting the rest.

A batch over its budget gives each file a fair share (`fit::fair_share`):
small files stay whole, and what they leave is split evenly between the
bigger ones, none under its floor, its head and last line. Under lines of a
file, where the header may be far above, its last line also names the file. The share never shrinks as the budget
grows (a unit test holds it). When not even the floors fit, whole files are
left out from the end and one last line names them, as the `paths` of the
next call; the first file always stays. The files the deadline stopped the
batch before are named in that same line (`Batch::unread`).

A view that would hold nothing of a file is no view of it. That is an
outline or a signature view of nothing but imports
(`outline::lists_entries`), and a stripped view of comments alone. The file
then shows whole where it fits the budget (`[full]`), else from its first
line on (`[start of file]`), cut and closed as any lines are
(`Body::Unoutlined`). A test keeps this for every language and every view.

A small file gets its outline (`FileAnswer::add_outline`) only when the
read, or the batch, does not fit its budget whole, so a small file that fits
is never parsed. `answer_file` (`read/file.rs`) reads a file in up to three
steps, each a function whose type says what it settles and what it leaves:
`by_header` (step 5 below), `by_ends` (step 6) and `by_text` (steps 7 to 9).
The whole order (`full_cap` is `Some(cap)` for a full read and bounds it at
`cap` bytes):

1. `metadata` and open errors → typed `Error::NotFound` /
   `PermissionDenied` / `Io` (`Error::from_io`, one mapping
   for every step and for the edit read), with a `suggest_similar`
   fallback (Levenshtein on directory siblings).
2. **Directory** → `list_directory` (sorted entries, file types).
3. **Empty file, or not a regular file** → header with
   `ViewMode::Empty`. A pipe, socket or device has no fixed contents and
   is not opened. The path's metadata decides this before any open, so
   an empty file shows as empty whatever its section or permissions.
4. **`Show::Section` or `Show::Sections`** → `answer_ranges`.
   Each range is a line range (`"45-89"`), one line number (`"45"`,
   read as `"45-45"`) or a heading address
   (`"## Architecture"`, the first of the text's headings with that level
   and text). The `[section]` header names the lines
   shown and the file's length (`lines 40-89 of 940`, or `3 sections of
   940 lines`), with the token estimate of the lines shown. A
   single-section read has no delimiter; multiple ranges share one
   header followed by per-block `─── lines X-Y ───` delimiters and are
   emitted in user-supplied order — overlap is honored verbatim, no
   coalescing. Returns the verbatim slice regardless of file size.
   Line ranges stream through `LineSelector`, which copies the requested
   lines out of each chunk and only counts the others, to the end of the
   file, for its length. A heading needs the whole text to find its
   lines. An empty file shows as empty, whatever its well-formed ranges; a
   malformed range fails there as on any file. A range that names no lines
   (malformed, a heading the file lacks, a start past the end) is
   `Error::InvalidSection`, which names the argument. A batch read (`paths`) refuses
   `section` and `sections`: a section names lines of one file.
5. **The head decides first.** `detection::read_head` reads the first
   `HEAD_WINDOW` bytes, and `source::is_binary` (null bytes in the first 512),
   the generated markers (`@generated`, `DO NOT EDIT`, …, or a name such
   as `Cargo.lock`) and the minified check (`.min.<ext>`, or for files
   over 100 KB a newline-density heuristic) all look only there. A binary
   file emits just a header; a generated or minified one emits a header
   whose line count is streamed.
6. **Log, CSV or unknown type, outlined.** Past the token threshold, or
   over the cap with `--full`, these views show only a file's first and
   last lines and its line count (`outline::EndsView`). The file streams
   into `ends::EndsCollector`, so only the lines shown are held, each
   once. A file with no more lines than the view shows is then held
   whole by that pass, and goes on to step 7 without a second read. A
   file whose outline saves too little (`outline_saves_enough`) goes on to
   step 7 too, which reads it whole.
7. **Full mode + oversized.** This guards `--full` on huge files. Caps
   at `Config::full_size_cap` (`TILTH_FULL_SIZE_CAP`, 2 MB by default),
   which reaches `answer_file` as its `full_cap` argument; above
   the cap, returns the outline with a banner explaining how to
   override; a file without one shows its first and last lines there. From this step on the file is read whole, up to the length
   its open handle reported.
8. **Below the token threshold or `--full`** → return full content
   (with `anchor::anchored` when the request asks for anchors, the
   text as it is otherwise). Without `--full`, a file over the caller's
   budget shows its outline instead, or its start when it has none.
9. **Otherwise** → `outline::FileOutline::of`, the one choice of outline per
   `FileType`: a code file's rows (`code::Rows`) over the `Outline`
   cached by `OutlineCache::outline`, so a repeated read parses nothing,
   or text for anything else, cached in
   `OutlineCache::text_outline` under its line cap. A test file's suites
   and tests are rows among its entries. A code file with neither shows as
   above. The full view shows instead when the outline at full detail
   saves too little (`outline_saves_enough`). `outline::shown` then shows a code
   outline with docs and signatures while they fit 15% of the file
   (`SHARE_PERCENT`) and the budget, then with names alone, cut to the
   budget by whole entries from the end. Any other outline is cut by
   whole lines. A closing line says what the budget, the share or the cap
   left out and how to read lines with `section`, naming the first entries
   without members when there are any.

Every read opens the file through `tilth_core::program::source::OpenFile`, as
do `read_source`, `source::read` and `source::read_to_string`, which
every parse, search and edit read goes through. Bytes become text by
one rule, `source::into_text`: a NUL byte in the first 512 bytes makes a
file binary, and any other file is text, each sequence that is not
UTF-8 read as U+FFFD. Search, the symbol definition and usage passes,
callers, deps, outlines and reads all follow it, so a Latin-1 file is
searched, parsed and shown, and a binary one is skipped by all of them.
A section read shows any file's lines as asked. The hash-anchored edit
reads strictly (`source::read_to_string`), because it writes the file
back: it refuses a file that is not UTF-8 rather than turn its bytes
into U+FFFD. A read of such a file says so in its header and shows no
anchors. The overwrite and append modes show a file's earlier content by
the one rule in their echo and diff, and never write that text back: an
append adds the call's bytes after the file's own, and an overwrite
writes the call's bytes alone. `clippy.toml` forbids the other decoders
(`str::from_utf8`, `String::from_utf8`, `String::from_utf8_lossy`,
`Read::read_to_string`), the other opens (`File::open`,
`OpenOptions::open`) and `source::read_to_string` elsewhere. On Unix it opens with
`O_NONBLOCK`, checks the handle's own metadata and clears the flag on a
regular file, so a pipe swapped in after the path was checked is still
never read. A pipe, socket or device reads as empty everywhere. The one
read that waits on a pipe is `tilth diff --patch`, which may be handed
one.

The signature and stripped views reshape only code. Any other file,
and an empty or a binary one, gets its default view. A signature view
holds the lines that name a suite or a test too.

The `outline/` submodule dispatches on `FileType` through
`outline::View`, the one mapping from file type to view:

- `code.rs` — `Rows`: a `tilth_core::Outline`'s entries as rows up to
  a cap, formatted as `[start-end] symbol_name signature`. The suites and
  tests that calls name are rows too, each under the entry that holds it.
- `markdown.rs`: a row for each heading of a Markdown text, and a count
  of its fenced code blocks, from `tilth_core`'s `Markdown`.
- `data.rs`: `Rows`, the keys, list items and documents of a JSON, YAML or
  TOML file with their lines, from `tilth_core::DataOutline`. A budget keeps
  them level by level, plain values after the lists and mappings beside
  them, and of each list the first items; a row says how many of its keys
  or items are left out. It takes the share of the file a code outline
  does, but at least 1,000 tokens and at most what a file shown whole may.
  The other `StructuredData` files (XML, INI, `.env`) show their first lines.
- `tabular.rs`: CSV/TSV header + first/last few rows, rendered from
  the text's `Ends`.
- `fallback.rs`: last-resort head/tail and the log view, rendered from
  the text's `Ends`.

A whole-file read of a file large enough to outline (`would_outline`)
gets the related-file hint (`"Related: foo.ts, bar.ts"`) when its
`Related` asks for it. `resolve_related_units` in `read/related.rs`
does the resolution: it returns every local import as a `Unit`: a file,
or the package a Go import names, which the hint shows as its directory
(`binding/`, which a read lists). The hint names the first
`RELATED_HINT_LIMIT` (8) and counts the rest (`and 4 more`). It prints
last, only where it fits under what the read shows, and never under a cut
text, which ends with the call that reads on; the imports are looked up
only where the budget leaves it room (`print::takes_hint`). MCP names paths
as it read them (`Related::AsRead`); the CLI names them relative to its
scope (`Related::RelativeTo`), and gives a full read no hint, since its
output may feed another program.
Callee resolution asks the same rule for what each import gives.

## Data files (`crates/tilth-core/src/data/`)

`DataOutline::of` reads a JSON, YAML or TOML text with its grammar, through
the same parser and bounds as code, and gives its entries: a key, a list
item or a document, with its lines, a short form of its value, and the
entries it holds. `by_path` names each from the top (`jobs.check.steps[2]`).

A `DataFormat` is no `Lang`. A `Lang` has definitions, calls and imports, and
every `Lang` is searched for them, so a YAML key named `run` would become a
definition of `run` in symbol search.

Two grammars need help. YAML's stops at the first line it cannot read and
says nothing of the lines below, so `yaml.rs` takes the text apart at each
`---` and reads a document again without the line that stopped it, up to a
bound of bytes. The JSON grammar gives the pairs of a text whose brackets do
not close without what holds them, so such a text has no entries. The lines
nothing was read from are in `DataOutline::unread`, and a read names them.

A TOML table can be written in several places. Its entry holds them all, and
its lines run from the first part to the last.

## Language layer (`crates/tilth-core/src/lang/`)

`Lang` and `FileType` are carried through the type system so downstream
code never re-detects file kind. What is true of one language is written
in that language's file, and shared code reads it from the table
`lang::table::spec` hands out: it asks what the language answers, never
which language it is. `tests/structure/languages.rs` reads the production
code of both crates and fails, with the file and the line, on a `Lang::X`
outside the languages' own files and that one dispatch, and on a string
that is one of a language's extensions or file names. The test lists
the items that may name a language, with the rule each holds: `Lang::ALL`
and the dispatch itself.

So a new language is its own file and the lines that point at it:

- Add an arm to the `Lang` enum (`tilth-core`'s `types.rs`) and to
  `Lang::ALL` beside it; a test fails to compile until the list holds
  every variant.
- Write `lang/<lang>.rs`, declared in `lang/mod.rs`, with its
  `LangSpec`: extensions and file names (which `detect_file_type`
  reads), whether other languages compile to it, the tree-sitter grammar
  (or `None` to skip outlines), what its nodes define (`Definitions`),
  the callee query with its filter and the keywords that parse as calls,
  what the form of a call says of what it calls (`CallForms`),
  how a member names its own object (`SiblingRules`), what opens a comment
  to the end of a line, its `StripFamily`,
  where its tests are (`TestRules`: the names of test files and of
  folders that hold tests in this language alone, tests inside
  application files, the cases of a test file), how its
  definitions read as outline entries (`EntryRules`: nodes that only
  group definitions, which definitions are entries, the doc comment, the
  signature, and the nodes that hold a definition's code where the
  grammar gives them no `body` field, before which a signature ends), the
  words its outline
  prints (`OutlineWords`), and its `ImportRules`. An answer most
  languages share has a name, as `TestRules::BY_DIRECTORY`,
  `EntryRules::COMMON` and `OutlineWords::COMMON` do.
- List what its nodes define as the rows of its `Definitions`, each a
  node kind of the grammar with the `Thing` it defines ("What a
  node defines" below). Search, the scope of a line and the outline all
  read these rows. Add a source to `tests/definitions/` with a heading for
  each row, and list it in `src/mcp/pinned_tests/definitions.rs`; the
  pinned answer shows what the three say of each line.
- State the import rules in the same file, or in
  `lang/<lang>/imports.rs` where they would bury the table entry.
  `statements` is the query that finds an import statement, the function
  that reads one into `Reference`s, and the node kinds an outline lists
  as imports; `is_external` judges a source by its text, and `source_in`
  finds the module in a statement's text; `resolver` finds the files or
  the package an import names, says which files an import can name, and
  tells which imports leave the project (`Outside`, `None` where nothing
  tells it);
  `module_name` is the name an import gives a file; `package` reads the
  packages whose names the code at a node can use as they stand, and
  says where the files that share one are; `names_type` says whether an
  identifier stands where a type's name can, for a language that names
  another file's types without a path to it; `program_wide` is the word
  before an import that holds for every file; `around` says how an import
  names the module the file is in (`super::`, `from . import`);
  `prototypes` reads the functions a header declares for another file to
  define; `reexports` says how a
  file passes on names it takes; `private_names` are those no other
  build package can name. A part the language lacks is `None`, and
  `ImportRules::NONE` is a language whose imports tilth does not read.
- Add the arm to `lang::table::spec`, and the module to `LANG` in
  `tests/structure/layers.rs`. Every field of a spec must be given, so the
  build fails until each is decided.
- Add the language's rows to the table tests in `imports/mod.rs` and
  `imports/resolve.rs`.

The set today is 19 `Lang` values: Rust, TypeScript, TSX, JavaScript,
Python, Go, Java, Scala, C, C++, Ruby, PHP, Swift, Kotlin, C#, Elixir,
Bash, Dockerfile, Make. Tree-sitter grammars exist for all but
Dockerfile and Make.

`lang::detection` is the heuristic layer:

- `is_generated_by_name`, `is_generated_by_content` — lockfile names
  and `@generated`/`DO NOT EDIT`-style markers (12 variants).
- `is_minified_by_name`, `is_minified_by_content` — naming convention
  - density check.

### What a node defines

Each language lists what its nodes define once, in its `Definitions`
(`lang::definitions`). A `Row` is a node kind and the `Thing` a node of
that kind defines: a function, a class, a field. The name printed in a
label, the ranking weight and the kind of an outline entry follow from the
thing, in one `match` each. So does whether it holds other definitions as
its members (`Thing::holds_members`), which makes it their owner and the
scope their names are in. One thing has one label and one weight in every
language: a function without a body is a `Thing::Signature` and ranks below
the body that implements it, whether a Rust trait, a Java interface or an
Elixir function head declares it. A row whose name is not where
`extract_definition_name` looks has a name reader of its own
(`Row::named`), which also says when a node of its kind defines nothing. A
member without a name goes by its keyword: `subscript` in Swift, `constructor`
in Kotlin, `this` and `operator +` in C#. A
declaration that can bind several names gives its targets, the names and
patterns it declares, and says which part of one is a name (`Row::binding`):
Go's `_` binds nothing, and nor does Python's `self.x = 1` or the `None` in
Scala's `val (a, None) = pair`. `treesitter::bound_parts` takes a pattern
apart, in every language.
Several rows may share a kind. `Row::when` says which of its nodes a row is
for, and a node is of the first row that is for it: a Go `type_spec` is a
struct, an interface or another type by what it holds, a Kotlin
`class_declaration` a class, an interface or an enum by its keyword, and a
Python assignment a field where it stands in a class. Elixir's definitions are all `call` nodes or attributes,
so its table looks one up by the word it starts with, `def` or `@type`
(`Definitions::keyed`).

Three readers ask what a node defines, and all three know the same
definitions. `Reader` says which things each leaves out, in every language.
Symbol search skips an `export`, since the definition it wraps is found by
itself. The scope of a line, which labels usages and callers, skips a field,
since code in its initializer is in the type. The outline skips fields and
puts the definition an `export` wraps in its place. It lists a macro that
takes arguments as a function, and skips C's plain `#define`, most often a
switch or a header's guard (`Thing::Define`).

An answer that does not follow from the thing is a `Difference` in the row it
holds for. A `Weight` of a row's own needs a fact about the language beside
it: Elixir keeps two, since its `defmodule` holds functions as a class does
and its `defstruct` is a macro. A row that keeps a
definition from a reader (`NotInSearch`, `NotInScope`, `NotInOutline`) states
a fact of the language: the name is another row's to define. A Rust `impl`
adds to a type defined elsewhere, a shell's `export X=1` holds the assignment
that defines `X`, and a JavaScript function value is found by the declaration
that binds it, or by the assignment that sets it: `res.send = function () {}`
defines `send`, which `res` owns, and `module.exports = function () {}` defines
no name. What `exports` or `this` holds has the owner around it.

A constructor of Java, C# or C++ has its type's name. It is a
`Thing::Constructor`, a function that ranks below the type, so a call in it
belongs to `Bank.Bank` and a search for `Bank` answers with the class first.
In a C++ class body, `MACRO(x);` parses as a constructor's declaration
does. A name without a type is one only when it is the class's own.

The outline reads with `Definitions::read_or`: `enum { LEFT }` has no name
to be searched by, and is an entry all the same. A declaration is one entry,
named by its targets as written (`a, b`, `{ a, at: b }`), and `binds` holds the
names in them, so `OutlineEntry::names` gives each to who looks one up. What
else an entry says is the outline's, or the language's where languages differ
(`EntryRules`): what a Go group holds is listed beside it, as is what a Kotlin
`companion object`, a C declaration of a variable (`struct bill { ... }
bills[1];`) or the statement around an assignment or a TypeScript `namespace`
does. A doc comment stands above the decorators and the wrapper of what it
documents, and in Elixir it is the `@doc` above it. Python and
Ruby define a name by its first assignment, so a later one is no entry. An
import defines nothing. Its node kinds, or in Elixir and Ruby the words it
starts with, stand in the language's `ImportRules`, since the query there also
matches what no outline lists as an import: a Rust `mod`, a JavaScript
`require`. An `impl` adds to a type and defines no name: its entry holds the
type as `name` and a Rust trait as `implements`, and each reader writes from
the two what it shows, the map `impl Foo` and the diff `impl Display for Foo`.

An outline prints an entry by its signature, which holds the name, so the name
stands once. An entry without one shows a word and its name: `struct Foo`,
`const LIMIT`. The word follows from the `OutlineKind`, and a language has its
own only for a function (`def`, `fun`) and a variable (`let`)
(`OutlineWords::of`); grok's sibling list prints the same one. A signature
over 120 characters is cut in its middle. Where that takes the name, the entry
shows both, on a line each.

A test checks each row's kind against the grammar, since a misspelled one
would match nothing, and another that each row is pinned in
`tests/answers/`.

Beside the table, `WRAPPER_KINDS`, `PASS_THROUGH_KINDS` and `FUNCTION_KINDS`
in `lang::treesitter` say how definitions nest. They hold kinds that define
nothing: a Python `decorated_definition`, C's `#ifdef`, a closure.

`.h` is the one extension two languages share. C's spec claims it and
says when a header is C++ (`by_content`). `detect_file_type` reads it as
C; `detect_file_type_with_content` (and `refine_lang`, for a
caller that already holds the path's language) reads a header that
holds C++ syntax as C++. An `extern "C" { ... }` block alone does not
count: portable C headers guard one for C++ includers. Every site that
parses content uses the content-aware form, including each side of a
structural diff and every outline stored in the shared `OutlineCache`;
the overview's language counts stay path-only.

`lang::package_root(path)` walks up looking for known manifests
(`Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod`, etc.) and is
used by both ranking (`context_proximity`) and faceting
(`is_same_package`). It's also what the MCP server uses at startup to
resolve a project root from its launch directory.

## Caches and indexes

Tilth keeps two pieces of state across calls. Lifetimes are
deliberately scoped — only `OutlineCache` and `BloomFilterCache`
survive between MCP requests. Both are caches of file content, and
neither holds anything about who called or what a call showed.

### `OutlineCache` (`tilth-core` `cache.rs`)

One `DashMap`, keyed by path. An entry holds the fingerprint of one text
of the file, and what was made of that text, each part when it was first
asked for:

- `parsed`: the parse (`Arc<Parsed>`: the text, its `Lang` and its
  `tree_sitter::Tree`, which only `Parsed::new` makes, so a tree is
  always of the text beside it).
- `outline`: what a code file declares (`Arc<Outline>`: its language,
  entries, imports, and test entries for a test file), uncapped: each
  view applies its own cap and detail.
- `text_outlines`: rendered outline strings (`Arc<str>`), by the most
  lines each lists. `text_outline` hands that cap to the function that
  renders the outline, so an outline is found only under the cap that
  shaped it.

**An entry answers only for the text it was made from.** Every method
takes the text its caller holds and compares fingerprints
(`fingerprint.rs`: the length, and a 64-bit hash whose keys are drawn
afresh for each cache). Another text replaces the entry, so nothing made
of two texts is ever held for one file. A file's modification time is no
part of it: `cp -p`, `rsync -t` and `tar -x` change a file and set its
time back. `src/mcp/session_tests.rs` rewrites a project that way and
holds every tool that reads to the answer of a fresh server.

The cache reads no file. A read holds its text already; search reads the
file of each hit it shows, which costs 2 to 6 ms for 100 hits.

An entry stays locked while a part of it is made, so callers that ask for
one cold file at once share one parse, and what makes the part must not
call back into the cache.

Reads fill the cache with the outlines of code, Markdown and data files,
and with the tree of a code file whose imports they hint at. The
first-and-last-lines view of a log, CSV or unknown file is not cached:
a read streams the whole file to count its lines either way, and
collects the view in the same pass. `tilth_search` fills it with the tree
of every file whose matches it shows (for the enclosing scope of each) and
the outline of a file its query names. Callers, grok, deps and
diff do not use it. A parsed tree takes about 30 times its source in memory, so a
235 KB Rust file holds 7 MB. The entries stay within a memory budget,
`CACHE_BUDGET_BYTES` (128 MiB), counted from each text outline's length,
each code outline's source length (its heap measured 0.9 times that) and
each tree's node count. When an entry takes the cache over it, the
cache drops every entry and starts again, the way `BloomFilterCache`
does; a dropped file is parsed again on its next use. The doc comments
on the two constants give the measurements behind them.

The ceiling on `parsed` (`tilth_core::program::source::MAX_FILE_SIZE`,
500 KB) keeps the trees of generated TypeScript bundles or vendored
single-file libraries out of memory: `parsed` parses a larger text and
does not keep the tree. Search asks for no parse of a file above the cap,
and shows only the line of a hit in one. The walkers of symbol search,
callers, grok and deps skip files over the same limit; a skipped file
that contains what the walk looked for is named with the result
(``> 1 file over 500 KB contains `run` and was not searched: …``). An
answer that found nothing (no
match, no call site, no dependent, no caller of a grok) puts that note
right under its header, and a grok whose target only such files hold
fails with `Error::NotSearched`, which carries them. The check (`file_mentions`) looks for
whole identifiers. It streams the file in 64 KB chunks and stops at the
first match, so a multi-gigabyte file in the scope costs a few chunks
of memory whatever its line length. A NUL byte in the first 512 bytes
makes the file binary, which holds nothing. Text and regex search need
no parse, so they have no size limit; their one note is for a line over
`MAX_LINE_LEN` (see Content / regex search). Deps checks a big file for the target's names and its module's name,
which for a package's entry file (`mod.rs`, `index.ts`, `__init__.py`)
is its directory's name. grok names each imported file over the limit
that holds an extern callee's name: those callees may be defined there.
Parsing grows linearly with size, about 0.2 ms per KB for Rust and
Python, so a 1 MB file costs about twice what a 500 KB one does; that
is why the limit stays where it is.

To a grammar, the markers of a merge conflict are errors, and its
recovery can swallow every definition after them (#616). So where a parse
leaves part of a text unread, and the text holds complete conflicts,
`parser::tree` parses it again without the marker lines and the `diff3`
base: with both sides of each conflict, then ours alone, then theirs
alone. It keeps the tree that leaves the fewest bytes unread, the earlier
of equals, and stops at one that leaves none. The parser is given the
ranges to read (`set_included_ranges`) of the text as it stands, so every
node keeps its line and offset, and a body that spans a conflict prints
with its markers. `Parsed::lines` empties the lines left out, so a
signature holds none. Markdown's grammar reads a marker as text and gives
no sign that it was misled, so `Markdown::of` always leaves the markers
and the base out, and lists the headings of both sides.

When both sides cannot be read together, a definition on the side left
out is not found, and its name shows as a usage, so the answer names that
side (#623). The tree holds the ranges it was read from, and
`parser::unread_sides` tells from them which side it left out: it parses
the text once more, with that side in place of the other, and gives the
tree and the side's lines. Only a file with a side left out pays for that
parse. A symbol search keeps the sides that define the name in
`Skipped.unread_sides`, and grok takes them from there, or for a
`path:line` target looks for the definition around the line itself. An
`Outline` holds the sides with more definitions, suites or cases. All
three say it in the same words (``> 1 side of a merge conflict holds a
definition of `run` and was not read: a.rs:7-8``). A side that only uses
the name gets no note: its line is in the search's answer already. A
file's imports are those of both sides (`imports::statements`), as either
can be the one that stays.

Parsing grows linearly on code, but a grammar's error recovery can grow
without limit on broken input: 57 bytes took the Kotlin grammar 37
seconds and 3.9 GB (#584). So every parse, in both crates, goes through
`tilth_core::program::parser::tree`, which counts the parser's work and gives no
tree past a bound. A unit of work is a progress callback (every 100
parse operations) or a chunk of at most 1 KB the lexer reads; the chunks
count because a grammar's scanner can read through the whole text within
one operation. The bound is 1,000 units plus one per 5 bytes: ten times
the most any real file takes per byte (0.02, over the fixture repos and
tilth's own tree), and 45 times the most any file under 1 KB takes. It
counts work, never time, so a file gets the same answer on any machine.
A parse past it costs at most a few hundred milliseconds, and its
callers treat it as a file with no grammar.

The same function gives no tree of more than 1,000 levels. Both crates
walk trees by recursion, and a walk that overflows its stack aborts the
process, which no guard against a panic catches: 1,450 nested Rust
modules, or 2,600 nested `#if`s in C, ended the MCP server (#607). One
bound where every tree is made holds for every walk, those not yet
written included. The deepest of 36,000 files of real code (the fixture
repos, tilth's own tree, and the Rust, JavaScript and Python packages
on one machine) has 742 levels, a match on 733 alternatives; six files
pass 200. A bound of 500 would cost that one file its tree, and one of
2,000 would leave the walk that takes the most stack, about 800 bytes a
level, no room on a thread's 2 MiB. `tests/deep_nesting.rs` runs every
tool on files at the bound in the release profile, so a walk that comes
to take more stack fails there. Checking costs about 2% of the parse.

### `BloomFilterCache` (`tilth-core` `bloom.rs`)

Per-file Bloom filters that answer "does file X contain symbol Y?" in
constant time. Used by `callers.rs` and `callees.rs` to skip files
that can't possibly contain a referenced identifier, before the
expensive tree-sitter parse. Name extraction is a plain scan, fast
enough to run on every cache miss without a tree-sitter pass. It reads
names by each language's `NameRule` in the spec table, the rule its
grammar reads them by (Ruby's `save!`, Python's `größe`), so it never
drops a name a parse would find. It holds every name in the file,
wherever it stands: in code, a string, a comment, a heredoc or a regex
alike. Leaving out the names of strings and comments saved the parse
of files that hold a name only there, but it took a lexer for every
string and comment form of every language, and each form it misread
hid every name after it, and with them real call sites (#467).

This is actively used in the relational-query paths (it's why
`tilth_search kind:callers` doesn't take O(N files) tree-sitter parses
on every query).

A filter answers only for the text it was built from, by the same
fingerprint as `OutlineCache`. The walk has read the file by then, so a
warm check costs one hash of its text, whatever the number of names asked
about.

The filters stay within a memory budget, `CACHE_BUDGET_BYTES`, sized
to hold a callers walk over the cargo registry source (its doc gives the
numbers). When a new filter would take the cache over its budget, it
drops every filter and starts again; a dropped file is checked again
from its content. One lock holds the filters and their byte count
together, so the count is exact.

### No record of what a call showed

The server holds no record of what a call showed, by rule: **a
response leaves something out only when the reader is certain to have
it.** Across calls that is never certain (#434):

- One server process can answer many agents: a chat, the subagents it
  starts, other chats on the same project.
- Some hosts say who is asking (opencode sends its session id in a
  call's `_meta`), but none says what that agent still holds. A context
  loses what it was sent when the host compacts it, clears it or drops
  old tool results, and the server is not told.
- A wrong "shown earlier" costs the agent a round trip to fetch the
  body, or leaves it working without the code. A repeated body costs
  its tokens once.

So the same call gives the same answer, whoever sends it and however
often. A search response dedups within itself only, where the body is
in the text the reader is given: a definition that comes up twice in
one response, or lies in source the response shows already, is printed
once, and the second place reads `[shown above]` (`Source::Above`, from what
the reader has `shown` in `search/enrich.rs`, and `CallerBody::Above` across the names of a caller
search).

Memory across calls could return only for a host that vouches for both
halves: one opaque token per context, which the host changes whenever
that context loses anything. tilth would keep memory per token and none
without one. No host sends such a token today.

## Diff and edit subsystems

These two are separate from the search/read pipeline but share the same
walker and tree-sitter infrastructure. Both are large enough to be
peers of the search subsystem but stay quiet because they sit behind a
single tool each.

### Diff (`src/diff/`)

`tilth_diff` (and the `tilth diff` CLI subcommand) builds one
`diff::Request`: the base, the budget and an `Ask`, which is either
`Changes` (a source, scope, search, blast and expand) or `Log` (a range,
a scope, and `now`, the clock the door read for the commits' ages). Both
doors call `diff::diff` with it, which is `diff::answer` and then
`format::print`. `answer` does every read (git, the working tree, the
callers walk) and returns an `Answer`: `Nothing` (why there is nothing to
show), `Overview`, `File`, `Function` (found, not found or ambiguous),
or `Log`. Warnings are `Warning` values, and merge conflicts sit in each
file's `FileOverlay.conflicts`. `print` takes the answer and a budget and
reads nothing: no file, no git, no clock. A test prints each mode's answer
again after deleting the repository it came from, and another fails if
`format.rs` names a read. The pipeline:

1. **Pick the source** (`Ask::new`, the one place both doors' arguments
   become an `Ask`) — a source, a patch, a log or a file pair, of which
   a call names one at most. A log keeps no search, blast or
   expand: both doors ignore them (#585). `Source` names the changes:
   `Uncommitted` (default), `Staged`, `Rev` (any rev or rev range), `Files(a, b)`
   (file-to-file) or `Patch(path)` (read a `.patch` file). For a git
   source, every git command and working-tree read then runs at the
   repository top (`git rev-parse --show-toplevel`), because git prints
   paths from there. `checkout` picks the repository: the one the base
   (the call's `root`, the server's root, or the CLI's working directory)
   is in, unless the scope lies outside it. Then the scope names
   its own, so a scope in another worktree diffs that worktree.
2. **`run_git_diff`** runs `git diff` with the right args through the
   git runner (or reads the patch file). Before the first commit, `HEAD`
   is the empty tree. A file pair's sides are opened first, and one that
   cannot be read fails as a read of it fails: `git diff --no-index`
   exits 1 for it, the code it gives for files that differ.
3. **`resolve_sides`** decides where each side reads file content from
   (`Side`: a revision, the index, the working tree, or a file pair's
   file or directory). It is the one place that knows what a range
   means: `a..b` compares `a` with `b`, `a...b` compares their merge base
   with `b`, a bare revision compares it with the working tree.
4. **`parse::parse_unified_diff`** turns the raw text into
   `Vec<FileDiff>` — header, hunks, and lines numbered in the old file
   (removed lines) or the new file (the rest). What happened to the file
   (`FileStatus`, and `ModeChange` for its mode) comes from git's own
   header lines, as an empty or binary file has no others. A file starts
   at a `diff --git` line, or, in a patch from `diff -u`, at a
   `--- `/`+++ ` pair that a hunk follows. A patch file with text but no
   file is an error, never "No changes."
5. **`overlay::compute_overlay`** takes both sides of each `FileDiff`
   (`sides::Texts`, which asks one git for all that git holds of up to 256
   files, as starting a git takes longer than reading a file), outlines them (`symbols`) and matches their symbols (`matching`: by
   identity, then by the same text, then by a similar one). Members are
   qualified by their type (`A::run`), so same-named methods stay apart,
   and one whose type was renamed counts as renamed. A rename by a similar text
   says whether the signature changed beside the name, or the body alone.
   The outline's walk gives each symbol with its node, its name's place
   and the end of its header (`outline::Declared`), so nothing is looked up
   again by line or by text. The signature of a function, however its
   grammar declares it, or of a property is its whole header, compared by
   tokens: a re-wrapped header is not a signature change and a change on
   its third line is one. Each changed line goes to the
   innermost changed symbol that holds it, and each context line to the
   innermost symbol of any kind, so an unchanged symbol keeps its own
   context out of sight. Lines no symbol takes, and all lines of a
   non-code file, stay in `other_lines`. `gaps::joined` then makes the
   view of each symbol and of `other_lines`: up to three unchanged lines
   missing between two of its lines are put back from the file, and more,
   or any changed line of another symbol, become a `Gap`, printed as
   `... 4 unchanged lines (L7-10)`. A patch has no file to take lines from,
   so it counts them all. The overlay's `+N/−M` counts
   (`LineCounts`) come from the patch itself; a binary file has none.
   Each side reads the file by the path the patch names on that side; in
   a file pair that path starts at the side's own root. When a side
   cannot be read, the file keeps its lines and has no symbols, and the
   formatters say why (`read_error`). A patch has no side to read,
   which is said only of a file that could have symbols.
6. **Untracked files** (`untracked::untracked`) — a diff whose new side is
   the working tree, uncommitted or from a revision, adds each file git
   neither tracks nor ignores
   (`git ls-files --others --exclude-standard`), as an added file whose
   every line is new; the overview's `git status --untracked-files=all`
   counts the same files. Only those the scope names are taken, the first
   `untracked::CAP` (100) in git's order are read, and the overview says
   how many more it left out. A binary file is named, and a file over the
   read limit (`MAX_FILE_SIZE`) is named and not read. A staged diff and a
   range of revisions have none: neither side holds a file git does not
   track.
7. **`moves::cross_file_matching`** detects symbols moved between
   files, untracked ones included. A deleted and an added symbol of one
   name and kind are a move when their bodies are the same (by structural
   hash), and a move with a change when they are alike by the rule and the
   bound that pair symbols within a file (`matching::similar_text`); else
   they are a deletion and an addition. Bodies choose among several
   candidates, the same before the alike, and only those that fit equally
   well are ambiguous (`[?→]`). An import or an export never moves. Until
   this step a file is an `Unlinked`, which holds the bodies, so an answer
   cannot be made before moves are matched.
8. **Scope** (`scope::ScopeSpec`) — a `--scope` resolves against the base to a
   path from the repository top. A changed file at that path (or at its
   old side's path, as after a rename) gives the file detail; a
   directory gives the overview of the changed files under it; a
   trailing part of a path (`main.rs`) must name one changed file. An existing path with
   no changes says so; anything else is an error. A patch or a file pair
   has no repository top, so an absolute scope there is refused.
9. **`warnings::signature_warnings`** flags a signature changed in several
   files (`Warning::SignatureInMany`), where a symbol that moved counts in
   the file it moved to; untracked files past the cap are
   `Warning::UntrackedLeftOut`.
10. **Search filter** (`keep_search_matches`) — narrows to the symbols
    whose name or lines hold a substring, and to the files whose path does,
    each whole, if `--search` was passed.
11. **Blast radius** (`warnings::compute_blast`) — for each symbol whose signature
    changed, moved, renamed or neither, count its callers, gated on `--blast`
    (`Warning::Blast`, and `Warning::BlastSkipped` for what was not read).
    `Warning::BlastNotCounted` says that the scope's repository is the home
    folder, which is not searched.
12. **Conflict detection** — where the new side is the working tree,
    `conflicts::detect_conflicts` reads each tracked file the answer keeps
    for merge conflicts (`tilth_core::program::conflict::find`), into its
    `FileOverlay.conflicts`. The base text of a `diff3` conflict is on
    neither side.
13. **Print** (`format::print`) — `format_overview` (no scope, or a
    directory), `format_file_detail` (one file) or `format_function_detail`
    (`file:fn`, where `fn` may be qualified as `Type::fn`, looked up while
    answering). `what_happened` says how a file changed, in every heading
    and log line: `+a/−b` always, unless it is binary or was not read, then
    what the counts do not say (new, renamed from, a mode, why it has no
    symbols). `tally` counts files, and symbols by kind of change, in the
    header of an overview and a log, so its numbers add up from the lines
    below, where a move has a line in each of its two files and counts
    once. A moved or renamed symbol names its other end
    (`(from src/a.rs)`, `(to src/b.rs; body, 7→8 lines)`). Only `file:fn` shows a symbol that did not change, when asked for
    it by name. Marker line prefixes are
    `[+]`/`[-]`/`[~]`/`[~:sig]`/`[→]` (renamed)/`[↦]` (moved)/`[?→]`
    (ambiguous). Each builds a `fit::Doc`, a head and
    sections, and `Doc::fit` cuts it to the budget. The steps of every
    mode have one order, that of `fit::Item`: the warnings, the headings
    that name a commit, a file, a conflict or a changed symbol, then the
    lines under them, one of each section before a second of any, and last
    the lines outside symbols. A conflict's step is one line of each of its
    two sides, and both sides print a label and a count, so neither is read
    without the other. The longest prefix that fits is kept, so a larger
    budget keeps all a smaller one kept. The head and
    the last line, which counts by kind what was left out, print under any
    budget. A section cut short counts its rest ("and 3 more"), unless the
    rest is no longer than that count: then the rest prints.
    `--expand N` adds, below the overview's warnings, the file-detail
    section of the first N changed symbols that hold patch lines of their
    own, chosen while answering. The conflicts print last
    (`format::conflict_sections`).

Matching walks hash maps, so `Matching::in_file_order` sorts its result by file
position; the same diff prints the same bytes every run.

`log::log` is a separate pipeline for `Ask::Log` (`--log
HEAD~5..HEAD`) — runs `git log`, then diffs each commit against its first
parent (a root commit against the empty tree) and emits a structural
change list per commit into `Answer::Log`, whose `now` (seconds since
the epoch, from the request's clock) each commit's age counts to. A scope
that no commit of the range touched is judged as one that a diff does not
show (`ScopeSpec::without_a_hit`).

### Write (`src/write/`)

`tilth_write` takes up to 20 files in one call. The door (`tool_write`)
reads every entry once into a `write::Request` before anything is
written; `write::write` then does every read and every write and gives a
`Report`, and `print` turns that into the response. Each file has one of
three modes, and an entry that sets an argument only another mode reads
(`edits` beside an overwrite) is refused as that file's failure: the
caller meant one of the two. An argument that is not given, or is
`overwrite: false`, sets nothing. `MODE_ARGUMENTS` in the door says which
mode reads what. `hash` (the default) applies anchored line edits
through `edit::apply_batch`. `overwrite` writes the whole file and is create-only unless the entry
passes `overwrite: true`; the replacement goes through a sibling temp
file and a rename, and a file that already holds the content byte for
byte is not written: the file reports `unchanged`, as a hash edit that
changes nothing does. `append` adds to the end, and its echo is numbered
from the text read before it.

`place.rs` works out where a path lands, and every later step uses its
answer. It resolves the path name by name, so `..` after a link is the
folder above the link's target, and a name that is not there is taken
back by the `..` after it: `gone/../x.txt` is `x.txt`. (Windows cancels
`..` by the names alone, so there the names are cancelled first.) A write
in any mode must land inside the call's write boundary: its `scope`, else
its `root`, else the server's root. `Boundary::admit` alone makes a
`Place`, which every write takes, so no write misses the check. A hash
edit goes to the file a link points to. On Unix `overwrite` and `append`
refuse a link (`O_NOFOLLOW`, in `direct.rs`). When entries name one file,
however each spells it, all of them fail and the call's other files are
written (`Named`).

Overwrites and appends land first, in the order of the call, each
resolved and checked when its turn comes, since an earlier one can make
the folder a later path goes through; the hash edits follow. One file's
failure does not stop the others. The call is an error (`isError: true`)
when every file failed, however each failed; when a file was written it
is not, and each failed file's section says why.

Hash mode's `Edit` struct carries a start line and hash
(`<line>:<hash>`), an end line and hash (equal to the start for
single-line edits — `tool_write`'s parser fills these in when the JSON
payload omits `end`), and a content string (empty = delete).
`Edit::lines` is the one rule for the lines a content string puts in
place: a line break ends a line, as in a file, so a final `\n` adds no
empty line (`"}\n"` is the one line `}`) and `"}\n\n"` adds one. The
other rule, a final `\n` meaning an empty line after, would add a blank
line to every edit whose content ends with a line break out of habit,
and would read `content` unlike overwrite and append, where a final `\n`
ends the file's last line. `apply_edits` reads the file, hashes each
line, validates that the supplied anchors match, and rewrites the file
with the substituted content. The hash mismatch case is the primary
safety: if the file changed since `tilth_read`, the agent gets a hash
mismatch back with hashlined context around each failing site, and is
forced to re-read. The file is compared once more just before the
rename, and one that changed since the check is left as it is
(`atomic_write_bytes_if_unchanged`); an edit claims its file for as long
as it runs (`InFlight`), which keeps two calls of one server from editing
it at once.

What becomes of a file is an `Outcome`. `Unchanged` is a write that
leaves every byte as it was: nothing is written, no blast radius runs,
and the section says so first, with a note on the final-`\n` rule when
an edit's content ends in a line break. `Failed` holds a `WriteError`,
for stale anchors with the lines around each as they are now.
`Written` holds what was done (`Said`), the lines around each rewrite
and the lines removed and added (`Echo`), and the tree-sitter `ERROR`
or `MISSING` nodes the edit introduced: `parse_check.rs` compares the
file's errors before and after, so errors already there stay silent.

`apply_batch` applies every file's edits first, takes a
`blast::blast_query` for each file it wrote from the text before
and after, then walks them all with `blast_within` and puts each `Blast`
in its file's outcome. It searches the file's package, or, for a file
outside any package, the folder `Call::callers_in` holds: the call's
`scope`, else its `root`, else the server's root. A server's root that is
the file system's or the home folder is not searched, nor is a package
there (`scope::package_of`), and the section says so. Only that walk is bounded by the call's
time limit; a walk that runs out of time is left behind, and the section
says the callers were not checked. The check runs on every successful
edit in MCP; the `diff: true` argument controls whether the per-edit
`-`/`+` block is shown alongside the hashlined context, *not* whether
the blast radius runs.

`write/print.rs` writes the `Report` and reads nothing: a test in it
fails if it names a read, and another deletes the written files before
it prints. The files with hash edits print first, the others after, each
in the order of the call. A section with an echo (the hashlines, diff
and context) also has a brief form without it, which keeps the line that
says what was written where (`created: N bytes, M lines`, `append: N
bytes, lines A-B of T`, `edited: L3-4 replaced with 2 lines, 40 bytes`),
the parse block, the blast radius and any warning. A response over
`DEFAULT_BUDGET` shows the brief form of the largest sections until it
fits (`fit::longest`), and its last line says how many echoes it left
out. The write itself never depends on the cap.

## MCP server (`src/mcp/`)

(Briefly above, in detail here.)

The MCP server is a single hand-rolled JSON-RPC loop reading
newline-delimited JSON from stdin and writing to stdout. One thread reads
stdin and the loop answers one message at a time; the reader is a thread
of its own only so the loop can stop waiting at a deadline. Three concerns
beyond the surface API are worth understanding:

**Roots discovery.** When the client declared the `roots` capability in
`initialize` and `--scope` wasn't explicit, the server owes it a
`roots/list` request. It sends the request at the client's first message
after the `initialize` answer, before handling that message. A client
that follows the lifecycle sends `notifications/initialized` first, so
the request goes out when the specification allows it (#452). A client
that skips the notification and calls a tool at once is still asked, and
the call waits for the answer as below. A second `initialize` is not that
first message: the request waits for the message after the newest
answer. The first root in the response that the server can read becomes
the server's root, whenever it arrives; a root that is a project goes
before one too wide to be one. Each tool call runs on its own
copy of `Services`, so a call in flight keeps the root it started with
and the next call sees the new one; nothing is shared that could change
under it. This is what makes tilth work correctly with hosts that launch
it from a non-project directory. A `notifications/roots/list_changed`
from such a client makes the server ask again; only the newest request
counts, and an answer to an older one is dropped. The overview stays what
`initialize` said; a client root elsewhere is told apart by the directory
each result names.

When none of the roots in the answer can be read, the server keeps its
old root. Each root it cannot read is named with the reason, and with the
root the server has, on stderr and on every tool result until a newer
answer: a remote address, a path that is not there, a folder it may not
enter. An answer with no roots is no fault and says nothing, and neither is
a second project: a server has one root, and each result names the folder
it answers for. The warning is state, not an event: one
process can answer many agents (#434), so a message said once reaches
only the agent that sends the next call. For the same reason the
overview is never said on a tool result (#437): `instructions` are the
one text every agent of a session gets, and they are fixed at
`initialize`, before the roots answer. On every result it would cost each
call 100 to 200 tokens.

A tool call that arrives while the newest roots request is unanswered
waits for the answer, for at most `Config::roots_wait` after the request
was sent (2s unless `TILTH_ROOTS_WAIT` sets it). Waiting calls are
answered in the order they arrived, when the answer comes, when the wait
runs out, or when the input ends. A call answered while the request is
still unanswered says so first and names the root it used: the one the
server started with, or the client's previous root after a change. The
wait has a deadline because a client may answer `roots/list` only after
it has the call's result. `initialize` cannot wait for the answer instead:
a server SHOULD NOT send requests before the client's `initialized`
notification. Refusing an early call would cost the agent a turn, where
a held call is answered as soon as the client answers. One process can
serve many agents (#434), and the roots belong to the client, not to an
agent, so every agent's calls wait for the same answer in the same order.

**Per-request thread model.** Every `tools/call` is run on a fresh
`std::thread::spawn`-ed worker. The main loop waits on a crossbeam
`bounded(1)` channel with a `select!` deadline (90s default). On
timeout, the response goes back; the worker is **abandoned**, not
joined. `ThreadTracker` counts the abandoned workers still running,
warns on stderr once at 3, and refuses new calls at 8. The reason this design is
necessary: aborting a thread mid-tree-sitter-parse is unsafe, so
"forget about it" is the only correct option short of a full async
rewrite.

A write cannot be forgotten that way: the abandoned worker would still
land it after the caller was told it timed out, and a retry would write
twice. So `tilth_write` runs on the main loop to the end, and its time
limit (`timeout::TimeLimit`) bounds only the blast-radius walk, which
runs on an abandonable worker with whatever time is left. What bounds
the write itself is its input: at most 20 files, each read, verified,
rewritten and parsed, with no walk of the tree.

A call that panics is caught, on its worker or around the write on the
main loop, and gets the error result "tool panicked during execution";
the server goes on. That needs panics to unwind, so the release profile
keeps Rust's default, and `tests/mcp_panic.rs` checks both paths and the
start-up overview in that profile.

**Tool definitions.** `tool_definitions(edit_mode)` returns the schemas
emitted at `tools/list`. These are the canonical source for argument
shapes. Each tool's handler first reads its arguments into its own
`Request` through `tools/args.rs`, and reads only that afterwards. A
reader treats an argument that is absent, `null`, an empty string or an
empty array as not given; only text to write may be empty. It refuses a
value of the wrong type or out of range with one message shape, `<name>
must be <what it accepts>, got <what was sent>` (#350). Before any of that, `dispatch_tool` refuses a
name the tool's schema does not list, and `tool_write` refuses one in a
`files` or `edits` entry as that file's failure (#513). The names come
from the schemas themselves, read once (`tools/unknown.rs`). For each
unknown name the refusal gives the nearest argument the object takes:
the same name in another case, else the argument of the same meaning in
one short list of meanings every tool shares (a revision, lines, a
file, a directory and a few more), else the closest spelling, else
every argument. The
test `schemas_list_exactly_the_arguments_handlers_read` records which
names each `Request` reads and checks them against the tool's schema.

**Instructions injection.** The `SERVER_INSTRUCTIONS` constant is the
strategic guidance every host gets at `initialize`. It lives in
`prompts/mcp-base.md` and is wired in at compile time via
`include_str!`. The text names exact bad commands
(`Bash(grep/cat/find)`) and provides `<bad>→<good>` rewrites because
agents kept reaching for those despite earlier "DO NOT use
Grep/Read/Glob" rules. Edit mode appends an `EDIT_MODE_EXTRA` block
from `prompts/mcp-edit.md` with the `tilth_write` instructions.
`overview::fingerprint(dir, walk, deadline)` is prepended unless `Config::overview` is
off, or the server was launched outside any project with no `--scope` —
a brief summary of language counts, directories, manifests, and git
context, opened by the directory it describes.

`AGENTS.md` at the repo root is the user-facing copy of these
instructions for hosts that read prompts from disk rather than via
the MCP `instructions` field. It is regenerated from the same
`prompts/*.md` files via `scripts/regen-agents-md.sh`, so editing the
markdown and re-running the script keeps both surfaces in lockstep.
Two tests in `src/mcp/mod.rs` (`server_instructions_byte_lock`,
`edit_mode_extra_byte_lock`) check each string's byte length, its first
and last sentence, a few sentences it must hold, and that it has no
triple newline. They catch an edit that changes the length or a pinned
sentence, but not one elsewhere of the same length.

## Cross-cutting modules

A handful of small files cut across every subsystem.

- **`format.rs`** — `file_header` / `binary_header` / `search_header`
  produce the `# path (N lines, ~Mk tokens) [outline]`-style banners.
  `number_lines(content, start)` writes each line under its number.
  `noun(n, one, many)`
  picks the noun after every count in tilth's output, so a count of
  one reads `1 line`. `and_more(total, limit)` ends a list cut to its
  first `limit` with `and N more`, and `capped_list` sets a comma list
  that way, as in `a, b, and 3 more`. `skipped_files_note` is the one
  sentence for the files a walk did not search and why, `unread_sides_note`
  the one for the sides of merge conflicts a parse left out, and
  `names_phrase` the names looked for in them.
- **`anchor.rs`** — `Anchor`, a line by its number and a 12-bit hash of
  its text. `anchored(lines, start)` writes each line under its anchor
  (`42:a3f|text`) for a read in edit mode, and `Anchor::parse` reads the
  one a write sends back.
- **`fit.rs`** — what every tool's fit to a budget shares.
  With no `budget`, both doors fit an answer to `DEFAULT_BUDGET` (24,000
  tokens, #422), as the longest prefix of the tool's own steps (see each
  tool's fit). One still differs: `tilth_write` leaves out the echo of the
  largest files (see Edit). On the CLI a file read and the map are cut
  only when `--budget` is given.
  A response under the cap is the same bytes as without one.
- **`git.rs`** — the one way tilth runs git, used by the diff and the
  overview. `Git::new(dir, command)` builds a command: options are
  `&'static str`, so only text tilth wrote can be one, and a caller's
  revision or path goes after `--end-of-options` or `--` (#277). Every
  command pins the settings that would change what it prints (`PINNED`:
  the context, algorithm, renames, order and submodules of a diff, the
  encoding of a log), so the reader's config never changes an answer.
  `git::texts` reads many files of a revision or the index with one git, the
  one command that reads stdin. `deadline` stops a command still running at a given
  instant, and reads its output while it runs, so output larger than a
  pipe cannot hold git up (#356). A failure
  is a `GitError` whose text is git's own words after the command that
  failed, or, for a revision the caller wrote, that git does not know it
  (`UnknownRevision`) or that it names one file (`OneFile`), both asked of
  git once the command has failed. Nothing parses git's stderr, because git
  translates it. `clippy.toml` forbids
  `Command::new` anywhere else; the pager in `main.rs` is the one other
  program tilth starts.
- **`types.rs`** — already covered above; the type alphabet that every
  module speaks. `Lang` / `FileType` / `OutlineEntry` / `OutlineKind`
  live in `tilth-core`; `Hit` / `SearchResult` / `FacetTotals` /
  `ViewMode` live in the binary.

## Errors

A failure is a type from where it happens to the door that prints it. A
variant holds what went wrong as data, its `Display` is the message, and
`source()` gives the error under it, where there is one. `thiserror`
derives both, so no variant can lack its words. `write::WriteError` is
the exception: it never leaves `write/`, whose `print.rs` words it.

| Type | Holds |
|---|---|
| `TilthError` (`tilth-core`) | What the library raises: `InvalidQuery`, `IoError`. |
| `error::Error` | Why a read, a search, `--deps` or `grok` has no answer. Takes in `TilthError` with `From`. `Error::from_io` maps the system's error to not found, not permitted or `Io`. |
| `scope::ScopeError` | Why a `scope`, or a path placed the same way, cannot be used. |
| `git::GitError` | Why git gave no answer. After a command over a revision the caller wrote fails, the runner asks git for each end of it, and names one git does not know. |
| `diff::DiffError` | Why a diff has no answer. Takes in `GitError`, `ScopeError` and `Error` whole. |
| `diff::Unread` | Why one file of a diff shows no symbols; the diff still has an answer. |
| `write::WriteError` | Why one file of a write batch was not written. |
| `install::InstallError` | Why a host's config was not written. |

A failure becomes text at a door only: `main.rs` prints a `Failure`, and
an MCP tool returns the words, since its caller reads nothing else.
`tests/typed_errors.rs` fails on a `Result` whose error is text, or a
boxed `dyn Error`, outside `src/mcp/`, `src/write/` (a batch's entries
carry the door's own refusals) and what the fuzz targets call.

## Auxiliary modules

Three modules sit outside the search/read flow but are still
user-facing.

- **`overview/`** — `fingerprint(root, walk, deadline)` names `root` in
  its first line, and counts source files
  with the shared walker, up to 10,000 walk entries (a count cut short
  reads "N+ source files"), and takes the primary language from that
  count. It parses the project manifest (`Cargo.toml`,
  `package.json`, `go.mod`, `pyproject.toml`), which lists the members
  of a Cargo, npm or pnpm workspace (`cargo_members`, `npm_members` and
  `pnpm_members` in the library's `manifests.rs`). A `**` in their
  patterns is any number of directories, and Cargo's members take in the
  packages below the workspace that another depends on by a `path`. A
  second walk of the top two directory levels, of the project and of each
  member (`Units`), feeds the `dirs` and `tests` lines; `dirs` shows a member
  as one directory. A manifest that is not valid in its format shows as `manifest: <file>, unreadable`, is not a cut, and
  leaves every other line as it is. A field of another shape than the
  overview uses (a workspace member's `version.workspace = true`) is
  left out, and the rest is read. It reads `git` context
  (branch and uncommitted file count from one `git status`, each
  untracked file counted as the uncommitted diff lists it). It says
  nothing of which files are imported most: a true count parses every
  file, which the time limit does not allow on a large tree, and a count
  over some of them ranks the wrong files (#532). Every part takes one
  deadline, 250 ms (`overview::LIMIT`) from the call, and checks it between its steps: a
  count cut short reads as a lower bound, and any other part not done in
  time is left out, so a deadline already past gives an empty overview.
  A step that blocks (a slow read or stat) can still run past it. It
  returns an `Overview`: the text, and the `Part`s the deadline cut
  short; it writes nothing itself. Its caller writes one stderr line
  naming those parts, in the words the lines use (`git`, `tests`),
  and none when no part was cut, however late the last part ended. A
  count stopped by its 10,000-entry cap is not a cut: every run over that
  tree shows the same lower bound. Wrapped in `catch_unwind`: a panic
  gives an empty overview that names no part. Output is the project
  summary that the MCP server prepends to `SERVER_INSTRUCTIONS`, and
  that `tilth overview` prints for its working directory.
- **`install/`** — `tilth install <host>` adds tilth's MCP server to a
  host's config file. `hosts.rs` is the table of the hosts; a test holds
  the README's list to it. The file is its owner's, so `config.rs` edits
  the text in place, with a parser that keeps comments, key order and
  layout for JSON (`jsonc-parser`) and TOML (`toml_edit`): it sets the
  command and arguments of tilth's entry, and an environment or a time
  limit set beside them stays. A config it cannot read is refused and left
  as it is. A config that is a symbolic link stays one.

## Extension points

Concrete "if you wanted to change X, edit Y":

- **Add a new language.** `Lang` arm and `Lang::ALL` entry in
  `tilth-core`'s `types.rs` → a `lang/<lang>.rs` spec (extensions, grammar,
  definitions, queries, tests, outline entries and words, `ImportRules`) →
  its arm in `lang::table::spec` and its place in the order of `lang`
  (`tests/structure/layers.rs`). No shared code changes: a test fails when it names
  a language (see the Language layer section above).
- **Add a new query type.** `Find` variant in `search/mod.rs` → rule in
  `classify::classify` (place by precedence) → its arm in
  `search::answer` → handler in `search/`.
- **Add a new MCP tool.** Schema in `mcp/tools/definitions.rs`
  (`tool_definitions(edit_mode)`) → dispatch arm in `mcp::calls::dispatch_tool`
  → `tool_*` function in its own file under `mcp/tools/`, which reads its
  arguments into a `Request` through `tools/args.rs` → a row in the
  `requests()` table of the schema test. If the tool needs cross-call state, take it from
  `Services` as an argument and propagate.
- **Add a new search facet.** `FacetKind` variant and `ALL` entry in
  `types.rs` → partition rule in `search/facets.rs::facet` (and
  `totals`) → its heading and nouns in `facet_names` in
  `search/print.rs`.
- **Add a data format** whose files hold keys and lists. `DataFormat`
  variant and its ending in `tilth-core`'s `data/mod.rs` → a file beside
  `data/toml.rs` that turns its grammar's tree into entries.
  `lang::detect_file_type` asks `DataFormat::of`, and the read view needs no
  change.
- **Add a new outline strategy** for any other file. `FileType` arm in `tilth-core`'s `types.rs` → extension match in
  `lang::detect_file_type` → outline file in `read/outline/` →
  dispatch arm in `read/outline/mod.rs`.
- **Add a new edit policy** (e.g. structured-edit instead of
  hash-anchored). New `write::Op` variant and its struct; new MCP tool
  schema. The current `apply_edits` is small enough that adding a
  variant rather than abstracting is the right move.
- **Add an MCP host** for `tilth install`. A row in `install::hosts::HOSTS`,
  and its line in the README; a `config::Format` variant only if the host
  writes a server in a shape no other does.

## Open architectural threads

Material gaps the review surfaced. None are blocking; all are worth
tracking.

- **Canonical-path symlink dedup.** Upstream's
  `feat: follow symlinks in all file walkers (#46)` set `follow_links(true)`
  on every `WalkBuilder` to make monorepos / symlinked-dependency
  layouts work. The `ignore` crate's cycle detection only catches
  loops, not duplicate visits to the same inode — so a file reachable
  via two paths (e.g. `.agents/RECENT.md` and `.claude/RECENT.md`
  through a `.claude → .agents/` symlink) matches twice and the
  post-search dedup misses (the *paths* differ). The workaround is a
  `.tilthignore` that names one of the two paths. A more general fix would
  be a canonical-path dedup at the `Walk` consumer or in
  `enrich`. Worth a small upstream PR once thought
  through; today it's a known workaround.

- **MCP per-request thread model.** Every `tools/call` spawns a fresh
  thread; on timeout the thread is abandoned and its `Cancel` set, so
  its walks stop at their next entry. Work that is not a walk has no
  such check and runs on until it ends: a git command, the work on the
  one file a visitor holds, and a parse, which has no bound until #584
  lands. The abandoned-thread count is capped: at 8 still running, the
  server refuses new calls until some finish, so such work blocks the
  server instead of piling up threads.
