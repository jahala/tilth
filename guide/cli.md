# The command line

`tilth --help` lists every option. This page explains the ones that need it.

## What a query means

tilth decides by its shape: an existing file is read, one identifier is a symbol, `*.rs` lists files, `/pattern/` is a regular expression, and anything else is text. `--kind symbol|content|regex|callers` decides for it.

`Context.reset` or `Engine::run` finds the symbol that a type or module holds. `"Foo, Bar"` looks up to five symbols at once.

## Options

| Option | What it does |
|---|---|
| `--scope <dir>` | look in this folder or file |
| `--glob "*.rs"` | look only in these files; `"!*.md"` leaves some out |
| `--expand=5` | add the source of the first 5 matches |
| `--full` | show up to 100 matches in place of 10, or a whole file in place of its outline |
| `--budget 2000` | keep the answer to about this many tokens |
| `--json` | wrap the text of the answer in JSON |
| `--map` | an overview of the project's files and symbols |

When an answer leaves something out, it says how much and how to get it.

## What `by name` means

tilth reads how code is written, and does not work out types. For `pool.get()` it knows the name `get`, and not what `pool` is. The code itself often settles which definition is meant: an import, the same package, or a call on `self` or `this`. Where it does not, the answer is marked `by name`: check it before you rely on it.

## Which files it reads

A file over about 6,000 tokens comes back as an outline on a terminal, and whole when you pipe it. Markdown, JSON, YAML and TOML files have outlines too, of their headings or keys. Binary, generated and minified files are named and not printed.

A search looks at every file, also those that Git ignores, and skips common build and dependency folders such as `node_modules` and `target`.

- `--respect-gitignore`, or `TILTH_RESPECT_GITIGNORE=1` in the environment, leaves out what Git ignores.
- A `.tilthignore` file, written like a `.gitignore`, leaves out files for tilth alone.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | the command did its work; a search without matches is an answer too |
| 1 | it failed on the way: git, the system, the output or the MCP server |
| 2 | something it names is not there: a file, a folder, a symbol, a definition, a heading or lines of a file, a revision |
| 3 | it cannot be taken as written: an unknown flag, a malformed value, flags that exclude each other, a file for a folder or a folder for a file |
| 4 | something it names may not be read |

## Speed

Median of 15 runs of the release build (main after v0.10.1) on an Apple M5 Pro. Each time includes starting the program, which an MCP server does once.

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
