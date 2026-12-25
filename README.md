# tilth

[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/jahala/tilth/badge)](https://scorecard.dev/viewer/?uri=github.com/jahala/tilth)

**Smart code reading for humans and AI agents.** tilth parses your code with tree-sitter and answers questions that text search can't. It shows where a symbol is defined, who calls it, what it calls, what depends on a file, and what changed at function level.

tilth is one binary. It works as a command-line tool and as an MCP server, which is how most agent hosts connect to tools. It builds no index and needs no setup.

```
$ tilth fastapi/dependencies/utils.py
# fastapi/dependencies/utils.py (1026 lines, ~9.6k tokens) [outline]

[1-]   imports: dataclasses(2), inspect, sys, collections.abc, contextlib, and 21 more
[71-75]      var multipart_not_installed_error
[76-83]      var multipart_incorrect_install_error
[86-110]     def ensure_multipart_is_installed() -> None
[113-125]    def get_parameterless_sub_dependant(*, depends: params.Depends, path: str) -> Dependant
...
[203-215]    def _get_signature(call: Callable[..., Any]) -> inspect.Signature
[218-232]    def get_typed_signature(call: Callable[..., Any]) -> inspect.Signature
...
```

Small files come back whole. Large files come back as an outline with line ranges. Ask for the part you need with `--section`:

```bash
tilth fastapi/dependencies/utils.py --section 218-232
tilth docs/guide.md --section "## Installation"
```

The examples in this README are real output from the [FastAPI](https://github.com/fastapi/fastapi) and [Gin](https://github.com/gin-gonic/gin) repositories. Lines marked `...` are cut for length.

## Search finds definitions first

````
$ tilth get_typed_signature --scope fastapi --expand=1
# Search: "get_typed_signature" in fastapi — 2 matches (1 definition, 1 usage)

### dependencies/utils.py:218-232 [definition]

```dependencies/utils.py:218-232
 218 | def get_typed_signature(call: Callable[..., Any]) -> inspect.Signature:
 219 |     signature = _get_signature(call)
 220 |     unwrapped = inspect.unwrap(call)
 ...
 232 |     return typed_signature
```

-- calls --
  _get_signature  dependencies/utils.py:203-215  def _get_signature(call: Callable[..., Any]) -> inspect.Signature
  get_typed_annotation  dependencies/utils.py:235-241  def get_typed_annotation(annotation: Any, globalns: dict[str, Any]) -> Any

### dependencies/utils.py:277 [usage in function get_dependant]
-> [277]       endpoint_signature = get_typed_signature(call)

(~305 tokens)
````

tilth uses the syntax tree to tell a definition from a mention, and it lists definitions first. Each match shows its line and names the function, class or section it is in, so you can see where you are without reading the file.

An expanded definition ends with a `-- calls --` footer. It lists the functions the definition calls, each with its file, line range and signature. An agent can follow a call chain from there without searching again.

A callee is there because of how the call is written. `run()` and `tax.rate()` are what the file defines or imports under those names, and `self.run()` is a method of the type around it. For `pool.get()` tilth does not know the type of `pool`. It then shows a `get` only when one type in reach has it, and marks the row `(by name)`. The other names it leaves out, and counts them: `... and 2 more by name only`.

A qualified name such as `Engine::handleHTTPRequest` or `Context.reset` finds the definition that type holds, in search and in grok. A qualifier that names a module or package (`gin.New`, `crate::search::symbol::search`) finds the function at the top level of that module, and `Self::new`, `self.run` or `this.handle` find the name in whichever type holds it. Its usages are the lines that spell the qualified name, and the header says so: a call through a receiver, such as `e.run()`, is found by `--callers`.

When a search finds more than it shows, the header says so, for example `10 of 43 matches`, and the answer lists where all 43 are, a row per file:

```
## Every location
src/router.rs:12,40-42
tests/router.rs:7
```

The list takes at most 1,000 tokens. When every location costs more than that, it counts the matches in each file instead, most first, and says how many files it leaves out; the heading says which it is. Two matches on one line are one location. The total counts every match in scope, and the same search gives the same answer every time. Add `--full` to raise the limit from 10 to 100.

### Expanded search

On the command line, search returns compact results. `--expand` adds the source of the top matches:

```bash
tilth ServeHTTP --scope . --expand       # top 2
tilth ServeHTTP --scope . --expand=5     # top 5
```

The value needs the equals sign. In MCP mode, `expand` defaults to 2.

### Multi-symbol search

Look up several symbols in one call:

```bash
tilth "ServeHTTP, HandlersChain, Next" --scope .
```

Each symbol gets its own block of results, up to five, and a repeated name counts once. The same list works with `--callers`. The expand budget is shared across them, with at least one expansion per symbol; `--expand=0` shows none.

### Callers

Find every call site of a symbol. tilth matches calls on the syntax tree, so comments and strings that mention the name are left out.

```
$ tilth isTrustedProxy --callers --scope .
# Callers of "isTrustedProxy" in ~/gin — 5 call sites

## context.go:1011 [caller: Context.ClientIP]
-> trusted = c.engine.isTrustedProxy(remoteIP)
...
## gin.go:496 [caller: Engine.validateHeader]
-> if (i == 0) || (!engine.isTrustedProxy(ip)) {
```

Each call site is labelled with the definition it sits in (a function, a type or a variable), qualified by its type. A label can be passed back as the target: `--callers Engine.validateHeader` finds the calls of `validateHeader`. When a call is not written through `Engine` (as `Engine.validateHeader()`, or `self`, `Self`, `this` or `cls` inside `Engine`'s own methods), it may be another type's method, so a line under the header starts with `By name:` and says that what each call is called on is not checked. A top-level function is called for certain by its bare name or through its module. `tilth grok` notes its callers and its tests the same way, and so does the blast radius after an edit. When there are more than 10 call sites, the header says `10 of N call sites` and a last line counts the rest. `--full` raises the limit to 100.

A call that the file's own imports lead to something else is left out, and one line counts what is: ``> 73 calls of `New` left out: the imports of their files lead them to another definition of the name.`` That is `errors.New()` in a Go file that imports `errors`, or `Path::new()` after `use std::path::Path`. Every call the imports do not settle stays, such as one on a value (`c.New()`). An import of Go, Rust or Python can say that it leaves the project, and so can a `node:` import of JavaScript or TypeScript. In the other languages every call stays.

In MCP mode, use `kind: "callers"` on `tilth_search`.

### File dependencies

See what a file uses and what uses it. This is worth a look before you rename or remove an export.

```
$ tilth recovery.go --deps
# Deps: recovery.go — 4 local, 0 external, 5 dependents

## Uses (local)
context.go                     Context
debug.go                       IsDebugging
gin.go                         HandlerFunc
internal/bytesconv/            BytesToString

## Used by
gin.go:239                     Default              → Recovery (same package)
ginS/gins.go:7                 imports it

## Used by (tests)
benchmarks_test.go:22          BenchmarkRecoveryMiddleware → Recovery (same package)
benchmarks_test.go:36          BenchmarkManyHandlers → Recovery
recovery_test.go:22            TestPanicClean       → RecoveryWithWriter (same package)
...
```

"Uses (local)" lists each file that the file imports, or reaches by a path it writes out in its code (`crate::tax::rate()`), with the names it takes from it: those the import binds, and those it reaches through them (`render` for `view.render()` after `import view`, `Till` and `open` for `Till::open()` after `use crate::shop::Till`). An import of every name (`from lib import *`, a C `#include`, a Ruby `require_relative`) gives those of the file's names that the target uses. A line lists the first 25 names and counts the rest. A method called on a value (`till.ring()`) is not listed, since the file does not say what type the value has. A Go file also uses the files beside it in its package, which need no import. A Go import names a package, so a package of the module shows once, as its directory (`internal/bytesconv/`), with the names used from any of its files. In Ruby an import is a `require`, `require_relative`, `load` or `autoload`, found on the load path the project's gemspecs and Gemfile give. In PHP it is an `include` or `require` of a path the file spells out from `__DIR__`; a class reached through `use` is not resolved to its file.

"Used by" lists the files that call the file's names or use its types, and the files that import it and do neither (`imports it`), also through a file that passes its names on (`imports it through …`): by `export { a } from`, a later `export { a }`, CommonJS `module.exports = require(…)` or `Object.assign(module.exports, require(…))`, TypeScript `export = require(…)`, Rust `pub use`, or a Python module that imports them. The dependents an import confirms come first, together with the files in the file's package, which reach it without an import (`same package`: a Go file of its directory with the same `package` clause, a Java, Kotlin or Scala file that declares the same package, or a C# or PHP file in the same namespace). Then come the dependents found by a name alone, the name that the fewest other files define first: a call of `settle` that only this file defines says more than one of `new` that forty do. Each row says how its names reach the file, where that differs from the row above: `imports it` when an import of the file, or of a file that passes it on, binds the first name the call is written with, and the file gives that name no other meaning there (`helper()` after `from lib import helper`, `lib.helper()` after `import lib`, `json.API.Marshal()` after a Go import of the package, `foo::Widget::new()` after `mod foo;`), `same package`, or `by name`, since such a call may reach another function of the same name. A call on a value (`w.render()`) is `by name` even in a file that imports the file, and a file whose imports bind none of its calls keeps an `imports it` line of its own. A file's rows follow its callers in line order, one for each caller and way its names reach the file. What a test file does is under "Used by (tests)", and so is what the tests inside an application file do (Rust's `#[test]` functions, and any item under a `#[cfg(test)]` or a `#[cfg(all(test, …))]`), so one file can have rows under both. A row starts at the line of its first call and says each name once: with the line of its own first call where that is another, and with how many calls it has where they are more than one (`Recovery ×3, New:41`), a caller's calls of it on one line counted once. In Rust, a name the file does not declare `pub` is not looked for in the files of other Cargo packages, which cannot use it, except in a file that compiles it as its own module through `#[path]`. It lists the first 15 confirmed dependents and the first 5 found by name, and counts the rest. The count of those by name says how many of them use a name no other file defines, or how many other files define the names (`... and 116 more by name only, each by a name that 41 to 44 other files define too`). Of one dependent it lists the first 10 rows of callers, and a last row sums up the others: how many there are, the names they call and where each is called first (one such row for each way the names reach the file). Where a file can be used without an import tilth resolves, it lists every dependent found by name, since real ones are among them: in Java, Kotlin, Scala, Ruby, PHP, C#, Swift and Elixir, for a Go test file or a Go file outside a module, and for a C or C++ source file, whose header is what others include. `--full` lists every dependent, row and name, and so does `full` on `tilth_deps`. The header counts the dependents found by name (`3 dependents, 1 of them by name only`), and the note under it stays under any budget.

A use of a type is its name in a signature, after `extends`, before a static member, or in any other place where the language lets a type stand. It is searched for in the languages that name another file's types without a path to the file: Java, Kotlin, Scala, C#, PHP, Go, Elixir, Swift and Ruby. The language's own rules say which type the name means. In Java, Kotlin and Scala that is the one an import, the package or a written-out name gives, in C# and PHP the one a `using` or `use`, the namespace or a written-out name gives, in Go the one its package gives, and in Elixir the full name or its alias. A name none of these ties to the file is no dependent, and neither is one the file defines itself. In Swift and Ruby no file says which definition a name means, so a use is `by name`, but in Ruby for a file that requires the target. So is a C# name that no `using` in its file ties, when another file has a `global using` of the namespace. A class named only in a string, as reflection, a configuration file or a dependency container does, is not found.

The file can be of any kind: a JSON file, a stylesheet or a picture that JavaScript imports, a table that C includes, a script without an ending. For a file that is not code, only imports are searched, and when none names it the answer says that a path in a string (`open("data.json")`) was not.

In MCP mode, use the `tilth_deps` tool.

### Grok a symbol

`grok` returns everything about one symbol in a single call: signature, doc comment, body, callees, callers, siblings and tests.

```
$ tilth grok get_typed_signature --scope fastapi
# grok: get_typed_signature [dependencies/utils.py:218]

## signature
def get_typed_signature(call: Callable[..., Any]) -> inspect.Signature

## body
...

## callees (2 internal, 5 extern)
  dependencies/utils.py
    _get_signature       [203-215]   def _get_signature(call: Callable[..., Any]) -> inspect.Signature
    get_typed_annotation [235-241]   def get_typed_annotation(annotation: Any, globalns: dict[str, Any]) -> Any
...

## callers (1)
  dependencies/utils.py
    [277]   in get_dependant()
```

The callees carry the same `(by name)` mark and count as the `-- calls --` footer. The callers section of a method carries the same line as `--callers` when a call may be another type's method of the same name.

In MCP mode, use the `tilth_grok` tool.

### Same call, same answer

In MCP mode tilth keeps no record of what it has shown. A host can run one server for several agents (a chat, its subagents, other chats on the same project), and none of them holds what another was sent, so a repeated call returns the full result again. Inside one response, a definition that comes up twice is printed once, and the second place says `[shown above]`.

## Structural diff

```
$ tilth diff HEAD~1
# Diff: HEAD~1 — 10 files; symbols: 8 changed and 17 new (~586 tokens)
...
## binding/bson.go (+30/−0, new, 4 symbols)
  [+]      bsonBinding                              L14  (new, 1 line)
  [+]      Name                                     L16  (new, 3 lines)
  [+]      Bind                                     L20  (new, 7 lines)
  [+]      BindBody                                 L28  (new, 3 lines)

## context.go (+11/−0, 4 symbols)
  [+]      MIMEBSON                                 L43  (new, 1 line)
  [+]      BSON                                     L1242  (new, 3 lines)
  [~]      Negotiate                                L1343  (body, 11→12 lines)
  [~]      Negotiate                                L1357  (body, 30→34 lines)
...
## go.mod (+9/−4)
...
```

The diff reports changes per function: what was added, what was removed, and whether a signature or only a body changed. A file with no changed function, such as a document, shows its line counts. Narrow it with `--scope`, or summarise a range of commits with `--log`.

## Why

I built tilth after watching AI agents make 6 tool calls to find one function: glob, read, "too big", grep, read again, read another file.

An agent with grep can find where a piece of text appears. To find out who calls a function, it has to read files and work out the answer, and that answer can be wrong without anyone noticing. tilth parses the code and computes the answer. The outline shows what is in a file, search shows where things are defined, and `--section` returns the lines you asked for.

## What it doesn't do

- tilth parses syntax. It does not resolve types.
- A callee marked `(by name)` can be the wrong one: tilth knows the name of the method, and not the type of the value it is called on.
- Callers and dependencies are matched by name. Only an import tells tilth apart two functions with the same name in different modules, and it cannot follow dynamic dispatch.
- A language without a tree-sitter grammar in tilth gets text search and plain file reading only.

## Install

```bash
cargo install tilth --locked
# or
npm install -g tilth
```

`cargo install` needs Rust 1.91 or newer.

Prebuilt binaries for macOS (arm64, x86_64), Linux (arm64, x86_64) and Windows (x86_64) are on the [releases page](https://github.com/jahala/tilth/releases).

### MCP server

```bash
tilth install claude-code      # ~/.claude.json
tilth install cursor           # ~/.cursor/mcp.json
tilth install windsurf         # ~/.codeium/windsurf/mcp_config.json
tilth install vscode           # .vscode/mcp.json (project scope)
tilth install claude-desktop   # macOS and Windows
tilth install opencode         # ~/.config/opencode/opencode.json
tilth install gemini           # ~/.gemini/settings.json
tilth install codex            # ~/.codex/config.toml
tilth install amp              # ~/.config/amp/settings.json
tilth install droid            # ~/.factory/mcp.json
tilth install antigravity      # ~/.gemini/antigravity/mcp_config.json
tilth install antigravity-cli  # ~/.gemini/config/mcp_config.json
tilth install zed              # ~/.config/zed/settings.json
tilth install copilot-cli      # ~/.copilot/mcp-config.json
tilth install augment          # ~/.augment/settings.json
tilth install kiro             # ~/.kiro/settings/mcp.json
tilth install kilo-code        # VS Code globalStorage (extension)
tilth install cline            # VS Code globalStorage (extension)
tilth install roo-code         # VS Code globalStorage (extension)
tilth install trae             # .trae/mcp.json (project scope)
tilth install qwen-code        # ~/.qwen/settings.json
tilth install crush            # ~/.config/crush/crush.json
tilth install pi               # ~/.pi/agent/mcp.json
```

Add `--edit` to turn on hash-anchored file editing (see [Edit mode](#edit-mode)):

```bash
tilth install claude-code --edit
```

For an MCP client that is not in the list, most clients take this entry under `mcpServers`. Some use another key or shape (`servers` in VS Code, `context_servers` in Zed, `mcp` in Crush, `amp.mcpServers` in Amp, a `"type": "local"` entry under `mcp` in opencode, TOML in Codex), so check your client's docs. `"command": "tilth"` works when tilth is on your `PATH`. `tilth install` writes the binary's absolute path instead, or `npx tilth` for an npm install:

```json
{
  "mcpServers": {
    "tilth": {
      "command": "tilth",
      "args": ["--mcp"]
    }
  }
}
```

For edit mode, use `"args": ["--mcp", "--edit"]`.

You can also call tilth from a shell. See [AGENTS.md](./AGENTS.md) for the MCP agent prompt, or [skills/SKILL.md](./skills/SKILL.md) for a Claude Code skill.

### Smaller models

Smaller models sometimes reach for their built-in Bash and Grep tools even when tilth is available. To make tilth the only route, turn off the tools it overlaps with:

```bash
claude --disallowedTools "Bash,Grep,Glob"
```

## How it decides what to show

| Input | Behaviour |
|-------|-----------|
| 0 bytes | `[empty]` |
| Binary | `[skipped]` with mime type |
| Generated (lockfiles, `@generated` markers) | `[generated — skipped]` |
| Minified (.min.js, dense long lines) | `[minified — skipped]` |
| Up to ~6,000 tokens | Full content |
| Over ~6,000 tokens | Structural outline with line ranges |

The rule counts tokens, not lines, so a 120-line module prints whole and a file of a few very long lines gets an outline.

The outline of a JSON, YAML or TOML file lists its keys and list items with their lines, from the top level down to the depth that fits. A cut one says how much each key leaves out (`steps: 2 of 9 items`), and lines that could not be read are named.

A search prints a line of up to 400 characters whole. A longer line, such as one in a bundle or a data file, prints as a 400-character window around the match and ends with the line's length: `…xxx needle xxx… [6011 chars]`.

When the output is piped to another program, the command-line tool prints the full file, the way `cat` would. MCP reads and terminal reads follow the table.

## Edit mode

Install with `--edit` to add `tilth_write` and switch `tilth_read` to hashline output:

```
42:a3f|  let x = compute();
43:f1b|  return x;
```

`tilth_write` takes one or more files in a single call. Each file uses one of three modes: `hash` (the default, which replaces lines at the hash anchors shown above), `overwrite` (the whole file, and create-only unless `overwrite: true`), and `append`. In hash mode the anchors must match the last read. If the file changed in the meantime, the hashes no longer match, and tilth rejects the edit and shows the current content:

```json
{
  "files": [
    {
      "path": "src/auth.ts",
      "edits": [
        { "start": "42:a3f", "content": "  let x = recompute();" },
        { "start": "44:b2c", "end": "46:e1d", "content": "" }
      ]
    }
  ]
}
```

Large files still come back as an outline first. Use `section` to get hashlined content for the part you need.

Inspired by [The Harness Problem](https://blog.can.ac/2026/02/12/the-harness-problem/).

## Usage

```bash
tilth <path>                      # read file (outline if large, whole when piped)
tilth <path> --section 45-89      # exact line range
tilth <path> --section "## Foo"   # markdown heading
tilth <path> --full               # force full content
tilth <symbol> --scope <dir>      # definitions + usages
tilth <symbol> --expand=5         # inline source for top 5 matches
tilth <symbol> --full             # up to 100 matches instead of 10
tilth <symbol> --callers          # find call sites (structural)
tilth grok <symbol>               # everything about one symbol
tilth <path> --deps               # what a file uses, and what uses it
tilth "TODO: fix" --scope <dir>   # content search
tilth "/<regex>/" --scope <dir>   # regex search
tilth <query> --kind content      # say the kind: symbol, content, regex or callers
tilth "*.test.ts" --scope <dir>   # glob files (the first 20, by path)
tilth <symbol> --glob "*.rs"      # search only files matching a pattern
tilth <query> --budget 2000       # cap the response at about N tokens
tilth <query> --json              # {"query", "output"}: the text view wrapped in JSON; also on grok and diff
tilth overview                    # the project summary MCP sends at start-up
tilth diff HEAD~1                 # structural diff (function-level)
tilth --map --scope <dir>         # codebase skeleton (CLI only)
```

`tilth --help` lists every flag. `--map` is a command-line feature only. It is not offered as an MCP tool, because in testing agents called it far more often than it helped.

The exit code tells a script how a command ended, whichever command it was:

| Code | Meaning |
|---|---|
| 0 | the command did its work; a search without matches is an answer too |
| 1 | it failed on the way: git, the system, the output or the MCP server |
| 2 | something it names is not there: a file, a folder, a symbol, a definition, a heading or lines of a file, a revision |
| 3 | it cannot be taken as written: an unknown flag, a malformed value, flags that exclude each other, a file for a folder or a folder for a file |
| 4 | something it names may not be read |

## Speed

Median of 15 runs of the release build (main after v0.10.1) on an Apple M5 Pro. Each time includes process startup. MCP mode pays startup once.

| Operation | Gin (130 files) | FastAPI (2,700 files) |
|-----------|-----------------|-----------------------|
| File read | 3 ms | 3 ms |
| Glob | 5 ms | 9 ms |
| Callers | 13 ms | 64 ms |
| Deps | 17 ms | 28 ms |
| Symbol search | 20 ms | 77 ms |
| Content search | 37 ms | 80 ms |
| Grok | 37 ms | 91 ms |
| Map | 52 ms | 184 ms |

Search walks the whole tree, so time grows with the size of the repository.

## What's inside

tilth is about 29,000 lines of Rust, plus as many again in tests, with no runtime dependencies.

- **tree-sitter** parses 17 languages: Rust, TypeScript, TSX, JavaScript, Python, Go, Java, Scala, C, C++, Ruby, PHP, C#, Swift, Kotlin, Elixir and Bash. tilth uses it for definitions, callees, callers and outlines. It also reads the keys and list items of JSON, YAML and TOML files, for their outlines alone. Dockerfile and Make files are recognised but not parsed.
- **ripgrep's crates** (`grep-regex`, `grep-searcher`) run content search.
- The **ignore** crate walks directories in parallel. By default tilth searches every file, including gitignored ones, and skips common build and dependency folders such as `node_modules`, `target`, `.venv` and `site-packages`.
- To honor `.gitignore`, `.ignore` and Git exclude rules as well, set `TILTH_RESPECT_GITIGNORE=1` before starting tilth, or pass `--respect-gitignore` on the CLI. Over MCP, `tilth_search` and `tilth_list` take `gitignore: true` or `false` to choose for a single call.
- A `.tilthignore` file uses the `.gitignore` syntax and is always honored, whatever the gitignore setting. It applies to its own directory and everything below, also when the search scope starts deeper. Use it for folders tilth should never search.
- **DashMap** holds the outline cache: for each file, its parsed tree and its outlines, kept only while the file holds the text they were made from. A file rewritten with its old modification time (`cp -p`, `tar -x`) is read anew.

Definitions and usages are searched in parallel through `rayon::join`. Callees are resolved when a definition is expanded. tilth finds the calls with tree-sitter queries and ties each to what it can mean in the file itself, in the files it imports and, in Go, in the rest of its package. The callers query runs the same patterns in reverse across the codebase, with a `memchr` pre-filter to skip files that cannot match.

tilth makes no network calls, so your code stays on your machine.

## A note on benchmarks

Earlier versions of this README carried a cost benchmark. It was measured on v0.5.0 with early-2026 models, and it no longer describes the tool or the models people use today. We have retired it and have not replaced it, so tilth makes no cost claim. The harness and its task definitions are preserved under the `benchmark-archive` tag.

## Name

**tilth** is the state of soil that has been prepared for planting. Your codebase is the soil, and tilth gives it structure so you can find where to dig.

## Support

[!["Buy Me A Coffee"](https://www.buymeacoffee.com/assets/img/custom_images/orange_img.png)](https://buymeacoffee.com/jahala)

## License

MIT
