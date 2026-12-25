# Security Policy

## Reporting a vulnerability

Please **don't** open a public issue. Use GitHub's private advisory flow:

→ <https://github.com/jahala/tilth/security/advisories/new>

We'll acknowledge within 72 hours and coordinate disclosure with you.

## Supported versions

Only the latest minor release receives security updates. Older versions don't.

## Security testing

tilth runs:

- **Unit and integration tests** on every pull request and every push to main (`cargo test --workspace`).
- **CodeQL** static analysis on Rust, Python, and JavaScript on every push.
- **OpenSSF Scorecard** on every push to main, results uploaded to the Code scanning view.
- **cargo-fuzz** on pull requests that touch a fuzzed file, across five targets — `outline` (tree-sitter outline rendering for all 19 `Lang` values: 17 parsed languages plus Dockerfile and Make), `strip` (comment / debug-log stripping), `diff_parse` (unified diff parser), `edit` (the hash-anchored edit engine: lines an edit does not replace keep their bytes, a byte-order mark stays or comes in only as the engine's rule says, and an edit followed by its inverse restores the file, but for a mark the edit brought in), and `budget` (the search every fit to a budget runs: it keeps the most first steps that fit). See `.github/workflows/fuzz.yml`. Crash artifacts land in the workflow run on failure; corpus is cached across runs. Every pull request also builds the targets (`cargo check --locked --manifest-path fuzz/Cargo.toml` in `ci.yml`).

Reproducing a fuzz finding locally:

```bash
rustup install nightly
cargo install cargo-fuzz
cargo +nightly fuzz run <target> -- -max_total_time=300
# To reproduce a specific crash artifact:
cargo +nightly fuzz run <target> fuzz/artifacts/<target>/<crash-file>
```

To add a fuzz target, write it in `fuzz/fuzz_targets/` (`outline.rs` shows the pattern), add a `[[bin]]` entry for it to `fuzz/Cargo.toml`, add its name to the `target` matrix in `.github/workflows/fuzz.yml`, and add the files it exercises to that workflow's `paths`.
