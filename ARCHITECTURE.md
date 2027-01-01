# How tilth is built

This is for someone who is about to change tilth. It explains how a question becomes an answer, where each part lives, and the decisions you would otherwise have to rediscover. What one module does is said in the `//!` heading it opens with, and the rules, with the tests that hold them, are in [CLAUDE.md](./CLAUDE.md).

## The shape

tilth is two crates in one Cargo workspace:

- **`tilth-core`** (`crates/tilth-core`) reads code and returns data: languages, syntax trees, outlines, imports, the directory walk, call sites and file dependencies.
- **`tilth`** (the root package) is the program: the command line, the MCP server, and everything that turns that data into text.

The library prints nothing. A change to the words of an answer therefore stays in the program. Other projects use the library, so the items at its root are a public API, and `crates/tilth-core/tests/api.rs` pins them. What only the program uses is listed in `tilth_core::program`, which promises nothing to anyone else.

Inside each crate, a module uses only those below it. `tests/structure/layers.rs` holds the order and says where a new module goes.

### From question to answer

Every tool works in the same four steps:

1. **A door reads the request.** The command line (`src/main.rs`) and the MCP server (`src/mcp/tools/`, a file per tool) turn their arguments into the same request type. A request that makes no sense cannot be built: a section of a batch of files, for example.
2. **`answer` does all the reading.** Files, git, the walk of the project. The result is plain data.
3. **`fit` cuts the data to the token budget.**
4. **`print` turns it into text.** It reads nothing, and tests delete the files before they print to prove it.

A search is the best place to see this. Both doors call `search::answer`, so a breakpoint there catches everything.

### The budget

An answer has a budget of 24,000 tokens (`DEFAULT_BUDGET`) unless the caller gives another. A token is counted as four bytes.

One rule holds for every tool: **a larger budget never shows less.** Each tool puts the pieces of its answer in one order, by how much each tells the reader, and `fit` keeps the longest beginning of that order that fits. The order does not depend on the budget, which is what makes the rule true. Headers, warnings and the line that says what was left out are always printed.

An answer that leaves something out says how much, and how to get it.

## The two doors

### Command line

`tilth <query>` has to guess what the query is. `src/classify.rs` does it by shape alone, in a fixed order of rules, and the order is the policy: a pattern between slashes comes before a glob, because `[` and `*` appear in both. The rules look at the disk only when the query is shaped like a file. Where the shape settles nothing, `search::answer` tries in turn: symbol, then text. `--kind` skips the guess.

`run` in `main.rs` returns an `Output` or a `Failure`, and `main` alone prints and exits. Each exit code has one meaning, defined in `src/exit.rs`.

### MCP server

`src/mcp/` is a loop that reads one JSON message per line from stdin and answers them in order. It is written by hand and uses no framework. These decisions shape it:

- **The server remembers nothing about what it has shown.** One server can serve a chat, its subagents and other chats, and none says what it still has in its context. A wrong "shown earlier" costs an agent a round trip or leaves it without the code, while a repeated answer costs its tokens once. So the same call gives the same answer. Within one answer, a body is printed once.
- **A relative path needs a `root`.** The server cannot see the agent's working directory, so it refuses to guess.
- **The project root** is `--scope`, or else the first usable folder the client names (`roots/list`), or else the project around the launch directory. Some hosts start the server in `/`. The file system's root and the home folder are never searched unless a call names them, since a walk of either only ends at the time limit.
- **A call has 90 seconds.** Each runs on a thread of its own. Rust cannot stop a thread safely in the middle of a parse, so a late one is abandoned: its walks stop at their next file through a shared flag (`Cancel`), and the server refuses new calls while 8 abandoned threads still run.
- **A write is never abandoned.** The agent would be told that it failed, and then write twice. `tilth_write` runs to its end, and only its search for affected callers has the time limit.
- **A panic costs one call.** It is caught, and the server goes on. This needs the release profile to unwind.

An argument that a tool does not know is refused, with the nearest one it does. The names come from the schemas in `src/mcp/tools/definitions.rs`, and a test compares those with what each tool reads.

The instructions every agent receives are in `prompts/`. They open with a short summary of the project (`src/overview/`), which stops after 250 ms and leaves out what it has not finished.

## Reading code

### Languages

Each language has a file in `crates/tilth-core/src/lang/`. Its `LangSpec` holds everything that is true of that language alone: file endings, grammar, what defines a name, what a call looks like, how imports resolve, where tests are. Shared code asks `spec(lang)` and never which language it has. `tests/structure/languages.rs` fails on any that does.

What a syntax node defines is a table, `Definitions`. A row pairs a kind of node with a `Thing`: a function, a class, a field. The label, the rank and the outline's word for it follow from the thing. Search, outlines and the scope of a line all read this one table, so they cannot disagree about what a definition is.

### Parsing

All parsing goes through `parser::tree`. It guards against three things a grammar can do:

- **Run away on broken input.** 57 bytes once took the Kotlin grammar 37 seconds. The parser's work is counted and stopped at a limit. It counts work and not time, so that a file gives the same answer on any machine.
- **Nest too deeply.** tilth walks trees by recursion, and an overflowing stack ends the process. A tree of more than 1,000 levels is refused. The deepest of 36,000 real files had 742.
- **Lose its way in a merge conflict.** The text is parsed again without the conflict markers, with both sides or with the one that reads best. An answer names a side that could not be read.

Files over 500 KB are not parsed. If one contains the name you look for, the answer says so. Text search has no such limit.

