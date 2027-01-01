# Fuzz seed corpus (tracked)

Real findings preserved as regression inputs. Unlike `fuzz/corpus/` (the
working corpus, gitignored and cached across CI runs), files here are
checked in so they survive across machines.

Each run of a target in CI starts with its folder here.

Add a new seed when triaging a fuzz finding: copy the artifact into the
folder of its target with a descriptive name, and document below what it
triggers.

## Inventory

### edit/

One input per byte-order-mark rule of the edit engine, as the target's doc
states them. Each passes.

- **`bom-brought-by-content`**: the CI finding from #574. `2'` with line 1
  replaced by content that begins with a mark: the file keeps that mark, and
  the inverse edit cannot take it out.
- **`bom-kept-on-line-1`**: a marked file keeps its mark when line 1 is
  replaced by content without one.
- **`bom-kept-emptying-closed-file`**: deleting every line of a marked file
  that ends in a line break leaves the mark and the break.
- **`bom-dropped-emptying-open-file`**: deleting every line of a marked file
  with no final break leaves the empty file, mark dropped (see #538).

```bash
cargo +nightly fuzz run edit fuzz/seeds/edit/*
```

### outline/

Each passes: every parse is bounded by the work it does
(`tilth_core::parser::tree`), and a parse past the bound gives no tree.

- **`oom-rust-imports-9kb`**: 9 KB of Rust (`globset/src/serde_impl.rs` in
  the ripgrep tree). Parsed as Kotlin, it took 154 seconds and 4.5 GB
  before the bound.
- **`conflict-diff3`**: a Python class with a `diff3` merge conflict in a
  method, whose markers and base text the parse leaves out (#616).
- **`runaway-kotlin`**: the CI finding from #584. 57 bytes on which the
  Kotlin grammar took 37 seconds and 3.9 GB before the bound.
- **`far-character-in-a-bash-brace`**: the CI finding of #705. Seven bytes on
  which the Bash grammar hands U+85104 to C's `isdigit`, past the end of
  glibc's table.

```bash
cargo +nightly fuzz run outline fuzz/seeds/outline/*
```
