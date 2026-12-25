# Contributing

Thanks for your interest. tilth is small and intentionally so — clean, focused changes are easiest to land.

## Workflow

1. Fork, branch, change.
2. Run the gates locally. The first time, add clippy and rustfmt to the toolchain `rust-toolchain.toml` pins:
   ```bash
   rustup component add clippy rustfmt
   cargo fmt --all --check
   cargo clippy --workspace --all-targets --features tilth/panic-probe -- -D warnings
   cargo test --workspace
   ```
   If your editor uses rust-analyzer, add its components to the pinned toolchain once too:
   ```bash
   rustup component add rust-src rust-analyzer
   ```
   A change to what a tool prints fails a test in `src/mcp/pinned_tests.rs`, which shows the lines that changed. If the change is meant, pin the new text and commit `tests/answers/` with it:
   ```bash
   TILTH_PIN_ANSWERS=1 cargo test -p tilth --lib pinned
   ```
3. Open a PR. Describe what changed and how to test it.

CI runs the same three checks on every push, the tests on Linux, macOS and Windows, plus a publish dry-run of `tilth-core` and the server's panic and nesting tests in the release profile (`cargo test --release --features panic-probe --test mcp -- panic:: nesting::`). Another job lints `prompts/` and `AGENTS.md`, and fails if `scripts/regen-agents-md.sh` would change `AGENTS.md`: after editing `prompts/`, run the script and commit its output.

## What helps

- **Small PRs.** Easier to review, easier to merge.
- **Conventional commits.** `fix: ...`, `feat: ...`, `refactor: ...`, `docs: ...`. The log is the changelog.
- **A test.** Bug fixes need a regression test. Features need at least one.
- **Surgical edits.** Don't rewrite surrounding code unrelated to the change.

## Code style

See [CLAUDE.md](./CLAUDE.md) for the project layout and conventions. Match the style of the file you're editing.

## Bigger changes

For anything that adds an MCP tool, changes a tool schema, or restructures a module: open an issue first so we can agree on the shape before you spend time on the implementation.

## License

By contributing, you agree your work is licensed under the project's [MIT License](./LICENSE).
