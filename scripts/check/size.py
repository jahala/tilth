#!/usr/bin/env python3
"""Count the production and test lines of the Rust files in each package.

A line is test code when only a test build compiles it:
  - an item under a `cfg` that `test` decides: false in a default build
    (no `test`, the package's default features on) and possibly true with
    `test` on. Platform names such as `unix` count as unknown, so
    `cfg(all(test, unix))` is test and `cfg(not(test))` is production.
    The item runs from its first outer attribute or doc comment to its end;
  - everything inside an inner `#![cfg(...)]` of that kind;
  - a file that a test-code `mod name;` declares, and every file it declares;
  - every file under a package's tests/, benches/ or fuzz/ directory, which
    get their own rows.
`cfg_attr(test, ...)` changes only attributes, so its item is production.

Each class has two counts: all lines, and code lines (not blank and not only
comment). Doc comments are comments. Packages are the directories whose
tracked Cargo.toml has a [package] table; only their src/ and test
directories are counted.
"""

from __future__ import annotations

import argparse
import posixpath
import re
import subprocess
import sys
from bisect import bisect_left
from dataclasses import dataclass, replace
from enum import Enum, auto
from pathlib import Path
from typing import Callable, NamedTuple, Optional

TEST_DIRS = ("tests", "benches", "fuzz")
FIXTURES = Path(__file__).resolve().parent.parent / "fixtures" / "size"
# The first keyword of an item decides its Shape.
BLOCK_ITEMS = frozenset({"fn", "mod", "impl", "trait", "struct", "enum", "union", "macro_rules"})
STATEMENTS = frozenset({"let", "use", "type", "static"})
QUALIFIERS = frozenset({"pub", "crate", "super", "self", "in", "unsafe", "async", "extern", "default"})


class Kind(Enum):
    IDENT = auto()
    PUNCT = auto()
    STR = auto()
    LIT = auto()
    DOC = auto()


class Shape(Enum):
    BLOCK = auto()  # ends at its closing brace or a `;`
    STATEMENT = auto()  # ends at `;`
    OTHER = auto()  # a field, variant or expression: ends at `,` or `;`


class Token(NamedTuple):
    kind: Kind
    text: str
    line: int


class Decl(NamedTuple):
    line: int
    candidates: tuple[str, ...]


@dataclass(frozen=True)
class Package:
    root: str
    features: frozenset[str]


@dataclass(frozen=True)
class FileScan:
    lines: int
    code: frozenset[int]
    test: frozenset[int]
    decls: tuple[Decl, ...]


class Lines(NamedTuple):
    files: int = 0
    prod_all: int = 0
    prod_code: int = 0
    test_all: int = 0
    test_code: int = 0

    def __add__(self, other: tuple) -> Lines:  # type: ignore[override]
        return Lines(*(a + b for a, b in zip(self, other)))

    def __sub__(self, other: tuple) -> Lines:
        return Lines(*(a - b for a, b in zip(self, other)))


def is_ident_char(c: str) -> bool:
    return c.isalnum() or c == "_"


