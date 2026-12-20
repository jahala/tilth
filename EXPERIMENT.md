# Experiment branch `exp/ab-2026-12-20`

This branch is for one A/B run and is never merged. It adds environment switches that each turn one part of what tilth tells an agent. With no switch set, every output is byte for byte what `main` prints.

Set one switch per run, never two.

| switch | what it changes |
|---|---|
| `TILTH_AB_NEWLINE_HINT=1` | The `content` description of a `tilth_write` hash edit gains one sentence: a final `\n` ends the last line; `\n\n` adds an empty line. |
| `TILTH_AB_EXPAND_HINT=1` | The `expand` description of `tilth_search` gains one clause: `0` returns locations only. |
| `TILTH_AB_NO_BLAST=1` | A `tilth_write` answer leaves out the blast radius section, and the search for callers that builds it does not run. |
| `TILTH_AB_DEPS_BY_NAME=count` | `tilth_deps` lists only the dependents an import (or the target's package) confirms, and gives the ones found by name only as one line with their count, even with `full`. Any other value, or none, behaves as `main`. |
