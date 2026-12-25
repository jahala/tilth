# tilth

Rust MCP server + CLI for AST-aware code intelligence. Tree-sitter outlines, symbol search, callers/callees, file-level deps analysis. Replaces grep/cat/find for AI agents with structured, token-efficient output.

## Project structure

A Cargo workspace of two crates. The root package is the `tilth` binary: CLI, MCP server, and the rendering of every tool's output. `crates/tilth-core` is the parsing substrate as a library: it returns data, and the binary renders it. Other crates depend on `tilth-core` too, so its root re-exports are a public API (`crates/tilth-core/tests/api.rs` pins them).

```
crates/tilth-core/src/
  lib.rs               Public API: the re-exports at the crate root. Every module is private.
  program.rs           What the binary uses beyond the public API, item by item. Hidden from the docs, with no promise to anyone else.
  lang/
    mod.rs             What a path, a name or a text says of a language: detect_file_type(), outline_language() (its grammar), is_test_file(), package_root().
    table.rs           spec(), the one dispatch from a Lang to its LangSpec.
    spec.rs            LangSpec, one per language, and the types of its fields (grammar, what its nodes define, callee query and which of its captures are calls, what the form of a call says, the languages it calls into, sibling rules, import rules, stdlib rule, name rule, what opens a line comment, test rules, outline entries and words).
    definitions.rs     What a language's nodes define: Definitions, a table per language whose rows give a node kind its Thing (label, weight, outline kind and whether it holds members follow from it, the same in every language), and read(), the one answer symbol search, scope.rs and outline.rs share. All three know the same definitions: a Difference in a row is an answer that does not follow from its thing, and one that keeps a definition from a reader states a fact of the language.
    import_rules.rs    ImportRules, how a language's files name other modules and which files those are: the statement query and reader, is_external, source_in, the resolver, a file's module name, the packages around a node and their files, where a type's name can stand, what a statement passes on (Passes) and a file re-exports, how an import names the module around its file (Around), a header's prototypes, private names, and which imports leave the project (Outside). Also the data a reader gives (Import, Binding, ModDecl, Reference) and the node helpers the readers share.
    entries.rs         header(), header_end() and doc_comment(): what most languages' outline entries say of a node, and where its header stops and its code starts, from the tree.
    test_calls.rs      called_tests(): the describe/it/test calls most languages' test files are made of, as each grammar writes a call.
    treesitter.rs      Shared AST rules: extract_definition_name(), bound_parts() (the names in a pattern), one_line() (a node's text without its comments), the kinds that wrap or pass through to definitions. compiled_query(): the one compiled-Query cache.
    detection.rs       Generated file detection (lockfiles, .min.js).
    <lang>.rs          One spec per language: all that is true of it alone, its import rules included. go/, javascript/ (shared by TypeScript and TSX), python/, rust/ and scala/ keep the rules in an imports.rs of their own. c.rs, cpp.rs and go/mod.rs also hold test fixtures, shared with the binary's tests through the `test-fixtures` feature.
  search/
    walk.rs            The shared directory walker: Walk (scope, file, glob, WalkConfig), WalkConfig (threads, gitignore, Cancel), .tilthignore, glob filter. ParallelWalk::collect() returns what the visitors found in each file, in path order; rounds() and read_each() read the files in that order, for a walk that may stop early. A set Cancel stops every walk in the walker itself.
    callers.rs         Structural call-site detection (tree-sitter + memchr pre-filter): find_callers_batch(), CallerMatch.
    callees.rs         The calls inside a definition, each tied to what it can mean by how it is written; a call on a value is tied by name and marked.
    callee_query.rs    Per-language tree-sitter call-expression queries, shared by callers.rs and callees.rs.
    siblings.rs        Sibling members: the fields and methods of its own type that a definition uses through self/this or its Go receiver, wherever they stand in the file.
    scope.rs           Enclosing-scope lookup: nearest definition at a line as a SymbolPath (owner and name apart), and Caller, the one a call sits in.
    deps/
      mod.rs           File-level dependency analysis: analyze_deps() → DepsResult, and what the file itself uses.
      offers.rs        The names a file offers others, and which of them the search for its dependents looks for.
      dependents.rs    callers_of(): every file that uses one of those names, with what ties each use to the target (Link), and the order they are told in.
      importers.rs     The files that import the target, itself or through what others pass on of it: importers_of(), with_reexport_importers(), PassesOn. FileImports is what one file imports, read once for an analysis.
      names.rs         What the names in one file mean: whether one is a type of the target, by its language's rule for a plain, a written-out and an imported name. Exports (what the target defines) reads a file into a Reading.
      taken.rs         The names the target takes from each file it uses: those its imports bind, and those it reaches through them.
      definers.rs      Definers: how many other files define each of the target's names, which orders the dependents only a name ties. Counted in the walk for callers.
      bound.rs         Names: what a file's imports bind, and whether its own code gives a name another meaning at a place. The one rule leads and deps ask.
    leads.rs           The call sites of a name, each with where the imports of its file lead it: find_callers(), Lead. Leads::lead_away() says when that is to none of the definitions looked for, and Sought which calls can mean none of them by their language and form.
    bloom_walk.rs      Shared file-prefilter for relational queries (callers/callees/deps): size gate + bloom-filter pre-check before a full parse.
  imports/             The part of reading imports that is the same for every language; it asks the language's ImportRules and never which language it reads.
    mod.rs             Imports as data, one Import per module a statement names, with the names it binds: extract_imports(). Also extract_import_source(), is_external().
    resolve.rs         From references to the files and packages they name: resolve_related_files(), resolve_units(), Unit.
  manifests.rs         Manifests: the go.mod and Cargo manifests import resolution reads, each once per value, what a Cargo package depends on from outside the project, and the members a Cargo or npm workspace lists.
  test_structure.rs    describe/it/test structure of a test file as data: test_entries().
  outline.rs           Outline entries, built from what lang/definitions.rs says a node defines: walk_top_level(), whose Declared holds an entry with its node, its names' places and its header's end; outline_entries(), the entries alone; and Outline (entries, imports, test entries) of a file.
  markdown.rs          Markdown: the headings of a text, each with its level, text and section's lines, and how many fenced code blocks it has. The one reader of Markdown's grammar: a setext heading (`Title` over `===`) is not listed.
  parsed.rs            Parsed: a text with its language and its tree-sitter tree. Parsed::new is the one door to a parse of code.
  parser.rs            The one parser every parse goes through (tree(), tree_as_written()): a text and a grammar, of no language it knows. It gives no tree past a bound of work (#584) or of 1,000 levels, which every recursive walk fits its stack at (#607). A text with merge conflicts is parsed without their markers where its grammar cannot read it as it stands; tree_as_written() keeps them, for the parse check after an edit. unread_sides() gives the tree and lines of the side of each conflict that tree() left out. clippy.toml forbids tree_sitter::Parser::new elsewhere.
  conflict.rs          Merge conflicts in a text: find(), the one place their markers are recognised, the ranges a parse reads without them, and the side it left out.
  data/                DataOutline: the keys, list items and documents of a JSON, YAML or TOML text as entries, each with its lines and a short value. A DataFormat is no Lang, so symbol search never lists a key. A file per format says what its grammar's tree means; yaml.rs reads a document again without the lines that stop its grammar.
  source.rs            OpenFile, the one way a file is opened to read, and into_text(), the one rule for text and binary (is_binary()). read_source() is the text of a file for parsing or search. SKIP_DIRS are the directories no walk enters.
  cache.rs             OutlineCache — for each file, what was made of one text of it: the parse (Parsed), the code outline (Outline) and the text outlines by line cap. Answers only for that text, which the caller hands in; it reads no file. Shared across tools.
  bloom.rs             BloomFilterCache — for each file, a Bloom filter of its names, for a fast "may this file hold the name?" before a parse. A filter answers only for the text it was built from.
  fingerprint.rs       Fingerprint: which text a cached thing was made from, the one rule cache.rs and bloom.rs check an entry by. Never a file's modification time.
  canonical.rs         canonical::path(), the one way a path is resolved on disk (normalize_path() collapses `.` and `..` by the text alone): on Windows it spells `\\?\C:\…` as `C:\…` wherever that names the same file. clippy.toml forbids fs::canonicalize and Path::canonicalize elsewhere.
  shown.rs             shown::path(), the one way a path becomes text: quotes and escapes a name holding a control character. clippy.toml forbids Path::display and to_string_lossy elsewhere.
  lines.rs             LineRange: a range of lines, first and last, from 1, both included. line_of(), lines_of() and lines_between() take a node's or two points' lines, and hold the rule for one that ends at column 0.
  types.rs             Shared types, plain data: Lang, FileType, OutlineEntry, OutlineKind, TestEntry, TestKind.
  error.rs             TilthError: what the library itself raises, an unusable query or a file it cannot read.
src/
  main.rs              CLI entry (clap). Builds the one Config, runs one function per command or mode, prints its Output, and turns a Failure (the typed error of the part that failed) into words on stderr and the exit code.
  lib.rs               Public API: run() classifies a CLI query, then reads the file, lists the glob or calls search::answer.
  scope.rs             Scope (a directory or one file) and the two doors' rules that resolve it: cli() refuses a missing --scope, mcp() falls back to root with a Fallback note. ScopeError says why one is refused, with the did-you-mean Hint. ServerRoot is the MCP server's root, and default_dir the folder a tool uses when a call names none: never the file system's root or the home folder (Wide), unless --scope names it. Also anchor_path and in_a_checkout.
  exit.rs              Exit: the exit codes, one meaning each for every command. Each error type gives its own in a `match` with no catch-all arm.
  error.rs             Error: why a read, a search, --deps or grok has no answer. Takes in TilthError; from_io() is the one mapping of a system error.
  config.rs            Config, built once from the environment and the flags and passed down. env_var() is the one read of the environment, launch_dir() the one read of the working directory.
  mcp/
    mod.rs             MCP server (JSON-RPC on stdio): run(), and the instructions, SERVER_INSTRUCTIONS + EDIT_MODE_EXTRA via include_str! from prompts/.
    message.rs         Request and Response, the messages over the wire. A Response holds a result or an error, never both.
    connection.rs      Connection: one client's session. Acts on each message, holds tool calls while the client is asked for its roots, and keeps the server's root.
    roots.rs           RootsRequests (the roots/list requests and their answers), the folders an answer offers, and launch_root(), the root of a server no client has named one for.
    calls.rs           call(): one tool call within its time limit. dispatch_tool() runs the tool a name stands for, on the Services every call shares.
    tools/
      mod.rs           Tool dispatch hub — read-path resolution (through scope::anchor_path).
      args.rs          Args: reads a call's arguments into typed values. Null, "" and [] are not given (only text to write may be ""); a wrong type or range is refused, naming the argument and what was sent.
      definitions.rs   JSON schema definitions for every MCP tool (tilth_search/read/list/deps/grok/diff/write).
      unknown.rs       Takes: the argument names each tool and tilth_write entry takes, read from the schemas. Refuses any other, naming the nearest it takes.
      search.rs        tool_search — symbol/content/regex/callers dispatch, multi-symbol support.
      read.rs          tool_read — reads a call into a read::Request, refusing the argument combinations it cannot hold (paths with section, section with sections, a reshaping mode with either).
      write.rs         tool_write: reads each entry of a call once into a write::Request, before any write; calls write::write and prints its Report.
      deps.rs          tool_deps — file-level dependency analysis (imports + dependents), bloom-filtered.
      diff.rs          tool_diff — structural diff dispatch (uncommitted/staged/ref/file-pair/patch/log).
      list.rs          tool_list — reads a call into a list::Request for the tree, a `patterns` batch of up to 20.
      grok.rs          tool_grok — builds a grok::Request (scope note, budget) and calls grok::grok.
  write/
    mod.rs             The request the door builds (Request, Entry, Op), write(): every read and every write of a call, into a Report (an Outcome per file: Written, Unchanged or Failed). Overwrites and appends land first, then the hash edits, then callers are searched.
    direct.rs          Overwrite and append: create-only guard, atomic replace, O_NOFOLLOW symlink refusal (Unix only), parent-dir creation. An append's echo is numbered from the text read before it.
    edit.rs            Hash-anchored line edits: anchor checks, the guarded atomic write, and apply_batch() over a call's files.
    parse_check.rs     Post-edit tree-sitter parse check: diffs pre/post ERROR/MISSING nodes, so only errors the edit introduced are reported.
    place.rs           Where a path lands, resolved in one place: Boundary, the folder a call may write in, whose admit() alone makes a Place; Named, which refuses every entry of a file the call names twice; and Crossed, a write that landed in another git worktree than the server's.
    print.rs           print(): writes a Report, leaving out the largest echoes until it fits its budget. Reads nothing; a test in it fails if it names a read.
  classify.rs          CLI query classification into Classified: a file to read, a glob, or a search (symbol, list of names, text, regex, or a guess).
  deps/
    mod.rs             The request both doors build (Request), answer(): analyze_deps and the canonical scope, into an Answer. deps() is answer() then print::print().
    print.rs           print(): writes an Answer to its budget, as the longest prefix of its steps (Step, Page::steps) that fits with the lines that count the rest, and reads nothing; a test in it fails if it names a read.
  list/
    mod.rs             Request (a walk and an Ask: Tree, Map or Files) and list(): one parallel walk into the tree's or the flat list's answer, fitted and printed.
    names.rs           The names a map (the CLI's --map, which no MCP tool offers) shows beside a code file, from its outline.
    fit.rs             Cuts either answer to its budget: the longest prefix of its steps that fits. The tree's steps go level by level, folders before files; the flat list's in path order.
    print.rs           Writes the tree with rollups (tilth_list, and the map with its names) and the flat list (the CLI's glob query), as far as the fit keeps them, with the counts of the rest; reads nothing, and a test in it fails if it names a read.
  diff/
    mod.rs             The request both doors build (Request, Ask), answer(): every read, into an Answer. diff() is answer() then format::print().
    answer.rs          The answer as data: Answer (Nothing, Overview, File, Function, Log).
    change.rs          What changed, as data: FileOverlay (a file) and SymbolChange (a symbol in it), with the Versions, ChangeType and Edit that say how.
    error.rs           DiffError: why a diff has no answer, with GitError and Error whole in it. Unread: why one file of an answer shows no symbols.
    sides.rs           Source and the two versions it compares (Sides), the patch git makes of them, and what each holds of a file (Texts: one git reads many). The one place that knows what a range means.
    parse.rs           Unified diff parser: git diff output → Vec<FileDiff>, with the types a patch is told in.
    symbols.rs         The symbols of one side of a file (DiffSymbol): name, whole declaration header, and the hashes that say when two are the same.
    matching.rs        Which symbol became which (Matching): by identity, then by the same text, then by a similar one. The one home of when two bodies are the same or alike.
    overlay.rs         One file: reads both sides, matches their symbols, and gives each patch line to the symbol that holds it.
    moves.rs           Symbols that went from one file to another, by the rule in matching.rs.
    gaps.rs            Joins a view's patch lines: a few unchanged lines left out between two of them are shown, more are counted with their range.
    untracked.rs       Files git neither tracks nor ignores, as added files of a diff against the working tree, capped at 100.
    scope.rs           Which files a scope names (ScopeSpec), how they show (View), and which function of a file.
    warnings.rs        What a diff warns about (Warning): a signature changed in several files, and the callers of each that changed.
    conflicts.rs       The merge conflicts in a file of the working tree.
    log.rs             A diff for each commit of a range.
    format.rs          print(): writes an Answer and reads nothing; a test in it fails if it, or fit.rs, names a read. Formatters: overview, file detail, function detail, log, conflicts.
    fit.rs             Cuts a printed diff to its budget: Doc (a head and sections), and the one order its items are kept in (warnings, commits, files, conflicts, changed symbols, lines, lines outside symbols), so more budget never shows less.
  grok/
    mod.rs             One-call symbol bundle (def + body + callers + callees + siblings + tests): the request both doors build (Request), answer(): resolves the target and does every read, into an Answer. grok() is answer() then print::print(). The callees, a thin wrapper's delegate and the siblings are found here.
    answer.rs          The answer as data: Answer, and what it holds (ResolvedTarget, Body, SiblingEntry, TestMatch).
    target.rs          resolve(): the target's text (a name, a qualified name or a path:line) to its definition and the one read and parse of its file.
    calls.rs           find_calls(): the target's callers and tests in one walk, counted in full, with the first of them spread over the files.
    fit.rs             Cuts an answer to its budget: the longest prefix of its steps (Step) that fits. One row of each section, then the body's lines from both ends, then the other rows in turn.
    print.rs           print(): writes an Answer as far as the fit keeps it, with the counts of the rest, and reads nothing; a test in it fails if it names a read.
  read/
    mod.rs             The request both doors build (Request: One with a Show, or a Batch; View), answer(): reads each file once, by the file below that knows how, and read(), which is answer() then print().
    answer.rs          The answer as data: FileAnswer (Head, Body) and what a Body holds, Batch, and Related, how the hint names a file.
    print.rs           Writes an Answer to its budget: what each file prints (Printed) and how a budget cuts it, a batch's fair share, and the "Related:" hint. Reads nothing; a test in it fails if it, or fit.rs, names a read, another if either takes from the read module anything but answer.rs, fit.rs, size.rs and outline/.
    fit.rs             Cuts what a read prints of one file to its budget. Text: the lines asked for (full, stripped, signature, ranges), the longest prefix that fits, and a last line that names those left out as the section or sections that read them. rows(): the same for an outline's or a listing's rows.
    file.rs            One file whole or as its outline, in up to three steps (Asked): by its header, by its first and last lines, by its text.
    views.rs           The signature and stripped views of a code file, read into their answers; its text where a view would show nothing.
    sections.rs        The lines a read names: what a range or a heading means, and LineSelector, which takes the lines out of a file as it streams.
    headings.rs        Which lines of a Markdown text a heading names, and the headings closest to one that names none.
    open.rs            What stands at a path: open_file(), a directory's entries, and what has no lines to show.
    related.rs         The local files a file imports, for the "Related:" hint.
    size.rs            Whether a file shows whole or as its outline: TOKEN_THRESHOLD, and when an outline saves enough.
    stream.rs          stream(): the one pass over a file's bytes in pieces, with its UTF-8 check; and LineCounter, the one rule for a line count.
    ends.rs            A text's first and last lines and line count, fed in pieces: the log, CSV and fallback views stream through it.
    outline/
      mod.rs           FileOutline (a code file's cached Outline, a data file's Rows, or text) and generate() — dispatches to the right outline backend by file type, says what a cap left out. shown(): the outline fit.
      code.rs          Rows: a code file's tilth_core::Outline, its suites and tests among its entries, as rows up to a cap, formatted at a Detail.
      markdown.rs      Markdown heading-based outlines.
      data.rs          Rows: a JSON, YAML or TOML file's DataOutline as rows, cut level by level to a budget, with how many keys or items each leaves out.
      tabular.rs       CSV/TSV outline: headers + row count + first 5 / last 3 rows via memchr.
      fallback.rs      head_tail() / log_view() — unknown files and logs with no outline support.
  search/
    mod.rs             Query, Kind, Find, Door and answer(): the one search entry both doors call. Symbol, text, regex, callers, and the CLI's guess cascade.
    symbol/
      mod.rs           Symbol search: where a name is defined and used, in one walk with exact counts.
      definitions.rs   What in one file defines a name: the declarations of its syntax tree, or a Markdown text's headings.
    content.rs         Literal text / regex search via ripgrep internals.
    callers.rs         Caller search up to its answer: ranks tilth_core's call sites, reads each expanded caller's source and the 2nd hop into Callers.
    rank.rs            Result ranking (definition weight, basename boost, context proximity).
    shape.rs           What a query's text looks like: a symbol name, a list of names, or a text with the sign of a pattern.
    facets.rs          Faceted result grouping (definitions, usages, implementations).
    truncate.rs        Smart truncation to fit budget constraints.
    window.rs          How a search shows a file's line: whole up to LINE_WIDTH characters, else a window around its first hit with the line's length.
    answer.rs          The search answer as data: Part, OtherReading (what else a query that found nothing may mean), Layout, Facet, Entry, Section, Body, Fence; for callers, Callers, CallerPart, CallSites, Site, CallerBody, Impact.
    enrich.rs          Every read a search answer needs past the search itself: scopes, bodies, callees, siblings, Markdown sections, the file overview.
    print.rs           Writes a search answer, callers included, from its data and reads no file; a test in it fails if it names one.
    locations.rs       Where every match is, in an answer that does not show them all: every location, or counts per file, in 1,000 tokens.
    fit.rs             Cuts a search answer to its budget, all its parts in one fit: takes each part's hits, location rows, bodies and sections in a fixed order until one does not fit, so more budget never shows less and no name is dropped.
  install/
    mod.rs             run(): `tilth install <host>` adds tilth to the host's config, with one read and one write. InstallError says why it could not.
    hosts.rs           HOSTS, a row for each of the 23: where its config is (Place) and the format and key of its servers. A test holds the README's list to it.
    config.rs          with_tilth(): the text of a config with tilth's entry in it, and all its owner wrote kept (comments, key order, what they set on the entry). Reads no file.
  folders.rs           Holds: what a folder's name says of the files below it (docs, examples, tooling, generated, vendored), for the ranking of a search and the overview's `dirs` line. A folder of tests is the library's to tell (test_dir()).
  strip.rs             Which lines of a source text are noise (plain comments, debug logs, repeated blank lines), for read and search.
  blast.rs             Blast radius: the callers of definitions touched by edits, as data (Blast), and its text. Above diff and search, whose matching and wording it uses.
  anchor.rs            Anchor: a line by its number and a short hash of its text (`42:a3f`), which an edit-mode read shows and a write takes back, and LineHash. anchored() writes lines under theirs.
  format.rs            Output formatting helpers, and the wording several tools print.
  fit.rs               What every fit to a budget shares: DEFAULT_BUDGET, fits, Room (a part's tokens and the call's budget), left_out (the one line on what an answer left out), prefix (largest fitting count of steps), longest (the same, with the lines that count the rest), fair_share (what each of several parts may take).
  overview/
    mod.rs             fingerprint(): the project overview an MCP session opens with, one function per line of it, and the deadline its parts share.
    sample.rs          The walks behind it: count_sources(), the languages of the whole tree up to a cap, and sample_files(), the top of the project and of each workspace member, which the dirs and tests lines describe.
    manifest.rs        What the project's manifest says of it (Cargo.toml, package.json, go.mod, pyproject.toml): name, version, dependencies, workspace members.
  timeout.rs           Per-request wall-clock timeout for sync tool calls — worker thread + bounded channel; on expiry sets the call's Cancel so its walks stop, and tracks abandoned threads until they end.
  util.rs              atomic_write_bytes() — shared by write/ and install/.
  diag.rs              The one stderr sink: emit(). clippy.toml forbids std::io::stderr elsewhere.
  git.rs               The one git runner: Git (pinned config, caller revisions after --end-of-options, optional time limit), texts() (many files by one git) and GitError. clippy.toml forbids Command::new elsewhere but the pager in main.rs.
  types.rs             Binary-only types (ViewMode, Capped, Hit, HitKind, SearchResult, FacetKind, FacetTotals) and estimate_tokens().
npm/                   npm wrapper — postinstall downloads binary, run.js proxies to it.
garden.json            What tilth is to the tools that install it beside others: how to install it, its CLI, skill and MCP faces, and what a session pays up front. tests/garden.rs holds it to the code; the release archives carry it and skills/SKILL.md.
scripts/fixtures/      setup_repos.py clones four real-world repos at pinned commits (README examples, speed table, parity checks).
prompts/               MCP server instruction source (mcp-base.md + mcp-edit.md). Embedded into the binary at compile time and regenerated into AGENTS.md.
AGENTS.md              User-facing copy of the MCP instructions. Generated from prompts/*.md via scripts/regen-agents-md.sh — do not edit directly.
```