def scan(src: str) -> tuple[list[Token], set[int]]:
    """Tokens outside comments (outer doc comments become DOC tokens), and the
    lines that hold anything but whitespace and comments."""
    newlines = [i for i, c in enumerate(src) if c == "\n"]

    def line_of(pos: int) -> int:
        return bisect_left(newlines, pos) + 1

    tokens: list[Token] = []
    code: set[int] = set()
    n = len(src)
    i = 0
    while i < n:
        c = src[i]
        if c.isspace():
            i += 1
            continue
        if src.startswith("//", i):
            if src.startswith("///", i) and not src.startswith("////", i):
                tokens.append(Token(Kind.DOC, "", line_of(i)))
            end = src.find("\n", i)
            i = n if end < 0 else end
            continue
        if src.startswith("/*", i):
            if src.startswith("/**", i) and not src.startswith(("/***", "/**/"), i):
                tokens.append(Token(Kind.DOC, "", line_of(i)))
            depth, j = 0, i
            while j < n:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                    if depth == 0:
                        break
                else:
                    j += 1
            i = j
            continue
        kind, text, j = Kind.PUNCT, c, i + 1
        if is_ident_char(c):
            while j < n and is_ident_char(src[j]):
                j += 1
            kind, text = Kind.IDENT, src[i:j]
            hashes = len(src[j:]) - len(src[j:].lstrip("#"))
            if text in ("r", "br", "cr") and src.startswith('"', j + hashes):
                close = '"' + "#" * hashes
                end = src.find(close, j + hashes + 1)
                end = n if end < 0 else end
                kind, text, j = Kind.STR, src[j + hashes + 1 : end], end + len(close)
            elif text == "r" and hashes == 1:  # a raw identifier, r#type
                j += 1
                while j < n and is_ident_char(src[j]):
                    j += 1
                text = src[i + 2 : j]
            elif text in ("b", "c") and src.startswith('"', j):
                kind, text, j = Kind.STR, *string_end(src, j + 1)
            elif text == "b" and src.startswith("'", j):
                kind, text, j = Kind.LIT, "", quote_end(src, j)
        elif c == '"':
            kind, text, j = Kind.STR, *string_end(src, i + 1)
        elif c == "'":
            kind, text, j = Kind.LIT, "", quote_end(src, i)
        tokens.append(Token(kind, text, line_of(i)))
        code.update(range(line_of(i), line_of(j - 1) + 1))
        i = j
    return tokens, code


def string_end(src: str, i: int) -> tuple[str, int]:
    """The body of a string whose opening quote ends at `i`, and the index past its close."""
    j = i
    while j < len(src) and src[j] != '"':
        j += 2 if src[j] == "\\" else 1
    return src[i:j], j + 1


def quote_end(src: str, i: int) -> int:
    """The index past a char literal or lifetime that starts with the quote at `i`."""
    if src.startswith("\\", i + 1):
        return src.find("'", i + 3) + 1 or len(src)
    if src.startswith("'", i + 2):
        return i + 3
    j = i + 1
    while j < len(src) and is_ident_char(src[j]):
        j += 1
    return j


def is_punct(token: Token, char: str) -> bool:
    return token.kind is Kind.PUNCT and token.text == char


def cfg_value(toks: list[Token], i: int, test: bool, features: frozenset[str]) -> tuple[Optional[bool], int]:
    """Evaluates the cfg predicate at `i` in three-valued logic (None is
    unknown); returns its value and the index past it."""
    name = toks[i].text
    i += 1
    if i < len(toks) and is_punct(toks[i], "("):
        values: list[Optional[bool]] = []
        i += 1
        while not is_punct(toks[i], ")"):
            value, i = cfg_value(toks, i, test, features)
            values.append(value)
            if is_punct(toks[i], ","):
                i += 1
        i += 1
        if name == "not":
            return (None if values[0] is None else not values[0]), i
        if name in ("all", "cfg"):
            return (False if False in values else None if None in values else True), i
        if name == "any":
            return (True if True in values else None if None in values else False), i
        return None, i
    if i < len(toks) and is_punct(toks[i], "="):
        return (toks[i + 1].text in features if name == "feature" else None), i + 2
    return {"test": test, "true": True, "false": False}.get(name), i


def gates_test(attr: list[Token], features: frozenset[str]) -> bool:
    if not attr or attr[0].text != "cfg":
        return False
    return cfg_value(attr, 0, False, features)[0] is False and cfg_value(attr, 0, True, features)[0] is not False


