# tilth

Rust MCP server + CLI for AST-aware code intelligence. Tree-sitter outlines, symbol search, callers/callees, file-level deps analysis. Replaces grep/cat/find for AI agents with structured, token-efficient output.

## Project structure

A Cargo workspace of two crates. `crates/tilth-core` is the parsing substrate as a library: it returns data. The root package is the `tilth` binary: the CLI, the MCP server, and everything that turns that data into text. Other crates depend on `tilth-core` too, so its root re-exports are a public API (`crates/tilth-core/tests/api.rs` pins them).

| `crates/tilth-core/src/` | |
|---|---|
| `lang/` | What is true of one language, in a file per language, and the shared pieces those files are made of. |
| `imports/` | Imports as data, and the files they name. |
| `data/` | The keys and items of JSON, YAML and TOML. |
| `search/` | Questions asked across files: the walk, call sites, callees, enclosing scopes, and in `deps/` what a file uses and what uses it. |
| `program.rs` | What the binary uses beyond the public API. |

| `src/` | |
|---|---|
| `mcp/` | The MCP server: messages, sessions, the time limit of a call. `tools/` has one door per tool. |
| `read/`, `search/`, `list/`, `deps/`, `grok/`, `diff/`, `write/` | One folder per tool. |
| `overview/` | The project summary an MCP session opens with. |
| `install/` | `tilth install <host>`: tilth's entry in a host's config. |

| Elsewhere | |
|---|---|
| `prompts/` | The MCP server's instructions. `AGENTS.md` is generated from them. |
| `guide/` | What a user looks up: the command line, and the agents tilth installs into. The README says what tilth is and links here; detail goes in a guide. |
| `npm/` | The npm wrapper: its postinstall downloads the binary, `run.js` starts it. |
| `garden.json` | What tilth is to the tools that install it beside others. `tests/mcp/garden.rs` holds it to the code; the release archives carry it and `skills/SKILL.md`. |
| `scripts/fixtures/` | `setup_repos.py` clones four real repositories at pinned commits, for the examples in the README and the checks below. |

Every module opens with a `//!` heading that says what it is for, and that is the one place it is said. To see them all:

```bash
grep -rm1 '^//!' src crates/tilth-core/src
```

Each tool is built the same way: a door (`src/main.rs`, or a file in `src/mcp/tools/`) builds a request; every read happens next, into an answer that is plain data; `fit` cuts it to the budget, so that a larger budget never shows less; `print` writes it and reads nothing. `ARCHITECTURE.md` says why the parts are as they are.

## Rules, and what holds them

| Rule | Held by |
|---|---|
| Every module opens with a heading. | `tests/structure/heads.rs` |
| A module uses only the modules below it. A new module gets its place in the order. | `tests/structure/layers.rs` |
| What is true of one language is in its file under `lang/`; shared code reads it through `spec(lang)`. | `tests/structure/languages.rs` |
| The binary takes a documented item from the library's root, and any other from `tilth_core::program`, which names each one. | `tests/structure/program.rs`; an item nothing uses is dead code to the compiler |
| A line is a `u32` from 1, a tree's row a `usize` from 0, and only `lines.rs` turns one into the other. | `tests/structure/lines.rs` |
| A range of lines is a `LineRange`, never a pair. | nothing yet |
| A printer reads nothing. | a test beside each `print.rs` and `src/diff/format.rs` |
| A function that can fail returns a typed error; only a door turns it into words. | `tests/typed_errors.rs` |
| A lint's exception is an `#[expect(lint, reason = "by design: …")]`, never an `allow`. Code that breaks a lint for no such reason is fixed. | `allow_attributes`, `tests/expect_reasons.rs` |
| A workflow has a time limit per job, and a new push ends the run before it. | `tests/workflows.rs` |
| Each exit code means one thing. | `tests/cli_output.rs` |
| What `ARCHITECTURE.md` and this file name is there. | `tests/structure/documents.rs` |

Some things are done in one place only. `clippy.toml` forbids the standard library's way everywhere else, and says why:

| To | Go through |
|---|---|
| read a file | `source::OpenFile`, or `read_source` beside it |
| make text of bytes | `source::into_text`; the hash-anchored writes alone read strictly, with `source::read_to_string` |
| print a path | `shown::path`; code that matches a name compares its bytes (`as_encoded_bytes`) |
| resolve a path | `canonical::path` |
| walk a folder | `walk` |
| parse | `Parsed::new`, or `parser::tree` for a grammar that is no `Lang` |
| run git | `Git` in `src/git.rs`; the pager in `main.rs` is the one other program |
| read the environment, or the working directory | `config::env_var`, `config::launch_dir`; neither is ever changed |
| write a result, or a diagnostic | `write_stdout` or the MCP transport's writer, `diag::emit` |
| end the process | return a `Failure` to `main` |

