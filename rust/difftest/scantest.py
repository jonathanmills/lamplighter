#!/usr/bin/env python3.12
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
"""Side-by-side scans (stage 5b, doc/RUST-PLAN.md): the reference engine
and the candidate scan the same tree, each into its own database, and the
databases must be the same afterwards, table by table, and so must the
logs. Threads make the order of SQL statements vary, so a scan is compared
by its result, not by its queries.

Cases are TOML files (scan-cases/*.toml), one [[case]] table each:

    [[case]]
    name = "rescan after changes"
    tree = "rescan"        # optional: a tree of the case's own, in
                           # /build/scantree/<tree>, built by `prepare`
                           # (without it, the shared, read-only /data)
    prepare = "mkdir -p a/b && echo x > a/f"    # shell, in the tree
    replace = [["nb_threads_scan = 4;", "nb_threads_scan = 4; Ignore { ... }"]]
                           # optional: changes to difftest.conf for the case
    [[case.step]]
    run = "rm a/f"         # optional: shell, in the tree, before the scan
    args = ["--scan", "--once"]    # the engine's arguments (-f added)
    signal = "TERM"        # optional: send this signal `after` seconds,
    after = 1.5            # on the real clock; then only the exit code,
    keep = ["^SigHdlr"]    # the log lines matching `keep` and the
    vars = ["LastScanStatus"]   # variables in `vars` are compared
    rc = 0                 # the reference's expected exit code (default 0,
                           # or 128 + the signal)

The steps run in lockstep: each step changes the tree once, then both
sides scan it, so both see the same files with the same inode numbers
(entry ids are made of them). After each step, every table of both
databases is dumped (rows sorted) and compared, with the logs (sorted).
The clock is fixed (LL_FAKE_TIME, a later second at each step).
A scan reads directories and symlinks, and with relatime the first read
after a change updates their access time: the side that scans second
would see a later one. So after `prepare` and after each `run`, their
access times are set a day ahead of the real clock, which relatime does
not touch (files are only stat'ed: they keep their times).
Normalized: log prefixes, the database names and configuration files,
the scan durations, where a line too long was cut (it depends on the
prefix), the timing columns of the pipeline statistics and how much was
batched, the lines the pipeline's flush and its workers log as they
end, and the ms-per-entry variables: they measure the machine and
its threads' timing, not the engine.

Usage: scantest.py --ref DIR --cand CMD [--only NAME] scan-cases/*.toml
  --cand: the candidate engine ("ref" runs the reference against itself,
  which checks that the comparison is deterministic)
"""

import argparse
import difflib
import os
import re
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
DBS = {"ref": "robinhood_scan_ref", "cand": "robinhood_scan_cand"}
TREES = Path("/build/scantree")
ENV = Path("/build/difftest-env/scan")
SQL_SHIM = "/build/difftest-c/sqllog.so"
FAKE_TIME = 1796000000

LOG_PREFIX = re.compile(r"^\d{4}/\d\d/\d\d \d\d:\d\d:\d\d [^ \[\n]*\[\d+/\d+\] ", re.M)
TMP_TABLE = re.compile(r"TMP_TABLE_\d+_\d+")
DURATION = re.compile(r"Duration = [0-9.]+s")
# (with the padding: a time of 100 ms or more is one column wider)
DECIMAL = re.compile(r" *\d+\.\d+")
BATCHED = re.compile(r" [0-9.]+% batched \(avg batch size: [0-9.]+\)$")
MS_VARS = re.compile(r"^(LastScan(Avg|Cur)MsPerEntry)\t.*$", re.M)
# EntryProcessor_Terminate logs how many threads still run each time one
# ends, if it is still waiting then: how many lines, and their counts,
# depend on the threads' timing; and a worker logs its end after telling
# it, so the process may exit first
FLUSH_WAIT = re.compile(r"^EntryProc \| (Waiting for (entry processor pipeline flush|current operations to end): "
                        r"|Pipeline worker thread #\d+ terminated$)")
# a log line is cut at 2048 bytes with its prefix, whose length varies
# (process and thread ids): the cut is compared at a fixed length
TRUNCATED = re.compile(r"^(.{1900}).*(\.\.\. <Line truncated\. Original size=\d+>)$")