def item_shape(toks: list[Token], i: int) -> Shape:
    seen_const = False
    for j, t in enumerate(toks[i:], i):
        if is_punct(t, "{"):
            return Shape.BLOCK
        if t.kind is not Kind.IDENT or t.text in QUALIFIERS:
            continue
        if t.text in BLOCK_ITEMS:
            return Shape.BLOCK
        if t.text == "const":
            seen_const = True
            continue
        if seen_const or t.text in STATEMENTS:
            return Shape.STATEMENT
        is_macro = j + 1 < len(toks) and is_punct(toks[j + 1], "!")
        return Shape.BLOCK if is_macro else Shape.OTHER
    return Shape.OTHER


def item_end(toks: list[Token], i: int) -> int:
    """The last line of the item that starts at token `i`."""
    shape = item_shape(toks, i)
    depth = 0
    for j in range(i, len(toks)):
        t = toks[j]
        if t.kind is not Kind.PUNCT:
            continue
        if t.text in "([{":
            depth += 1
        elif t.text in ")]}":
            if depth == 0:  # the enclosing block closes first
                return toks[j - 1].line
            depth -= 1
            if depth == 0 and t.text == "}" and shape is Shape.BLOCK:
                return t.line
        elif depth == 0 and (t.text == ";" or (t.text == "," and shape is Shape.OTHER)):
            return t.line
    return toks[-1].line


def bracket_end(toks: list[Token], i: int) -> int:
    depth = 0
    for j in range(i, len(toks)):
        if is_punct(toks[j], "["):
            depth += 1
        elif is_punct(toks[j], "]"):
            depth -= 1
            if depth == 0:
                return j
    return len(toks) - 1


def classify(path: str, src: str, features: frozenset[str]) -> FileScan:
    """Which lines of one file are code and which are test, and the module
    files it declares."""
    toks, code = scan(src)
    lines = src.count("\n") + (0 if src.endswith("\n") or not src else 1)
    here = posixpath.dirname(path)
    stem = posixpath.basename(path)[: -len(".rs")]
    module_dir = here if stem in ("mod", "lib", "main") else posixpath.join(here, stem)

    test: set[int] = set()
    decls: list[Decl] = []
    blocks: list[tuple[int, Optional[str], bool]] = []  # open line, inline module, gated
    attrs: list[list[Token]] = []
    attr_start: Optional[int] = None
    path_attr: Optional[str] = None
    i = 0
    while i < len(toks):
        t = toks[i]
        if t.kind is Kind.DOC:
            attr_start = attr_start or t.line
            i += 1
            continue
        if is_punct(t, "#"):
            inner = i + 1 < len(toks) and is_punct(toks[i + 1], "!")
            open_at = i + 2 if inner else i + 1
            if open_at < len(toks) and is_punct(toks[open_at], "["):
                close = bracket_end(toks, open_at)
                body = toks[open_at + 1 : close]
                if not inner:
                    attr_start = attr_start or t.line
                    attrs.append(body)
                elif gates_test(body, features) and blocks:
                    blocks[-1] = (*blocks[-1][:2], True)
                elif gates_test(body, features):
                    test.update(range(1, lines + 1))
                i = close + 1
                continue
        if attr_start is not None:  # the first token of an attributed item
            if any(gates_test(a, features) for a in attrs):
                test.update(range(attr_start, item_end(toks, i) + 1))
            path_attr = next(
                (a[2].text for a in attrs if len(a) == 3 and a[0].text == "path" and a[2].kind is Kind.STR), None
            )
            attrs, attr_start = [], None
        if t.text == "mod" and i + 2 < len(toks) and toks[i + 1].kind is Kind.IDENT and is_punct(toks[i + 2], ";"):
            name = toks[i + 1].text
            inline = [module for _, module, _ in blocks if module]
            if path_attr and inline:
                candidates: tuple[str, ...] = (posixpath.join(module_dir, *inline, path_attr),)
            elif path_attr:
                candidates = (posixpath.join(here, path_attr),)
            else:
                base = posixpath.join(module_dir, *inline)
                candidates = (posixpath.join(base, f"{name}.rs"), posixpath.join(base, name, "mod.rs"))
            decls.append(Decl(t.line, tuple(posixpath.normpath(c) for c in candidates)))
        if is_punct(t, "{"):
            named = i >= 2 and toks[i - 2].text == "mod" and toks[i - 1].kind is Kind.IDENT
            blocks.append((t.line, toks[i - 1].text if named else None, False))
        elif is_punct(t, "}") and blocks:
            open_line, _, gated = blocks.pop()
            if gated:
                test.update(range(open_line, t.line + 1))
        if t.kind is Kind.PUNCT and t.text in ";{}":
            path_attr = None
        i += 1
    return FileScan(lines, frozenset(code), frozenset(test), tuple(decls))