A module uses only the modules below it, in `src/`, in its `diff/` and `read/`, in `crates/tilth-core/src/`, and in the library's `lang/` and `search/`. `tests/structure/layers.rs` holds each order as data and fails on a use that does not go down it, and on a module it does not name; `ARCHITECTURE.md` explains it.

A range of lines is a `LineRange`, never a pair. A line is a `u32` from 1 and a tree's row a `usize` from 0; `tests/structure/lines.rs` fails on a row turned into a line in the production code of either crate outside `crates/tilth-core/src/lines.rs`. Nothing yet fails on a pair.

The library's modules are private, so an item in it that nothing uses fails the build as dead code. The program takes a documented item from the library's root, and any other from `tilth_core::program`, which names each one. To use a new one, add it to that list; `tests/structure/program.rs` fails on an item there that the program no longer uses.

What is true of one language is written in that language's file under `crates/tilth-core/src/lang/`, and shared code reads it through `spec(lang)`. `tests/structure/languages.rs` fails on a `Lang::X`, and on a string that is an ending or a file name of a language (`"mjs"`, `"Makefile"`), in the production code of either crate outside those files and `spec()`, but for the few items it lists, each with its rule, and on a listed item that names no language any more.

## Languages supported

Rust, TypeScript, TSX, JavaScript, Python, Go, Java, Scala, C, C++, Ruby, PHP, C#, Swift, Kotlin, Elixir, Bash.
Dockerfile, Make detected but have no tree-sitter grammar (outline returns None).
JSON, YAML and TOML have grammars but are a `DataFormat`, not a `Lang`: an outline of keys and items, and nothing for symbol search.

