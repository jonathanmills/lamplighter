#!/usr/bin/env python3.12
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
"""Side-by-side tests (doc/RUST-PLAN.md): run each case's reference and
candidate commands on the same data and compare exit code, standard output
and standard error.

Cases are TOML files (cases/*.toml), one [[case]] table each:

    [[case]]
    name = "lux-du --version"
    reference = ["{ref}/src/robinhood/lux-du", "--version"]
    candidate = ["{rust}/examples/version_banner", "'du' command"]
    sort = false        # optional: compare sorted lines (no defined order)
    stderr = true       # optional: also compare standard error
    env = { NAME = "value" }   # optional: environment for both commands
    argv0 = "lux-du"    # optional: the program name both commands run as
    sql = true          # optional: also compare the SQL each side sends
                        # (logged by c/sqllog.so, preloaded on libmariadb)
    files = ["{src}/doc/templates/**/*.conf"]   # optional: one comparison per
                        # matching file, with {file} in the commands
    args = ["..."]      # optional: arguments appended to both commands

Placeholders: {ref} the C reference build, {cur} the current C build,
{rust} cargo's release directory, {conf} the harness's engine config,
{cdump} the C cfgdump (c/cfgdump.c, linked with the reference parser),
{cload} the C cfgload (c/cfgload.c, the reference configuration modules),
{cdb} the C dbtest (c/dbtest.c, the reference list manager),
{cwr} the C wrtest (c/wrtest.c, the reference list manager's writes),
{src} the repository, {here} this directory.
Log line prefixes (date, time, [pid/thread]) and the names of temporary
tables (TMP_TABLE_<pid>_<thread>) are normalized, since they differ
between any two runs. Each side gets LD_LIBRARY_PATH for the
engine modules of the build its command comes from: the current build's
for its own tools, the reference's for everything else (the C harnesses,
which load the reference's modules, and the Rust candidates, which look
for the same module files).

Usage: difftest.py --ref DIR --cur DIR --rust DIR [--only NAME] cases/*.toml
"""

import argparse
import difflib
import re
import subprocess
import sys
import tomllib
from pathlib import Path

LOG_PREFIX = re.compile(r"^\d{4}/\d\d/\d\d \d\d:\d\d:\d\d [^ \[\n]*\[\d+/\d+\] ", re.M)
# the list manager's temporary tables are named after the process and thread
TMP_TABLE = re.compile(r"TMP_TABLE_\d+_\d+")


SQL_SHIM = "/build/difftest-c/sqllog.so"


def run(cmd: list[str], env_lib: str | None, extra_env: dict[str, str], sql: bool = False,
        argv0: str | None = None) -> tuple[int, str, str, str]:
    import os
    import tempfile
    env = dict(os.environ)
    env.update(extra_env)
    if env_lib:
        env["LD_LIBRARY_PATH"] = env_lib
    log = None
    if sql:
        fd, log = tempfile.mkstemp(prefix="sql-")
        os.close(fd)
        env["LL_SQL_LOG"] = log
        # after any preload of the case's own (the Lustre stand-in)
        env["LD_PRELOAD"] = " ".join(p for p in (extra_env.get("LD_PRELOAD"), SQL_SHIM) if p)
    try:
        exe = cmd[0]
        if argv0:
            cmd = [argv0, *cmd[1:]]
        p = subprocess.run(cmd, executable=exe, capture_output=True, text=True, errors="replace", env=env, timeout=300)
        queries = Path(log).read_text(errors="replace") if log else ""
    finally:
        if log:
            os.unlink(log)
    return p.returncode, p.stdout, p.stderr, queries


def normalize(text: str, sort: bool) -> list[str]:
    lines = TMP_TABLE.sub("TMP_TABLE_<pid>", LOG_PREFIX.sub("<log> ", text)).splitlines()
    return sorted(lines) if sort else lines


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ref", required=True)
    ap.add_argument("--cur", required=True)
    ap.add_argument("--rust", required=True)
    ap.add_argument("--conf", default=str(Path(__file__).parent / "difftest.conf"))
    ap.add_argument("--cdump", default="/build/difftest-c/cfgdump")
    ap.add_argument("--cload", default="/build/difftest-c/cfgload")
    ap.add_argument("--cdb", default="/build/difftest-c/dbtest")
    ap.add_argument("--cwr", default="/build/difftest-c/wrtest")
    ap.add_argument("--src", default=str(Path(__file__).resolve().parents[2]))
    ap.add_argument("--only")
    ap.add_argument("--quiet", action="store_true", help="print failures and the summary only")
    ap.add_argument("files", nargs="+")
    a = ap.parse_args()
    subst = {"ref": a.ref, "cur": a.cur, "rust": a.rust, "conf": a.conf, "cdump": a.cdump, "cload": a.cload, "cdb": a.cdb, "cwr": a.cwr,
             "src": a.src, "here": str(Path(__file__).resolve().parent)}

    def expand(cmd, file=None):
        return [part.format(**subst, file=file or "") for part in cmd]

    def libs(cmd):
        if cmd[0].startswith(a.cur + "/"):
            return f"{a.cur}/src/modules/.libs"
        return f"{a.ref}/src/modules/.libs"

    import glob

    def instances(case):
        if "files" not in case:
            yield case["name"], None
            return
        found = sorted({f for pat in case["files"] for f in glob.glob(pat.format(**subst), recursive=True)})
        if not found:
            raise SystemExit(f"{case['name']}: no file matches {case['files']}")
        for f in found:
            yield f"{case['name']}: {f.replace(subst['src'] + '/', '')}", f

    failed, total = [], 0
    for f in a.files:
        for case in tomllib.loads(Path(f).read_text())["case"]:
          for name, file in instances(case):
            if a.only and a.only not in name:
                continue
            total += 1
            ref, cand = expand(case["reference"], file), expand(case["candidate"], file)
            ref += expand(case.get("args", []), file)
            cand += expand(case.get("args", []), file)
            env = {k: v.format(**subst, file=file or "") for k, v in case.get("env", {}).items()}
            sql = case.get("sql", False)
            argv0 = case.get("argv0")
            r, c = run(ref, libs(ref), env, sql, argv0), run(cand, libs(cand), env, sql, argv0)
            sort, with_err = case.get("sort", False), case.get("stderr", False)
            parts = [("exit code", [str(r[0])], [str(c[0])]),
                     ("stdout", normalize(r[1], sort), normalize(c[1], sort))]
            if with_err:
                parts.append(("stderr", normalize(r[2], sort), normalize(c[2], sort)))
            if sql:
                parts.append(("SQL", normalize(r[3], False), normalize(c[3], False)))
            bad = [(what, x, y) for what, x, y in parts if x != y]
            if not bad:
                if not a.quiet:
                    print(f"  PASS  {name}  ({len(parts[1][1])} lines)")
                continue
            failed.append(name)
            print(f"  FAIL  {name}")
            for what, x, y in bad:
                print(f"        {what} differs:")
                for line in list(difflib.unified_diff(x, y, "reference", "candidate", lineterm="", n=1))[:40]:
                    print("        " + line)
    print(f"difftest: {total - len(failed)} of {total} cases identical")
    return 1 if failed or not total else 0


if __name__ == "__main__":
    sys.exit(main())