def manifest_package(root: str, text: str) -> Optional[Package]:
    """The package a Cargo.toml declares, with its default features resolved."""
    sections = dict(re.findall(r"^\[([\w.-]+)\][ \t]*$(.*?)(?=^\[|\Z)", text, re.M | re.S))
    if "package" not in sections:
        return None
    table = {
        name: re.findall(r'"([^"]+)"', items)
        for name, items in re.findall(r"^([\w-]+)\s*=\s*\[(.*?)\]", sections.get("features", ""), re.M | re.S)
    }
    enabled: set[str] = set()
    pending = list(table.get("default", []))
    while pending:
        feature = pending.pop()
        if feature not in enabled:
            enabled.add(feature)
            pending.extend(table.get(feature, []))
    return Package(root, frozenset(enabled))


def classify_tree(
    files: list[str], read: Callable[[str], str], packages: list[Package]
) -> dict[str, tuple[str, FileScan]]:
    """Each Rust file in a package's src/ or test directory, with its row (that
    directory) and its scan; a file that is test as a whole has every line test."""
    place: dict[str, tuple[str, str, Package]] = {}  # file -> row prefix, part, package
    for path in (f for f in files if f.endswith(".rs")):
        for package in packages:
            for part in ("src", *TEST_DIRS):
                prefix = posixpath.join(package.root, part) + "/"
                if path.startswith(prefix) and len(prefix) > len(place.get(path, ("",))[0]):
                    place[path] = (prefix, part, package)
    scans = {path: classify(path, read(path), package.features) for path, (_, _, package) in place.items()}

    def declared(decl: Decl) -> list[str]:
        return [c for c in decl.candidates if c in scans][:1]

    test_files = {path for path, (_, part, _) in place.items() if part != "src"}
    pending = [f for s in scans.values() for d in s.decls if d.line in s.test for f in declared(d)]
    while pending:
        path = pending.pop()
        if path not in test_files:
            test_files.add(path)
            pending.extend(f for d in scans[path].decls for f in declared(d))
    return {
        path: (place[path][0], replace(s, test=frozenset(range(1, s.lines + 1))) if path in test_files else s)
        for path, s in sorted(scans.items())
    }


def measure(files: list[str], read: Callable[[str], str], packages: list[Package]) -> dict[str, dict[str, Lines]]:
    """Per row (a package's src/ or test directory), the lines of each file."""
    table: dict[str, dict[str, Lines]] = {}
    for path, (row, s) in classify_tree(files, read, packages).items():
        prod = set(range(1, s.lines + 1)) - s.test
        table.setdefault(row, {})[path] = Lines(1, len(prod), len(prod & s.code), len(s.test), len(s.test & s.code))
    return table


def git(*args: str) -> str:
    return subprocess.run(["git", *args], check=True, capture_output=True, encoding="utf-8").stdout


def packages_in(files: list[str], read: Callable[[str], str]) -> list[Package]:
    manifests = (f for f in files if posixpath.basename(f) == "Cargo.toml")
    found = (manifest_package(posixpath.dirname(f), read(f)) for f in manifests)
    return [p for p in found if p is not None]


def measure_tree(files: list[str], read: Callable[[str], str]) -> dict[str, dict[str, Lines]]:
    return measure(files, read, packages_in(files, read))


