#!/usr/bin/env python3
"""Read timing: how long one MCP server takes to read large code files again.

Starts one `tilth --mcp` server and reads, by their own paths, the twenty
largest code files of the fixture repos and of this checkout whose default
read is an outline: each once cold, then seven times warm, in rounds. Prints
each file's cold time and warm median, and the sums.

It reports, and fails only when the sum of warm medians is over the stop
point given: a loaded machine is slower, so this is a measurement run by
hand on this machine, never a test or a CI job.

Usage:
  python3 scripts/check/read_timing.py --binary TILTH --repos benchmark/fixtures/repos \\
      --pass-ms 80 --stop-ms 120 [--tree DIR] [--count 20] [--warm 7]

Exits 1 past the stop point, 2 on a setup error.
"""

from __future__ import annotations

import argparse
import json
import statistics
import subprocess
import sys
import time
from pathlib import Path

from output_parity import INIT, REPOS, SOURCE_EXTS, die, env, mcp_request, tracked_files


class Server:
    """One `tilth --mcp` process, asked one call at a time."""

    def __init__(self, binary: str, cwd: Path) -> None:
        self.proc = subprocess.Popen(
            [binary, "--mcp"], cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, env={**env(), "TILTH_NO_OVERVIEW": "1"},
        )
        self.next_id = 0
        self.ask(INIT)

    def ask(self, request: dict) -> dict:
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(request) + "\n")
        self.proc.stdin.flush()
        for line in self.proc.stdout:
            answer = json.loads(line)
            if answer.get("id") == request["id"]:
                return answer
        die(f"the server closed before answering request {request['id']}")

    def read(self, path: Path) -> tuple[float, str]:
        """Milliseconds a read of `path` took, and the first line it answered."""
        self.next_id += 1
        request = mcp_request(self.next_id, "tilth_read", {"path": str(path)})
        start = time.perf_counter()
        answer = self.ask(request)
        took = (time.perf_counter() - start) * 1000
        return took, answer["result"]["content"][0]["text"].split("\n", 1)[0]

    def close(self) -> None:
        assert self.proc.stdin
        self.proc.stdin.close()
        self.proc.wait(timeout=60)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--binary", required=True, help="tilth binary, a release build")
    ap.add_argument("--repos", required=True, help="directory holding the fixture repos")
    ap.add_argument("--tree", default=str(Path(__file__).resolve().parents[2]),
                    help="tilth checkout read besides the fixtures (default: this one)")
    ap.add_argument("--pass-ms", type=float, required=True, help="the sum of warm medians the change aims for")
    ap.add_argument("--stop-ms", type=float, required=True, help="the sum of warm medians past which this fails")
    ap.add_argument("--count", type=int, default=20, help="files read (default 20)")
    ap.add_argument("--warm", type=int, default=7, help="warm reads per file (default 7)")
    a = ap.parse_args()

    repos = Path(a.repos).resolve()
    trees = [repos / name for name in REPOS] + [Path(a.tree).resolve()]
    for tree in trees:
        if not (tree / ".git").exists():
            die(f"{tree} is not a git checkout")
    candidates = sorted((t / f for t in trees for f in tracked_files(t, SOURCE_EXTS)),
                        key=lambda f: f.stat().st_size, reverse=True)

    server = Server(str(Path(a.binary).resolve()), trees[-1])
    try:
        # The largest files whose read is an outline; each one's first read is its cold read.
        cold: dict[Path, float] = {}
        for path in candidates:
            took, header = server.read(path)
            if header.endswith("[outline]"):
                cold[path] = took
                if len(cold) == a.count:
                    break
        warm: dict[Path, list[float]] = {path: [] for path in cold}
        for _ in range(a.warm):
            for path in cold:
                warm[path].append(server.read(path)[0])
    finally:
        server.close()

    def shown(path: Path) -> str:
        tree = next(t for t in trees if path.is_relative_to(t))
        label = "tilth" if tree == trees[-1] else tree.name
        return f"{label}/{path.relative_to(tree)}"

    medians = {path: statistics.median(times) for path, times in warm.items()}
    print(f"# Read timing: {len(cold)} files, 1 cold and {a.warm} warm reads each\n")
    print("| file | KB | cold ms | warm median ms |\n|---|---|---|---|")
    for path in cold:
        print(f"| {shown(path)} | {path.stat().st_size / 1000:.0f} | {cold[path]:.1f} | {medians[path]:.2f} |")
    warm_sum, cold_sum = sum(medians.values()), sum(cold.values())
    print(f"| **sum** | | {cold_sum:.1f} | {warm_sum:.1f} |\n")
    if warm_sum > a.stop_ms:
        print(f"Warm sum {warm_sum:.1f} ms is past the stop point of {a.stop_ms:g} ms.")
        return 1
    verdict = "meets" if warm_sum <= a.pass_ms else "misses"
    print(f"Warm sum {warm_sum:.1f} ms {verdict} the pass mark of {a.pass_ms:g} ms (stop point {a.stop_ms:g} ms).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