## Build, test, install

```bash
cargo build --release        # release build of the tilth binary
cargo test --workspace       # unit tests of both crates + tilth-core's tests/api.rs
TILTH_PIN_ANSWERS=1 cargo test -p tilth --lib pinned  # pin the new text of answers a change means to change, in tests/answers/
cargo clippy --workspace --all-targets --features tilth/panic-probe -- -D warnings  # lint (incl. tests and the panic probe)
cargo test --release --features panic-probe --test mcp_panic --test deep_nesting  # the MCP server survives a panic and the deepest tree a file gets, in the profile that ships
cargo fmt --all --check      # format check
cargo install --path .       # install to ~/.cargo/bin/tilth
cargo publish --dry-run -p tilth-core  # the library packages on its own
cargo semver-checks -p tilth-core  # the version covers what changed in the library's public API since the last one published
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps  # the docs of both crates build with no warning (CI holds it)
python3 scripts/check/output_parity.py --base OLD --new NEW --repos <fixture repos>  # byte-for-byte output parity of two tilth builds
python3 scripts/check/release_smoke.py BINARY VERSION  # what the release runs on each binary: --version, MCP initialize, one search
python3 scripts/check/size.py --base REF  # production and test lines per package, and the change since REF: the size a pull request quotes (--self-test checks the counter, in CI)
python3 scripts/check/read_timing.py --binary TILTH --repos <fixture repos> --pass-ms P --stop-ms S  # cold and warm read times of the 20 largest outlined code files, on one server; run by hand, never in CI
```

