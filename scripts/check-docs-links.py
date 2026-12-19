#!/usr/bin/env python3
"""Check that relative Markdown links in README.md and docs/**/*.md resolve.

External URLs, mailto:, and pure #anchors are skipped. Links inside fenced
code blocks are ignored. Exits 1 and prints every broken link.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LINK = re.compile(r"!?\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
FENCE = re.compile(r"^```")


def check(path: Path) -> list[str]:
    broken = []
    in_fence = False
    for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if FENCE.match(line.strip()):
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        for target in LINK.findall(line):
            if target.startswith(("http://", "https://", "mailto:", "#")):
                continue
            rel = target.split("#", 1)[0]
            if rel and not (path.parent / rel).exists():
                broken.append(f"{path.relative_to(ROOT)}:{lineno}: {target}")
    return broken


def main() -> int:
    files = [ROOT / "README.md", *sorted((ROOT / "docs").rglob("*.md"))]
    broken = [item for f in files for item in check(f)]
    if broken:
        print("Broken relative links:")
        print("\n".join(broken))
        return 1
    print(f"OK: all relative links resolve ({len(files)} files checked)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
