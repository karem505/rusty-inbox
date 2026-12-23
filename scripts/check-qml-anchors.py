#!/usr/bin/env python3
"""Fail on QML items that anchor to themselves ("Cannot anchor item to self").

Qt drops such an anchor at runtime, which once left the whole sidebar with zero height
(PR #17). Static check, no display needed: for every `anchors.<edge>: <id>.<edge>` line,
the innermost enclosing `{ }` block must not declare `id: <id>`.
"""
import re
import sys
from pathlib import Path

ANCHOR = re.compile(r"^\s*anchors\.(?:\w+\s*:\s*([A-Za-z_]\w*)\.\w+|(?:fill|centerIn)\s*:\s*([A-Za-z_]\w*)\s*;?\s*$)")
ID = re.compile(r"^\s*id\s*:\s*([A-Za-z_]\w*)\s*;?\s*$")
ID_INLINE = re.compile(r"(?:^|[{;])\s*id\s*:\s*([A-Za-z_]\w*)\s*(?=[;}]|$)")


def strip(line: str) -> str:
    line = re.sub(r'"(?:\\.|[^"\\])*"', '""', line)
    line = re.sub(r"'(?:\\.|[^'\\])*'", "''", line)
    return re.sub(r"//.*", "", line)


def check(path: Path) -> list[str]:
    lines = [strip(l) for l in path.read_text(encoding="utf-8").splitlines()]
    stack: list[dict] = []
    blocks: list[dict] = []
    for n, line in enumerate(lines):
        for ch in line:
            if ch == "{":
                stack.append({"ids": set(), "anchors": []})
            elif ch == "}" and stack:
                blocks.append(stack.pop())
        # attribute the line to the innermost open block (after closing, if line ends one)
        if not stack:
            continue
        top = stack[-1]
        m = ID.match(line) or ID_INLINE.search(line)
        if m:
            top["ids"].add(m.group(1))
        a = ANCHOR.match(line)
        if a:
            top["anchors"].append((n + 1, a.group(1) or a.group(2)))
    blocks.extend(stack)
    errors = []
    for b in blocks:
        for n, ref in b["anchors"]:
            if ref in b["ids"]:
                errors.append(f"{path}:{n}: item anchors to itself ('{ref}'): Cannot anchor item to self")
    return errors


def main() -> int:
    root = Path(sys.argv[1] if len(sys.argv) > 1 else "app/qml")
    files = sorted(root.rglob("*.qml"))
    if not files:
        print(f"no QML files under {root}", file=sys.stderr)
        return 2
    errors = [e for f in files for e in check(f)]
    for e in errors:
        print(e, file=sys.stderr)
    print(f"checked {len(files)} QML files, {len(errors)} self-anchor(s)")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