def mysql(*args: str, db: str | None = None) -> str:
    cmd = ["mysql", "-h", "mariadb", "-u", "root", "-pdevroot", "-N"]
    if db:
        cmd.append(db)
    p = subprocess.run(cmd + list(args), capture_output=True, text=True, errors="replace")
    if p.returncode:
        raise SystemExit(f"mysql {' '.join(args)}: {p.stderr}")
    return p.stdout


def conf_for(side: str, tree: Path | None, replace: list[list[str]]) -> Path:
    """difftest.conf, on this side's database (and tree), with the case's
    replacements"""
    text = (HERE / "difftest.conf").read_text()
    for old, new in replace:
        if old not in text:
            raise SystemExit(f"replace: {old!r} is not in difftest.conf")
        text = text.replace(old, new)
    text = text.replace("db = robinhood_difftest;", f"db = {DBS[side]};")
    if tree is not None:
        text = text.replace("fs_path = /data;", f"fs_path = {tree};\n    check_mounted = no;")
    ENV.mkdir(parents=True, exist_ok=True)
    path = ENV / f"{side}.conf"
    path.write_text(text)
    return path


def fresh_db(ref: str, side: str, conf: Path) -> None:
    db = DBS[side]
    mysql("-e", f"DROP DATABASE IF EXISTS {db}; CREATE DATABASE {db}; "
                f"GRANT ALL PRIVILEGES ON {db}.* TO 'robinhood'@'%';")
    # the schema, created by the reference list manager (as setup_lustre.sh)
    subprocess.run(["/build/difftest-c/dbtest", str(conf), "@lmgrcreate"], cwd="/tmp", capture_output=True,
                   env=dict(os.environ, LD_LIBRARY_PATH=f"{ref}/src/modules/.libs"), check=True)


def dump(side: str) -> list[str]:
    db = DBS[side]
    out = []
    for t in mysql("-e", "SHOW TABLES", db=db).split():
        out.append(f"== {t}")
        out += sorted(mysql("-e", f"SELECT * FROM {t}", db=db).splitlines())
    return MS_VARS.sub(r"\1\t<ms>", "\n".join(out)).splitlines()


def normalize_log(text: str) -> list[str]:
    text = LOG_PREFIX.sub("", text)
    text = TMP_TABLE.sub("TMP_TABLE_<pid>", text)
    for side, db in DBS.items():
        text = text.replace(db, "<db>").replace(str(ENV / f"{side}.conf"), "<conf>")
    text = DURATION.sub("Duration = <s>", text)
    lines = []
    for line in text.splitlines():
        if FLUSH_WAIT.match(line):
            continue
        if line.startswith("STATS |"):
            # how much DB_APPLY batched depends on what was waiting
            # there at the time, which threads decide: timing too
            line = DECIMAL.sub(" <n>", BATCHED.sub("", line))
        line = TRUNCATED.sub(r"\1\2", line)
        lines.append(line)
    return sorted(lines)


def freeze_atimes(tree: Path) -> None:
    import time
    ahead = int(time.time()) + 86400
    subprocess.run(["find", ".", "(", "-type", "d", "-o", "-type", "l", ")", "-execdir", "touch", "-h", "-a", "-d",
                    f"@{ahead}", "{}", "+"], cwd=tree, check=True)