def print_table(title: str, table: dict[str, dict[str, Lines]], per_file: bool, signed: bool = False) -> None:
    number = "{:+,}" if signed else "{:,}"
    header = ("files", "prod all", "prod code", "test all", "test code")
    rows: list[tuple[str, ...]] = []
    for prefix, files in table.items():
        total = sum(files.values(), Lines())
        rows.append((prefix, *(number.format(v) for v in total)))
        if per_file:
            rows.extend(("  " + path, "", *(number.format(v) for v in lines[1:])) for path, lines in files.items())
    width = max(len(title), *(len(r[0]) for r in rows))
    print(f"{title:<{width}}" + "".join(f"{h:>11}" for h in header))
    for row in rows:
        print(f"{row[0]:<{width}}" + "".join(f"{v:>11}" for v in row[1:]))


def difference(new: dict[str, dict[str, Lines]], old: dict[str, dict[str, Lines]]) -> dict[str, dict[str, Lines]]:
    """Per row and file, the lines in `new` minus the lines in `old`."""
    table: dict[str, dict[str, Lines]] = {}
    for prefix in sorted(new.keys() | old.keys()):
        a, b = old.get(prefix, {}), new.get(prefix, {})
        table[prefix] = {path: b.get(path, Lines()) - a.get(path, Lines()) for path in sorted(a.keys() | b.keys())}
    return table


def parse_lines(spec: str) -> set[int]:
    """`1-3,7` -> {1, 2, 3, 7}."""
    out: set[int] = set()
    for part in filter(None, spec.split(",")):
        first, _, last = part.partition("-")
        out.update(range(int(first), int(last or first) + 1))
    return out


def self_test() -> int:
    """Checks every fixture file against the test and non-code lines in expected.txt."""
    files = [p.relative_to(FIXTURES).as_posix() for p in FIXTURES.rglob("*.rs")]
    scans = classify_tree(files, lambda path: (FIXTURES / path).read_text(encoding="utf-8"), [Package("", frozenset({"on_by_default"}))])
    expected = {
        path: dict(field.split("=", 1) for field in fields)
        for line in (FIXTURES / "expected.txt").read_text(encoding="utf-8").splitlines()
        if line and not line.startswith("#")
        for path, *fields in [line.split()]
    }
    failures = sorted(f"{path}: not in expected.txt" for path in scans.keys() - expected.keys())
    failures += sorted(f"{path}: not scanned" for path in expected.keys() - scans.keys())
    for path, (_, s) in scans.items():
        want = expected.get(path, {})
        for name, wanted, got in (
            ("test", parse_lines(want.get("test", "")), s.test),
            ("non-code", parse_lines(want.get("noncode", "")), set(range(1, s.lines + 1)) - s.code),
        ):
            failures += (f"{path}:{n}: expected {'' if n in wanted else 'not '}{name}" for n in sorted(wanted ^ got))
    print("\n".join(failures + [f"size self-test: {len(scans)} files, {len(failures)} differences"]))
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--files", action="store_true", help="add one row per file")
    parser.add_argument("--base", metavar="REF", help="also count REF (read from git) and print checkout minus REF")
    parser.add_argument("--self-test", action="store_true", help="check the counter on scripts/fixtures/size/")
    args = parser.parse_args()
    if args.self_test:
        return self_test()

    top = Path(git("rev-parse", "--show-toplevel").strip())
    files = [f for f in git("ls-files", "-z").split("\0") if f and (top / f).is_file()]
    current = measure_tree(files, lambda path: (top / path).read_text(encoding="utf-8"))
    if not args.base:
        print_table("checkout", current, args.files)
        return 0
    base_files = [f for f in git("ls-tree", "-r", "-z", "--name-only", args.base).split("\0") if f]
    base = measure_tree(base_files, lambda path: git("show", f"{args.base}:{path}"))
    print_table(args.base, base, args.files)
    print()
    print_table(f"checkout - {args.base}", difference(current, base), args.files, signed=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
