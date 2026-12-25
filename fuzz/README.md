# Fuzz targets

| Target | What it feeds with random input |
|---|---|
| `outline` | the parsers and the outline of every language |
| `strip` | the removal of comments and debug logs |
| `diff_parse` | the reader of unified diffs |
| `edit` | the edit engine: lines an edit leaves alone keep their bytes, and an edit followed by its inverse restores the file |
| `budget` | the search that fits an answer to a budget: it keeps the most that fits |

`.github/workflows/fuzz.yml` runs them on a pull request that touches the code they exercise, and uploads the input of a crash. Each run starts with the past findings in [`seeds/`](./seeds/README.md).

## Run one

```bash
rustup install nightly
cargo install cargo-fuzz
cargo +nightly fuzz run <target> -- -max_total_time=300
cargo +nightly fuzz run <target> fuzz/artifacts/<target>/<crash-file>   # one crash again
```

## Add one

1. Write it in `fuzz_targets/`; `outline.rs` shows the pattern.
2. Add a `[[bin]]` entry to `Cargo.toml`.
3. In `fuzz.yml`, add its name to the `target` matrix and the files it exercises to `paths`.
4. Add its row to the table above. A test compares the three lists.