def run(cmd: list[str], conf: Path, args: list[str], ref: str, now: int,
        signal: tuple[int, float] | None = None, edits: list[list[str]] | None = None) -> tuple[int, str, str]:
    """Run an engine. With `signal` (number, delay), on the real clock: the
    signal is sent after the delay (the daemons poll for signals every
    second of time(), which the fixed clock stops). With `edits`, the
    configuration file is changed just before the signal (for SIGHUP),
    and restored once the engine has ended."""
    env = dict(os.environ, LD_PRELOAD=SQL_SHIM, LD_LIBRARY_PATH=f"{ref}/src/modules/.libs")
    env.pop("LL_SQL_LOG", None)
    if signal is None:
        env["LL_FAKE_TIME"] = str(now)
        p = subprocess.run(cmd + args + ["-f", str(conf)], capture_output=True, text=True, errors="replace", env=env,
                           timeout=600, cwd="/tmp")
        return p.returncode, p.stdout, p.stderr
    import time
    env.pop("LL_FAKE_TIME", None)
    p = subprocess.Popen(cmd + args + ["-f", str(conf)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                         errors="replace", env=env, cwd="/tmp")
    time.sleep(signal[1])
    original = conf.read_text()
    if edits:
        text = original
        for old, new in edits:
            if old not in text:
                p.kill()
                raise SystemExit(f"reload: {old!r} is not in the configuration")
            text = text.replace(old, new)
        conf.write_text(text)
    p.send_signal(signal[0])
    try:
        out, err = p.communicate(timeout=600)
    finally:
        conf.write_text(original)
    return p.returncode, out, err


def var(side: str, name: str) -> str:
    return mysql("-e", f"SELECT value FROM VARS WHERE varname='{name}'", db=DBS[side]).strip()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ref", required=True)
    ap.add_argument("--cand", required=True)
    ap.add_argument("--only")
    ap.add_argument("files", nargs="+")
    a = ap.parse_args()
    ref_cmd = [f"{a.ref}/src/robinhood/lamplighter"]
    cand_cmd = ref_cmd if a.cand == "ref" else a.cand.split()
    failed, total = [], 0
    for f in a.files:
        for case in tomllib.loads(Path(f).read_text())["case"]:
            if a.only and a.only not in case["name"]:
                continue
            tree = None
            if "tree" in case:
                tree = TREES / case["tree"]
                shutil.rmtree(tree, ignore_errors=True)
                tree.mkdir(parents=True)
                subprocess.run(["bash", "-ec", case.get("prepare", "")], cwd=tree, check=True)
                freeze_atimes(tree)
            confs = {side: conf_for(side, tree, case.get("replace", [])) for side in DBS}
            for side in DBS:
                fresh_db(a.ref, side, confs[side])
            for k, step in enumerate(case["step"]):
                total += 1
                name = f"{case['name']} [step {k + 1}]"
                if step.get("run"):
                    subprocess.run(["bash", "-ec", step["run"]], cwd=tree, check=True)
                    freeze_atimes(tree)
                now = FAKE_TIME + 1000 * k
                sig = None
                if "signal" in step:
                    import signal as signals
                    sig = (getattr(signals, "SIG" + step["signal"]), step.get("after", 1.0))
                edits = step.get("reload")
                r = run(ref_cmd, confs["ref"], step["args"], a.ref, now, sig, edits)
                c = run(cand_cmd, confs["cand"], step["args"], a.ref, now, sig, edits)
                if sig is None:
                    parts = [("exit code", [str(r[0])], [str(c[0])]),
                             ("stdout", normalize_log(r[1]), normalize_log(c[1])),
                             ("log", normalize_log(r[2]), normalize_log(c[2])),
                             ("database", dump("ref"), dump("cand"))]
                else:
                    # on the real clock, and stopped where the signal finds
                    # them: the exit codes, the log lines `keep` selects,
                    # the variables `vars` names
                    keep = [re.compile(k) for k in step.get("keep", [])]
                    sel = lambda text: sorted(set(l for l in normalize_log(text) if any(k.search(l) for k in keep)))
                    parts = [("exit code", [str(r[0])], [str(c[0])]),
                             ("log", sel(r[2]), sel(c[2])),
                             ("variables", [f"{v}={var('ref', v)}" for v in step.get("vars", [])],
                              [f"{v}={var('cand', v)}" for v in step.get("vars", [])])]
                if os.environ.get("SCANTEST_SHOW") and sig is not None:
                    # the reference's selected lines (to check what a case provokes)
                    for line in parts[1][1]:
                        print(f"        | {line}")
                bad = [(what, x, y) for what, x, y in parts if x != y]
                # the reference must do what the step expects (both sides
                # failing alike, on a broken setup, is not a pass)
                # (SIGHUP and SIGUSR1 do not end the program)
                ends = sig is not None and step["signal"] not in ("HUP", "USR1")
                want = step.get("rc", 128 + sig[0] if ends else 0)
                if r[0] != want:
                    bad.append(("reference exit code (expected)", [str(want)], [str(r[0])]))
                if not bad:
                    if sig is None:
                        print(f"  PASS  {name}  ({len(parts[-1][1])} rows)")
                    else:
                        print(f"  PASS  {name}  ({len(parts[1][1])} log lines, {len(parts[-1][1])} values)")
                    continue
                failed.append(name)
                print(f"  FAIL  {name}")
                for what, x, y in bad:
                    print(f"        {what} differs:")
                    for line in list(difflib.unified_diff(x, y, "reference", "candidate", lineterm="", n=1))[:40]:
                        print("        " + line)
    print(f"scantest: {total - len(failed)} of {total} steps identical")
    return 1 if failed or not total else 0


if __name__ == "__main__":
    sys.exit(main())
