#!/usr/bin/env python3
"""Caller lists of two tilth binaries, name by name, on the fixture repos.

For each fixture repo (express, fastapi, gin, ripgrep) and each name in
NAMES (ten common ones and five specific ones), runs `tilth_search` with
`kind: callers` and `full: true` over MCP with both binaries, and prints
per name the call sites each lists, and what the candidate's header says
it left out or matched by name only.

With `--sample N` it also prints N rows per repo drawn at random (seeded,
so every run draws the same) from all the rows the base binary lists for
the repo's names, each with its call line and whether the candidate kept
it: the rows to check by hand against the source.

Usage:
  python3 scripts/check/caller_lists.py --base OLD_TILTH --new NEW_TILTH \\
      --repos benchmark/fixtures/repos [--sample 20]

The fixture repos are only read. Prints markdown on stdout.
"""

from __future__ import annotations

import argparse
import json
import random
import re
import subprocess
from pathlib import Path

NAMES = {
    "express": (
        ["get", "set", "send", "render", "use", "handle", "param", "json", "init", "format"],
        ["sendFile", "acceptsEncodings", "compileETag", "normalizeType", "setCharset"],
    ),
    "fastapi": (
        ["get", "run", "__call__", "render", "post", "put", "delete", "include_router",
         "add_api_route", "Depends"],
        ["solve_dependencies", "get_dependant", "get_openapi", "jsonable_encoder",
         "serialize_response"],
    ),
    "gin": (
        ["New", "Default", "Get", "Set", "Run", "Handle", "String", "Error", "Bind", "Render"],
        ["handleHTTPRequest", "allocateContext", "redirectTrailingSlash", "ShouldBindWith",
         "parseAccept"],
    ),
    "ripgrep": (
        ["new", "default", "build", "from", "path", "is_match", "finish", "run", "get", "parse"],
        ["search_path", "build_parallel", "sink_with_path", "replace_with_captures",
         "find_iter_at"],
    ),
}

ROW = re.compile(r"^## (?P<site>\S+:\d+) \[caller: (?P<caller>[^\]]*)\]$")
TOTAL = re.compile(r" — (?:\d+ of )?(?P<n>\d+) call sites?$")
BY_NAME = re.compile(r"^> By name only: (?P<n>\d+) ")
LEFT_OUT = re.compile(r"^> Left out: (?P<n>\d+) ")


def callers(binary: str, repo: Path, names: list[str]) -> dict[str, dict]:
    """Each name's caller search answer, parsed."""
    lines = [
        json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                       "clientInfo": {"name": "caller-lists", "version": "0"}},
        })
    ]
    for i, name in enumerate(names):
        lines.append(json.dumps({
            "jsonrpc": "2.0", "id": 10 + i, "method": "tools/call",
            "params": {"name": "tilth_search",
                       "arguments": {"query": name, "kind": "callers", "full": True}},
        }))
    out = subprocess.run(
        [binary, "--mcp"], cwd=repo, input="\n".join(lines) + "\n",
        capture_output=True, text=True, check=True,
    ).stdout
    texts: dict[int, str] = {}
    for line in out.splitlines():
        msg = json.loads(line)
        if msg.get("id", 0) >= 10:
            texts[msg["id"]] = "".join(c.get("text", "") for c in msg["result"]["content"])
    result = {}
    for i, name in enumerate(names):
        text = texts[10 + i]
        rows, call = [], None
        total = by_name = left_out = 0
        for line in text.splitlines():
            if m := TOTAL.search(line):
                total = int(m["n"])
            if m := BY_NAME.match(line):
                by_name = int(m["n"])
            if m := LEFT_OUT.match(line):
                left_out = int(m["n"])
            if m := ROW.match(line):
                call = [m["site"], m["caller"], ""]
                rows.append(call)
            elif call is not None and line.startswith("-> "):
                call[2] = line[3:].strip()
                call = None
        result[name] = {"total": total, "by_name": by_name, "left_out": left_out, "rows": rows}
    return result


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--base", required=True)
    ap.add_argument("--new", required=True)
    ap.add_argument("--repos", required=True, type=Path)
    ap.add_argument("--sample", type=int, default=0)
    args = ap.parse_args()
    for repo, (common, specific) in NAMES.items():
        names = common + specific
        base = callers(args.base, args.repos / repo, names)
        new = callers(args.new, args.repos / repo, names)
        print(f"\n## {repo}\n")
        print("| name | kind | before | after | left out | by name only |")
        print("|---|---|---:|---:|---:|---:|")
        for name in names:
            kind = "common" if name in common else "specific"
            b, n = base[name], new[name]
            print(f"| `{name}` | {kind} | {b['total']} | {n['total']} | {n['left_out']} | {n['by_name']} |")
        if args.sample:
            kept = {(name, row[0]) for name in names for row in new[name]["rows"]}
            rows = [(name, row) for name in names for row in base[name]["rows"]]
            picked = random.Random(514).sample(rows, min(args.sample, len(rows)))
            print(f"\n{repo}: {len(picked)} rows of the base lists\n")
            print("| name | site | caller | call | kept |")
            print("|---|---|---|---|---|")
            for name, (site, caller, call) in picked:
                mark = "yes" if (name, site) in kept else "left out"
                call = call.replace("|", "\\|")
                print(f"| `{name}` | {site} | {caller} | `{call}` | {mark} |")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