`tests/answers/` holds the exact text of 143 answers, one file per answer: 64 searches, reads, listings and other tools on the search tests' generated tree, 25 diffs on a git repository with fixed commit dates, 12 writes, 11 deps, 10 grok and 2 read answers on small checkouts, 2 maps of a small tree of several languages, through the CLI's map, and for each of 17 languages what symbol search, the scope of a line and the outline say of each line of its source in `tests/definitions/`. `src/mcp/pinned_tests.rs` and its modules, one per tool, compare them on every test run: an output change fails there with the answer's name and the lines that changed. A change meant to change output re-pins them with the command above, so its pull request shows the difference. A run writes them only when `TILTH_PIN_ANSWERS` is set.

The toolchain is pinned in `rust-toolchain.toml`, and CI and the release build install it from there. Clippy's lints change between releases, so bumping it is a deliberate PR that re-runs clippy. The file lists no components, so release builds skip clippy and rustfmt; the CI check job and a local checkout add them with `rustup component add clippy rustfmt`. `rust-version` in `[workspace.package]` of the root `Cargo.toml` is the oldest Rust both crates build on, and CI's `rust-version` job checks both on exactly that version: a change that needs a newer Rust raises the field in the same PR, or that job fails.

Lints live in `[workspace.lints]` in the root `Cargo.toml` (pedantic, a nursery subset, and restrictions on unwrap, expect, print and unsafe). `clippy.toml` exempts `#[test]` functions and `#[cfg(test)]` modules from the unwrap, expect, print and dbg lints, and nothing else: a helper function in `tests/*.rs` needs its own `#[expect]`. An exception is an `#[expect(lint, reason = "...")]` on the item or statement it excuses, never an `allow`: `allow_attributes` fails the build. Its reason starts with `by design: `, and `tests/expect_reasons.rs` fails on any other: code that breaks a lint for no such reason is fixed, not excused until later. A function that can fail returns a typed error (a `thiserror` enum beside its code), and only a door turns it into words; `tests/typed_errors.rs` fails on a `Result` whose error is text outside `src/mcp/`, `src/write/` and the fuzz targets' entry in `src/lib.rs`. Results go to stdout through `write_stdout` (CLI) or the MCP transport's writer, and diagnostics through `diag::emit`; `clippy.toml` forbids `std::io::stdout` and `std::io::stderr` everywhere else. The process ends only by `main` returning, with a code of `Exit` in `src/exit.rs`; `clippy.toml` forbids `std::process::exit`, and `tests/cli_output.rs` holds each exit code. The environment is read only through `config::env_var` and never written; `clippy.toml` forbids `std::env::var`, `var_os`, `vars`, `vars_os`, `set_var` and `remove_var`. The working directory is read only through `config::launch_dir` and never changed; the project root travels as a value, and `clippy.toml` forbids `std::env::current_dir`, `set_current_dir` and `std::path::absolute`. A file's bytes become text only through `tilth_core::program::source::into_text` (binary on a NUL in the first 512 bytes, else lossy UTF-8); `clippy.toml` forbids `std::str::from_utf8`, `String::from_utf8`, `String::from_utf8_lossy`, `Read::read_to_string` and `std::io::read_to_string`, and the strict `tilth_core::program::source::read_to_string` outside the hash-anchored writes. A path becomes text only through `tilth_core::program::shown::path`, which quotes and escapes a name holding a control character; `clippy.toml` forbids `Path::display`, `Path::to_string_lossy` and `OsStr::to_string_lossy`; code that matches a name compares its bytes (`as_encoded_bytes`). A path is resolved only through `tilth_core::program::canonical::path`, which on Windows spells the verbatim `\\?\C:\…` as `C:\…` wherever that names the same file; `clippy.toml` forbids `std::fs::canonicalize` and `Path::canonicalize`. A file opens for reading only through `tilth_core::program::source::OpenFile`, which never waits on a pipe; `clippy.toml` forbids `File::open` and `OpenOptions::open`, and the few opens for writing carry an `#[expect]`. Git starts only in the runner of `src/git.rs`, and the pager in `main.rs` is the one other program; `clippy.toml` forbids `Command::new` everywhere else. The lint is one lint for every forbidden method, so an `#[expect(clippy::disallowed_methods)]` that excuses one method also hides any other forbidden call in the same item: put it on the smallest item, a `let` statement where one will do.

