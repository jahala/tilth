# Contributing

Thanks for your interest. A change that does one thing is the easiest to land.

## Workflow

1. Fork, branch, change.
2. Run the checks. `rust-toolchain.toml` picks the Rust version; the first time, add clippy and rustfmt to it with `rustup component add clippy rustfmt`.
   ```bash
   cargo fmt --all --check
   cargo clippy --workspace --all-targets --features tilth/panic-probe -- -D warnings
   cargo test --workspace
   ```
   For rust-analyzer in your editor, add `rust-src rust-analyzer` the same way.

   When a change alters what a tool prints, a test shows you the lines that changed. If you meant it, save the new text and commit `tests/answers/` with your change:
   ```bash
   TILTH_PIN_ANSWERS=1 cargo test -p tilth --lib pinned
   ```
3. Open a PR. Describe what changed and how to test it.

After you edit `prompts/`, run `scripts/regen-agents-md.sh`, which writes `AGENTS.md` from it.

CI runs these checks on Linux, macOS and Windows, and a few more. [CLAUDE.md](./CLAUDE.md) lists them, with the project's rules and layout.

## What helps

- A test that fails without your change.
- Only the code the change needs. Leave the code around it as it is.
- A commit title that starts with `fix:`, `feat:`, `refactor:` or `docs:`, and a message that says why.
- The style of the file you are in.

## Bigger changes

To add an MCP tool, change what a tool takes, or move a module, open an issue first. We can then agree on the shape before you spend time on it.

## License

By contributing, you agree your work is licensed under the project's [MIT License](./LICENSE).
