# Experiment branch `exp/ab-2026-12-20`

This branch is for one A/B run and is never merged. It adds environment switches that each turn one part of what tilth tells an agent. With no switch set, every output is byte for byte what `main` prints.

Set one switch per run, never two.

| switch | what it changes |
|---|---|
| `TILTH_AB_NEWLINE_HINT=1` | The `content` description of a `tilth_write` hash edit gains one sentence: a final `\n` ends the last line; `\n\n` adds an empty line. |
| `TILTH_AB_EXPAND_HINT=1` | The `expand` description of `tilth_search` gains one clause: `0` returns locations only. |
| `TILTH_AB_NO_BLAST=1` | A `tilth_write` answer leaves out the blast radius section, and the search for callers that builds it does not run. |
