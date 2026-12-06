#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""doc/ROLES.md's permission chart must match the code.

Reads the built-in roles as JSON on stdin ({"role": ["perm", ...]}, from
lamplighter_webui.acl.BUILTIN_ROLES in the webui container) and compares
them with the chart under the "roles-matrix" marker in doc/ROLES.md: every
role, every permission, every cell.

Usage: ... | check_roles.py [REPO]
"""

import json
import sys
from pathlib import Path


def chart(path: Path) -> dict[str, set[str]]:
    lines = path.read_text().splitlines()
    start = next(i for i, l in enumerate(lines) if "roles-matrix" in l)
    header = [c.strip().strip("`") for c in lines[start + 1].strip("|").split("|")]
    roles = header[2:]
    out: dict[str, set[str]] = {r: set() for r in roles}
    perms = []
    for line in lines[start + 3:]:
        if not line.startswith("|"):
            break
        cells = [c.strip() for c in line.strip("|").split("|")]
        perm = cells[0].strip("`")
        perms.append(perm)
        if len(cells) != len(header):
            sys.exit(f"roles chart: row {perm} has {len(cells)} cells, expected {len(header)}")
        for role, cell in zip(roles, cells[2:]):
            if cell not in ("yes", "–"):
                sys.exit(f"roles chart: {perm} / {role}: {cell!r} (use yes or –)")
            if cell == "yes":
                out[role].add(perm)
    out["__perms__"] = set(perms)
    return out


def main() -> None:
    repo = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parents[3]
    code = {r: set(p) for r, p in json.load(sys.stdin).items()}
    doc = chart(repo / "doc" / "ROLES.md")
    all_perms = set().union(*code.values())
    problems = []
    if doc["__perms__"] != all_perms:
        problems.append(f"permissions: chart has {sorted(doc['__perms__'] ^ all_perms)} that the code does not (or v.v.)")
    doc_roles = set(doc) - {"__perms__"}
    if doc_roles != set(code):
        problems.append(f"roles: chart {sorted(doc_roles)} vs code {sorted(code)}")
    for r in sorted(doc_roles & set(code)):
        if doc[r] != code[r]:
            problems.append(f"{r}: chart adds {sorted(doc[r] - code[r])}, lacks {sorted(code[r] - doc[r])}")
    if problems:
        sys.exit("doc/ROLES.md does not match acl.py:\n  " + "\n  ".join(problems))
    print(f"roles: ok (doc/ROLES.md matches the code: {len(code)} roles, {len(all_perms)} permissions)")


if __name__ == "__main__":
    main()