Bytes become text in one place (`source::into_text`). A zero byte in the first 512 means a binary file, and in any other file, bytes that are not UTF-8 become `U+FFFD`. An edit reads strictly and refuses such a file, because it has to write it back.

### Walking the project

All walks use `search/walk.rs`, so every tool sees the same files. Build and dependency folders are skipped. `.tilthignore` always counts and `.gitignore` only when asked, because agents often need files that Git ignores. A `glob` can narrow a walk, and can never bring back what is ignored.

Walks run in parallel and return their results in path order. The same question gives the same bytes every time, and totals are exact.

### Caches

Two caches live between calls: syntax trees and outlines (`cache.rs`), and a small filter per file that says which names it cannot contain (`bloom.rs`). The filter spares most files a parse.

Both answer only for the exact text they were made from, checked by a fingerprint of the text. Modification times are not trusted: `cp -p` and `tar -x` change a file and set the old time back. Each cache has a size limit, and starts over when it reaches it.

## Finding things

### Symbols

A symbol search reads every file once. It collects definitions from the syntax tree and other uses of the name as whole words. `Context.reset` is split into an owner and a name; the owner can be a type, a module or a file.

`rank.rs` orders the matches. A definition in the project's own code comes before one in a test or example, whatever their scores, and definitions come before uses.

### Calls, and what a name means

tilth does not know types, so it cannot always know which function a call reaches. How sure it is depends on how the call is written:

| The call | What tilth concludes |
|---|---|
| `run()`, `till.open()` where `till` is a module | what the file defines or imports under that first name |
| `self.run()`, `this.run()` | a method of the type around the call |
| `pool.get()` on a value | only the name is known: the answer is marked `by name` |

An import can also rule a call out. `errors.New()` in a file that imports Go's own `errors` is no call of the project's `New`. It is left out and counted in one line. When in doubt, a call stays in.

The same rules serve callers, callees, `grok`, dependencies and the warning after an edit. They live in `crates/tilth-core/src/search/`: `scope.rs` for what is around a line, `form.rs` for what the form of a call says, `leads.rs` for where imports lead, and `deps/bound.rs` for names a file gives a meaning of its own.

### Dependencies

`deps` answers two questions about a file. What it uses comes from its imports, resolved to files by the rules of its language, with the names it takes from each. What uses it takes two walks: one finds the files that import it, also through files that pass its names on, and one finds the files that call its names or use its types.

Each row says how sure it is: `imports it`, `same package` or `by name`. In Java, Kotlin, Scala, C#, PHP and Elixir an import names a type or a package and no file, so tilth ties uses to the target by package and name. The files a target uses are found by the same reading the other way round: a third walk, of the whole repository, reads what each file says it is in. Swift's files say no such thing, so there the answer says that the imports were not looked up.

## Showing files

A file read is shown whole when it is small (about 6,000 tokens) and as an outline when it is large, if the outline saves enough to be worth it. `src/read/file.rs` decides, from cheap checks to dear ones: is it there, is it empty, is it binary, generated or minified by its first bytes, and only then is it read whole. Sections and logs are streamed, so a file of several gigabytes costs little memory.

JSON, YAML and TOML have a reader of their own (`crates/tilth-core/src/data/`). They are no `Lang`, or a YAML key named `run` would turn up as a definition of `run`.

## Changes

### Diff

`src/diff/` asks git for the changed lines, outlines both versions of each file, and matches their symbols: by name, then by the same text, then by similar text. This is how it can tell a renamed or moved function from a deleted one. Each changed line belongs to the innermost symbol that holds it.

All git commands go through `src/git.rs`. It pins the settings that change git's output, so your configuration never changes an answer, and it keeps text from a caller apart from options.

### Write

An edit names lines by number and by a short hash of their text (`42:a3f`). If the hash no longer matches, nothing is written and the agent sees the lines as they are now. The file is compared again just before the new version takes its place.

Every write must land inside the call's `scope` or `root`, or else the server's root. `place.rs` checks it after following links, and no write can be made without its answer. One failed file does not stop the others.

After an edit, tilth reports syntax errors the edit introduced, and callers of any function whose signature it changed (`src/blast.rs`). That search stops at 50 calls per function to stay fast, and then says `at least`.

## Errors

A failure is a typed value from where it happens to the door that prints it. `tests/typed_errors.rs` holds this. Only a door turns it into words, and the type decides the exit code.

## Adding something

| To add | Do this |
|---|---|
| a language | Add it to `Lang` in `types.rs`, write `lang/<name>.rs`, and add its arm in `lang/table.rs` and its place in `tests/structure/layers.rs`. The build fails until every question about it is answered. Then add a source to `tests/definitions/` and one to `crates/tilth-core/tests/calls/`. |
| an MCP tool | Its schema in `definitions.rs`, its arm in `dispatch_tool`, and its door in `src/mcp/tools/`. Give it the four steps above. |
| a kind of query | A variant of `Find`, its rule in `classify.rs`, and its arm in `search::answer`. |
| an agent for `tilth install` | A row in `HOSTS` (`src/install/hosts.rs`) and a line in `guide/agents.md`. |
| a data format | A variant of `DataFormat`, and a file beside `data/toml.rs`. |

## Known limits

- **A file reached by two paths matches twice.** Walks follow symbolic links, and two paths to one file are two files to them. Name one of the paths in `.tilthignore`.
- **Work that is not a walk cannot be stopped.** After a time limit, a git command or the parse of one file runs to its end on its abandoned thread.
