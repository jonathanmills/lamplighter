#!/usr/bin/env python3
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
"""Check that configure passes the Lustre features to every crate that uses them.

configure.ac builds RUST_FEATURES with a loop, `for crate in ...; do`, that
gives each listed crate its `lustre`, `fid` and `changelogs` features when
the C build has them. A crate whose own code is gated on one of those
features (`cfg(feature = "fid")`, `cfg_attr(...)`, `cfg!(...)`) but is
missing from the loop is built with the POSIX code in a Lustre build: it
either fails to compile (1.1.0, lamplighter-engine) or silently leaves its
Lustre code out. This fails when such a crate is not in the loop.

Crates that only declare the features to pass them on to their dependencies
(lux-du, lux-find, lamplighter-report) do not need to be in the loop.

Usage: check_features.py [path/to/Cargo.toml [path/to/configure.ac]]
(run by `make check`)
"""

import json
import re
import subprocess
import sys
from pathlib import Path

FEATURES = ("lustre", "fid", "changelogs")
USE = re.compile(r'feature\s*=\s*"(' + "|".join(FEATURES) + r')"')
LOOP = re.compile(r"^for crate in ([^;]*); do\s*$")


def loop_crates(configure_ac: Path) -> set[str]:
    """The crates in the `for crate in` loop that follows RUST_FEATURES=""."""
    seen_start = False
    for line in configure_ac.read_text().splitlines():
        if line.strip() == 'RUST_FEATURES=""':
            seen_start = True
        elif seen_start and (m := LOOP.match(line)):
            return set(m.group(1).split())
    raise SystemExit(f"features: no `for crate in ...; do` loop after RUST_FEATURES=\"\" in {configure_ac}")


def main() -> int:
    rust = Path(__file__).resolve().parents[1]
    manifest = Path(sys.argv[1]) if len(sys.argv) > 1 else rust / "Cargo.toml"
    configure_ac = Path(sys.argv[2]) if len(sys.argv) > 2 else rust.parent / "configure.ac"
    in_loop = loop_crates(configure_ac)
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked",
         "--manifest-path", str(manifest)],
        capture_output=True, text=True, check=True).stdout)
    bad = []
    for p in sorted(meta["packages"], key=lambda p: p["name"]):
        crate_dir = Path(p["manifest_path"]).parent
        used = set()
        for rs in sorted(crate_dir.rglob("*.rs")):
            if "target" in rs.relative_to(crate_dir).parts:
                continue
            used.update(USE.findall(rs.read_text(errors="replace")))
        if not used:
            print(f"ok  {p['name']}: uses none of {', '.join(FEATURES)}")
        elif p["name"] in in_loop:
            print(f"ok  {p['name']}: uses {', '.join(sorted(used))}, in configure's loop")
        else:
            print(f"BAD {p['name']}: uses {', '.join(sorted(used))}, missing from configure's loop")
            bad.append(p["name"])
    if bad:
        print(f"features: add {', '.join(bad)} to the `for crate in` loop in configure.ac",
              file=sys.stderr)
        return 1
    print("features: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