CI runs `fmt --all --check`, `clippy --workspace --all-targets --features tilth/panic-probe -D warnings`, the tilth-core publish dry-run, a warning-free `cargo doc` of both crates, the release-profile panic and deep-nesting tests and a `cargo check` of both crates on their declared `rust-version` on Linux on every push/PR (`ci.yml`). Another `ci.yml` job lints `prompts/` and `AGENTS.md` with markdownlint and fails if `scripts/regen-agents-md.sh` would change `AGENTS.md`. `test.yml` runs `cargo test --workspace` on Linux, macOS and Windows when a push/PR touches the code, tests, prompts, toolchain, manifests or workflows. `semver.yml` runs `cargo semver-checks` on a PR that touches `tilth-core`, and `release.yml` runs it before it builds. `release.yml` runs each packaged binary on its own platform with `scripts/check/release_smoke.py` before it publishes anything; a PR that changes the release pipeline runs its build and smoke jobs too. Every job has a `timeout-minutes`, and a new push to a pull request ends the run of the push before it; `tests/workflows.rs` fails on a workflow without either.

## Version bumps

`tilth` and `tilth-core` share one version. Update it in `Cargo.toml` (the package version and both `tilth-core` dependency lines, which pin it exactly with `=`), `crates/tilth-core/Cargo.toml`, `npm/package.json` and `garden.json`, then both lockfiles (`cargo update --workspace`, and `cargo update -p tilth -p tilth-core --manifest-path fuzz/Cargo.toml`). The version on main is the next release's: the first pull request that breaks `tilth-core`'s public API since the last release raises it, and `semver.yml` fails until it does. Tag with `v<version>` on main. `release.yml` refuses a tag that any of these disagree with, and publishes `tilth-core` to crates.io before `tilth`, because the binary depends on it by version.