An `#[expect(clippy::disallowed_methods)]` excuses every forbidden call in its item, so put it on the smallest one: a `let` statement where one will do. A helper function in `tests/*.rs` needs its own `#[expect]` to unwrap or print; a `#[test]` function and a `#[cfg(test)]` module do not.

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
cargo test --release --features panic-probe --test mcp -- panic:: nesting::  # the MCP server survives a panic and the deepest tree a file gets, in the profile that ships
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

`tests/answers/` holds the exact text of the tools' answers, one file each: searches, reads, listings, diffs, writes, deps, grok, maps, and what is said of each line of a source in each of 17 languages (`tests/definitions/`). `src/mcp/pinned_tests.rs` compares them on every test run, and fails with the answer's name and the lines that changed. A change meant to change output re-pins them with the command above, so its pull request shows the difference. `crates/tilth-core/tests/calls/` holds a source for each language in which every line that calls says so in a comment.

The toolchain is pinned in `rust-toolchain.toml`. Clippy's lints change between releases, so bumping it is a pull request of its own that re-runs clippy. The file lists no components: a local checkout adds them with `rustup component add clippy rustfmt`. `rust-version` in the root `Cargo.toml` is the oldest Rust both crates build on; a change that needs a newer one raises it in the same pull request, or CI's `rust-version` job fails.

| Workflow | Runs |
|---|---|
| `ci.yml` | On every push and pull request, on Linux: format, clippy, docs without a warning, the library's publish dry-run, the release-profile panic and nesting tests, both crates on their `rust-version`. It lints `prompts/` and `AGENTS.md`, and fails if `AGENTS.md` is not what its script makes. |
| `test.yml` | `cargo test --workspace` on Linux, macOS and Windows, when the code, tests, prompts, documents, toolchain, manifests or workflows change. |
| `fuzz.yml` | Each target in `fuzz/`, on a pull request that changes the code it tests. |
| `semver.yml` | `cargo semver-checks`, when `tilth-core` changes. |
| `release.yml` | On a tag: the checks above on the version, a build per platform, and `release_smoke.py` on each packaged binary before anything is published. A pull request that changes the release runs its build and smoke jobs too. |

## Version bumps

`tilth` and `tilth-core` share one version. Update it in `Cargo.toml` (the package version and both `tilth-core` dependency lines, which pin it exactly with `=`), `crates/tilth-core/Cargo.toml`, `npm/package.json` and `garden.json`, then both lockfiles (`cargo update --workspace`, and `cargo update -p tilth -p tilth-core --manifest-path fuzz/Cargo.toml`). The version on main is the next release's: the first pull request that breaks `tilth-core`'s public API since the last release raises it, and `semver.yml` fails until it does. Tag with `v<version>` on main. `release.yml` refuses a tag that any of these disagree with, and publishes `tilth-core` to crates.io before `tilth`, because the binary depends on it by version.

Releases publish **two npm names** from the same `npm/` wrapper: the canonical unscoped `tilth` and the org anchor `@plotplot/tilth` (the `publish-npm` job renames the artifact and republishes with `--access public`). Both names have an OIDC trusted publisher on npmjs.com (`jahala/tilth` + `release.yml`), so releases need no token. `@plotplot/tilth` was bootstrapped with a one-time manual publish — npm cannot configure trusted publishing for a package that does not exist yet.

## MCP instructions

Server instructions sent via MCP protocol live in `prompts/`:

- `prompts/mcp-base.md` — base instructions for all modes (wired in as `SERVER_INSTRUCTIONS`)
- `prompts/mcp-edit.md` — appended in edit mode (wired in as `EDIT_MODE_EXTRA`)

`src/mcp/mod.rs` embeds both at compile time via `include_str!`. `AGENTS.md` is the user-facing copy; regenerate it via `./scripts/regen-agents-md.sh` after any change so both surfaces stay in lockstep. Tests in `src/mcp/mod.rs` hold each string's first and last sentence and the few rules agents were seen to need: an edit that means to change one changes its test too.

Changes to MCP instructions must be surgical — no bloat. Haiku is sensitive to:

- Instruction positioning (top-weighted — put important guidance first)
- Framing ("DO NOT" works better than "IMPORTANT:" for weaker models)
- Concrete examples (tool call patterns, not abstract descriptions)

No benchmark harness runs for tilth today: the in-repo one was retired in September 2026 (preserved under the `benchmark-archive` tag), and nothing replaced it. Decide an instruction or description change from evidence that is at hand: what agents that used tilth on real work did and reported, and the size of what an agent is sent. Say in the pull request what the evidence was. tilth publishes no cost, accuracy or turn figures.
