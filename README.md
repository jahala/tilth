# tilth

[![CI](https://github.com/jahala/tilth/actions/workflows/ci.yml/badge.svg)](https://github.com/jahala/tilth/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/tilth.svg)](https://crates.io/crates/tilth)
[![npm](https://img.shields.io/npm/v/tilth.svg)](https://www.npmjs.com/package/tilth)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/jahala/tilth/badge)](https://scorecard.dev/viewer/?uri=github.com/jahala/tilth)

**Smart code reading for humans and AI agents.**

tilth answers questions about code that text search can't: where a symbol is defined, who calls it, what depends on a file, and which functions a commit changed. It runs on the command line and as an MCP server.

It parses the source with [tree-sitter](https://tree-sitter.github.io) when you ask. There is no index to build, no language server to run, and nothing leaves your machine.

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
...
```

<sub>From [Gin](https://github.com/gin-gonic/gin), shortened.</sub>

## Install

```bash
cargo install tilth --locked
# or
npm install -g tilth
```

Prebuilt binaries for macOS, Linux and Windows are on the [releases page](https://github.com/jahala/tilth/releases).

## Usage

| Command | Shows |
|---|---|
| `tilth <file>` | the file, or an outline with line numbers if it is large |
| `tilth <file> --section 45-89` | those lines, or a Markdown section by its heading |
| `tilth <symbol>` | definitions first, then usages |
| `tilth <symbol> --callers` | the call sites, and the function each is in |
| `tilth grok <symbol>` | signature, docs, source, callers, callees and tests in one answer |
| `tilth <file> --deps` | what the file uses, and what uses it |
| `tilth diff [<ref>]` | changes by function, and whether a signature changed |
| `tilth "some text"` | text matches; `"/a regex/"` and `"*.glob"` work too |

The [command-line guide](./guide/cli.md) covers the options, exit codes and ignore files.

## Use it with an AI agent

```bash
tilth install claude-code
```

This registers the MCP server with the agent. It supports 23 agents, among them Claude Code, Cursor, VS Code, Codex, Gemini CLI and Zed. Add `--edit` to give the agent an edit tool that refuses to replace lines that changed since the agent read them.

The [agent guide](./guide/agents.md) lists every supported agent, and how to set up any other.

## Limits

- **Syntax, not types.** tilth does not know what type a value has. Where only the name of a method ties a call to a definition, the answer is marked `by name`, and may be about another method of that name.
- **Static code only.** Reflection, dependency injection and names in strings are not followed.
- **17 languages:** Rust, TypeScript, TSX, JavaScript, Python, Go, Java, Scala, C, C++, Ruby, PHP, C#, Swift, Kotlin, Elixir and Bash. Any other text file can be read and searched as text.

## Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md), and [ARCHITECTURE.md](./ARCHITECTURE.md) for how it is built. If tilth is useful to you, you can [buy me a coffee](https://buymeacoffee.com/jahala).

## License

[MIT](./LICENSE). *Tilth* is soil that has been prepared for planting.