Releases publish **two npm names** from the same `npm/` wrapper: the canonical unscoped `tilth` and the org anchor `@plotplot/tilth` (the `publish-npm` job renames the artifact and republishes with `--access public`). Both names have an OIDC trusted publisher on npmjs.com (`jahala/tilth` + `release.yml`), so releases need no token. `@plotplot/tilth` was bootstrapped with a one-time manual publish — npm cannot configure trusted publishing for a package that does not exist yet.

## MCP instructions

Server instructions sent via MCP protocol live in `prompts/`:

- `prompts/mcp-base.md` — base instructions for all modes (wired in as `SERVER_INSTRUCTIONS`)
- `prompts/mcp-edit.md` — appended in edit mode (wired in as `EDIT_MODE_EXTRA`)

`src/mcp/mod.rs` embeds both at compile time via `include_str!`. `AGENTS.md` is the user-facing copy; regenerate it via `./scripts/regen-agents-md.sh` after any change so both surfaces stay in lockstep. The tests `server_instructions_byte_lock` and `edit_mode_extra_byte_lock` in `src/mcp/mod.rs` check each string's byte length, its first and last sentence, a few sentences it must hold, and that it has no triple newline. An edit that changes the length or a pinned sentence fails them; an edit elsewhere of the same length passes. Update them alongside intentional prompt edits.

Changes to MCP instructions must be surgical — no bloat. Haiku is sensitive to:

- Instruction positioning (top-weighted — put important guidance first)
- Framing ("DO NOT" works better than "IMPORTANT:" for weaker models)
- Concrete examples (tool call patterns, not abstract descriptions)

No benchmark harness runs for tilth today: the in-repo one was retired in September 2026 (preserved under the `benchmark-archive` tag), and nothing replaced it. Decide an instruction or description change from evidence that is at hand: what agents that used tilth on real work did and reported, and the size of what an agent is sent. Say in the pull request what the evidence was. tilth publishes no cost, accuracy or turn figures.
