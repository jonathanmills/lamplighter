#!/usr/bin/env python3.12
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
"""The C daemon's changelog processing on a stand-in Lustre (c/fakelustre.c):
a tree is scanned, changed as Lustre would change it (new FIDs), the
changelog records Lustre writes for that are replayed (--readlog --once),
and the database must then match the tree exactly, before and after a
rescan (--scan --once):
  - NAMES has one row per name: the entry's FID, its parent's FID, the name;
  - ENTRIES has exactly the tree's FIDs (an old FID left behind fails);
  - every name resolves to its path, through its parents, to the root;
  - what only the database knew about an entry survives the change (a
    creation_time set in the database before it: the entry was moved, not
    dropped and made again from the filesystem);
  - the records are acknowledged: no clear is refused by the MDT (the
    stand-in applies Lustre's rule: never below the reader's pointer), and
    each MDT's last clear is its last record; when another process cleared
    further, the refusals are not errors (no ERROR line, no pipeline error);
  - what derives from the attributes follows them: each file's stored mode
    is the file's, and its modeguard status agrees with it (invalid when
    world-writable), so a status computed before a change is not carried
    across it.

The cases are migrations to another MDT (`lfs migrate -m`), with the
records Lustre 2.17 writes: an entry gets a new FID, and its MIGRT record
has the new FID in t=, the old one in s=, and, for an entry inside the
migrated directory, the directory's OLD FID in p= and the new one in sp=
(observed on a real DNE filesystem). Robinhood's reader took p= as the new
parent, leaving names under a directory that no longer exists (1.1.0).
A migrated directory becomes a striped directory with one stripe, as on
Lustre: its entries' link EA names the stripe object as their parent, not
the directory's master FID, which is the one the database must keep (a
name under the stripe FID is an alias: 1.1.1's first MIGRT fix wrote one).
A control case creates a striped directory (`lfs mkdir -c 2`) through
MKDIR and CREAT records, whose p= is the master FID.

Usage: chglogtest.py --engine DIR [--cand BIN] [--only NAME]
  DIR: a C build with Lustre and changelogs (src/robinhood/lamplighter),
  e.g. build_current_lustre.sh's /build/current-lustre
  BIN: the Rust daemon (stage 5c: examples/lamplighter, Lustre build), which
  then reads the records and rescans; the first scan stays C's (--alter-db)
"""

import argparse
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
TOP = Path("/build/chglogtest")
FS = TOP / "fs"
DB = "robinhood_chglogtest"
FAKE = "/build/difftest-c-lustre/fakelustre.so"
FAKE_SEQ = 0x200000400
KNOWN = 1000000000     # 2001-09-09: a creation_time only the database has

# Each case: the tree, entries made after the first scan ("later"), then
# the change: entries that get a new FID (path -> "<FID> [stripe=<FID>...]",
# "-" for the same FID: a directory striped from the start), and the
# changelog records, one per line:
#   <MDT> <index> <type> <flags> t=... p=... <name> [s=... sp=... <sname>]
# {path} is the FID a path had before (its inode FID), {+path} after.
CASES = [
    {
        "name": "migrated directory with a file (directory's record first)",
        "tree": ["t/m0/", "t/m0/y"],
        "new": {"t/m0": "[0x240006990:0x16:0x0] stripe=[0x240006991:0x4:0x0]",
                "t/m0/y": "[0x240006990:0x17:0x0]"},
        "records": [
            "MDT0000 1 MIGRT 0x0 t={+t/m0} p={t} m0 s={t/m0} sp={t} m0",
            "MDT0000 2 MIGRT 0x0 t={+t/m0/y} p={t/m0} y s={t/m0/y} sp={+t/m0} y",
        ],
    },
    {
        "name": "migrated directory with a file (file's record first)",
        "tree": ["t/m0/", "t/m0/y"],
        "new": {"t/m0": "[0x240006990:0x16:0x0] stripe=[0x240006991:0x4:0x0]",
                "t/m0/y": "[0x240006990:0x17:0x0]"},
        "records": [
            "MDT0000 1 MIGRT 0x0 t={+t/m0/y} p={t/m0} y s={t/m0/y} sp={+t/m0} y",
            "MDT0000 2 MIGRT 0x0 t={+t/m0} p={t} m0 s={t/m0} sp={t} m0",
        ],
    },
    {
        "name": "migrated directory with files on two MDTs",
        "tree": ["t/m2/", "t/m2/x", "t/m2/z"],
        "new": {"t/m2": "[0x240006990:0x20:0x0] stripe=[0x240006991:0x6:0x0]", "t/m2/x": "[0x240006990:0x21:0x0]",
                "t/m2/z": "[0x240006990:0x22:0x0]"},
        "records": [
            "MDT0001 1 MIGRT 0x0 t={+t/m2} p={t} m2 s={t/m2} sp={t} m2",
            "MDT0000 1 MIGRT 0x0 t={+t/m2/x} p={t/m2} x s={t/m2/x} sp={+t/m2} x",
            "MDT0000 2 MIGRT 0x0 t={+t/m2/z} p={t/m2} z s={t/m2/z} sp={+t/m2} z",
        ],
    },
    {
        "name": "migrated directory whose file keeps its FID",
        "tree": ["t/m1/", "t/m1/f"],
        "new": {"t/m1": "[0x240006990:0x18:0x0] stripe=[0x240006991:0x7:0x0]"},
        "records": ["MDT0000 1 MIGRT 0x0 t={+t/m1} p={t} m1 s={t/m1} sp={t} m1"],
    },
    {
        "name": "migrated directory with a file and a subdirectory",
        "tree": ["t/m2/", "t/m2/z", "t/m2/sub/", "t/m2/sub/w"],
        "new": {"t/m2": "[0x2c0004280:0x10:0x0] stripe=[0x2c0004281:0x4:0x0]",
                "t/m2/sub": "[0x2c0004280:0x11:0x0] stripe=[0x2c0004281:0x5:0x0]",
                "t/m2/z": "[0x2c0004280:0x12:0x0]", "t/m2/sub/w": "[0x2c0004280:0x13:0x0]"},
        "records": [
            "MDT0003 1 MIGRT 0x0 t={+t/m2/z} p={t/m2} z s={t/m2/z} sp={+t/m2} z",
            "MDT0003 2 MIGRT 0x0 t={+t/m2/sub/w} p={t/m2/sub} w s={t/m2/sub/w} sp={+t/m2/sub} w",
            "MDT0003 3 MIGRT 0x0 t={+t/m2/sub} p={t/m2} sub s={t/m2/sub} sp={+t/m2} sub",
            "MDT0003 4 MIGRT 0x0 t={+t/m2} p={t} m2 s={t/m2} sp={t} m2",
        ],
    },
    {
        "name": "striped directory made after the scan (control)",
        "tree": ["t5/"],
        "later": ["t5/striped/", "t5/striped/a", "t5/striped/bb"],
        "new": {"t5/striped": "- stripe=[0x200007160:0x3:0x0],[0x240006992:0x3:0x0]"},
        "records": [
            "MDT0000 1 MKDIR 0x0 t={t5/striped} p={t5} striped",
            "MDT0000 2 CREAT 0x0 t={t5/striped/a} p={t5/striped} a",
            "MDT0001 1 CREAT 0x0 t={t5/striped/bb} p={t5/striped} bb",
        ],
    },
    {
        # after a migration, later events are logged on the MDT the entry
        # moved to, whose reader may get to them before the MIGRT; the
        # change made the file safe (modeguard: invalid -> ok)
        "name": "migrated file, a chmod about its new FID first (666 -> 600)",
        "tree": ["t/s/", "t/s/q"],
        "modes": {"t/s/q": 0o666},
        "chmod": {"t/s/q": 0o600},
        "new": {"t/s/q": "[0x240006990:0x30:0x0]"},
        "records": [
            "MDT0000 1 SATTR 0x0 t={+t/s/q}",
            "MDT0000 2 MIGRT 0x0 t={+t/s/q} p={t/s} q s={t/s/q} sp={t/s} q",
        ],
    },
    {
        # the mirror, which matters: a stale "ok" would let a policy run
        # skip a world-writable file (modeguard: ok -> invalid)
        "name": "migrated file, a chmod about its new FID first (644 -> 666)",
        "tree": ["t/s/", "t/s/q"],
        "modes": {"t/s/q": 0o644},
        "chmod": {"t/s/q": 0o666},
        "new": {"t/s/q": "[0x240006990:0x31:0x0]"},
        "records": [
            "MDT0000 1 SATTR 0x0 t={+t/s/q}",
            "MDT0000 2 MIGRT 0x0 t={+t/s/q} p={t/s} q s={t/s/q} sp={t/s} q",
        ],
    },
    {
        # another process using the same reader id cleared MDT0000 further:
        # the MDT refuses the clears below; they are not errors
        "name": "records already cleared further by another reader",
        "tree": ["t/c/", "t/c/k"],
        "new": {"t/c/k": "[0x240006990:0x40:0x0]"},
        "cleared": {"MDT0000": 50},
        "records": ["MDT0000 1 MIGRT 0x0 t={+t/c/k} p={t/c} k s={t/c/k} sp={t/c} k"],
    },
    {
        "name": "migrated file",
        "tree": ["t/d/", "t/d/g"],
        "new": {"t/d/g": "[0x240006990:0x19:0x0]"},
        "records": ["MDT0000 1 MIGRT 0x0 t={+t/d/g} p={t/d} g s={t/d/g} sp={t/d} g"],
    },
]


def big_migration(n: int) -> dict:
    """a directory of n files migrated, its record on another MDT than its
    files' (two readers: their moves run at the same time)"""
    files = [f"t/big/f{i}" for i in range(n)]
    new = {"t/big": "[0x2c0005000:0x1:0x0] stripe=[0x2c0005001:0x1:0x0]"}
    new.update({f: f"[0x2c0005000:0x{i + 2:x}:0x0]" for i, f in enumerate(files)})
    records = [f"MDT0000 {i + 1} MIGRT 0x0 t={{+{f}}} p={{t/big}} {f.split('/')[-1]} s={{{f}}} sp={{+t/big}} "
               f"{f.split('/')[-1]}" for i, f in enumerate(files)]
    # the directory's record arrives once a quarter of its entries are done
    records.insert(n // 4, "MDT0001 1 MIGRT 0x0 t={+t/big} p={t} big s={t/big} sp={t} big")
    return {"name": f"migrated directory of {n} files (two readers)", "tree": ["t/big/"] + files,
            "new": new, "records": records}


CASES.append(big_migration(400))

CONF = """General {{ fs_path = {fs}; fs_type = lustre; check_mounted = no; }}
Log {{ debug_level = EVENT; log_file = stderr; report_file = stderr; alert_file = stderr; }}
ListManager {{ MySQL {{ server = mariadb; db = {db}; user = robinhood;
    password_file = /devenv/engine/db.password; engine = InnoDB; }} }}
# modeguard on files: a world-writable file is invalid (its status, set
# from its mode, must follow the mode)
define_policy modeguard {{ status_manager = modeguard; scope {{ type == file }}
    default_action = modeguard.enforce_mode; default_lru_sort_attr = none; }}
modeguard_config {{ set_mask = "0000"; clear_mask = "0002"; }}
ChangeLog {{
    MDT {{ mdt_name = "MDT0000"; reader_id = "cl1"; }}
    MDT {{ mdt_name = "MDT0001"; reader_id = "cl1"; }}
    MDT {{ mdt_name = "MDT0002"; reader_id = "cl1"; }}
    MDT {{ mdt_name = "MDT0003"; reader_id = "cl1"; }}
}}
"""


def sql(query: str, db: str | None = DB) -> list[list[str]]:
    cmd = ["mysql", "-h", "mariadb", "-u", "root", "-pdevroot", "-N", "-e", query] + ([db] if db else [])
    p = subprocess.run(cmd, capture_output=True, text=True)
    if p.returncode:
        raise SystemExit(f"sql: {query}: {p.stderr}")
    return [line.split("\t") for line in p.stdout.splitlines()]


def fid_str(seq: int, oid: int) -> str:
    return f"0x{seq:x}:0x{oid:x}:0x0"


def tree_fids(new: dict[str, str]) -> dict[str, str]:
    """path below the mount -> FID, as the stand-in gives them"""
    fids = {"": fid_str(FAKE_SEQ, os.lstat(FS).st_ino)}
    for root, dirs, files in os.walk(FS):
        for n in dirs + files:
            p = os.path.join(root, n)
            rel = os.path.relpath(p, FS)
            fid = new.get(rel, "-").split()[0]
            fids[rel] = fid.strip("[]") if fid != "-" else fid_str(FAKE_SEQ, os.lstat(p).st_ino)
    return fids


def run(binary: str, args: list[str], env: dict[str, str]) -> str:
    p = subprocess.run([binary, "-f", str(TOP / "conf")] + args,
                       capture_output=True, text=True, errors="replace", cwd="/tmp", env=env, timeout=300)
    if p.returncode:
        raise SystemExit(f"lamplighter {' '.join(args)} exited with {p.returncode}:\n{p.stderr[-2000:]}")
    return p.stderr


def check(fids: dict[str, str], created: dict[str, str]) -> list[str]:
    """differences between the database and the tree"""
    bad = []
    root = sql("SELECT value FROM VARS WHERE varname='RootId'")[0][0]
    want = sorted((fids[rel], fids[os.path.dirname(rel)], os.path.basename(rel)) for rel in fids if rel)
    have = sorted(tuple(r) for r in sql("SELECT id, parent_id, name FROM NAMES"))
    if have != want:
        bad.append("NAMES differs from the tree:")
        bad += [f"    - {r}" for r in want if r not in have] + [f"    + {r}" for r in have if r not in want]
        dup = {r[0] for r in have if sum(1 for s in have if s[0] == r[0]) > 1}
        bad += [f"    (several names for {d})" for d in sorted(dup)]
    ids = sorted(r[0] for r in sql("SELECT id FROM ENTRIES"))
    if ids != sorted(f for rel, f in fids.items() if rel):
        bad.append(f"ENTRIES ids {ids} are not the tree's {sorted(f for rel, f in fids.items() if rel)}")
    # every name resolves to its path, through its parents, to the root
    parent = {r[0]: (r[1], r[2]) for r in have}
    for rel, f in fids.items():
        if not rel:
            continue
        parts, cur = [], f
        while cur != root and cur in parent and len(parts) < 64:
            cur, name = parent[cur]
            parts.insert(0, name)
        if cur != root or "/".join(parts) != rel:
            bad.append(f"{rel} ({f}) resolves to {'/'.join(parts)!r} ending at {cur}, not the root")
    # the stored mode is the file's, and modeguard's status agrees with it
    col = sql(f"SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='{DB}' "
              "AND TABLE_NAME='ENTRIES' AND COLUMN_NAME LIKE '%modeguard%status%'")
    rows = {r[0]: r[1:] for r in sql(f"SELECT id, mode, {col[0][0]} FROM ENTRIES WHERE type='file'")} if col else {}
    if not col:
        bad.append("no modeguard status column in ENTRIES")
    for rel, f in fids.items():
        p = FS / rel
        if not rel or not p.is_file() or p.is_symlink():
            continue
        mode = os.lstat(p).st_mode & 0o7777
        want = ["%d" % mode, "invalid" if mode & 0o002 else "ok"]
        if rows.get(f) != want:
            bad.append(f"{rel}: mode, modeguard status {rows.get(f)}, the file's: {want}")
    # what was known before (creation_time), by path
    now = {r[0]: r[1] for r in sql("SELECT id, creation_time FROM ENTRIES")}
    for rel, t in created.items():
        if now.get(fids.get(rel)) != t:
            bad.append(f"{rel}: creation_time {now.get(fids.get(rel))}, was {t}")
    return bad


def check_clears(case: dict, log: str) -> list[str]:
    """the records were acknowledged, and refusals were not errors"""
    bad = []
    clears = [line.split() for line in (TOP / "clears").read_text().splitlines()]
    behind = case.get("cleared", {})
    last = {}
    for rec in case["records"]:
        mdt, index = rec.split()[:2]
        last[mdt] = max(last.get(mdt, 0), int(index))
    for mdt, index in last.items():
        mine = [c for c in clears if c[0] == f"testfs-{mdt}"]
        refused = [c for c in mine if c[4] != "0"]
        if mdt not in behind:
            if refused:
                bad.append(f"{mdt}: {len(refused)} clears refused (below the pointer): {refused[:3]}")
            if not mine or int(mine[-1][2]) != index:
                bad.append(f"{mdt}: last clear {mine[-1][2] if mine else None}, not its last record {index}")
    for line in log.splitlines():
        if "llapi_changelog_clear" in line and "ERROR" in line or "performing callback at stage STAGE_CHGLOG_CLR" in line:
            bad.append(f"logged as an error: {line}")
    return bad


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--engine", required=True)
    ap.add_argument("--cand")
    ap.add_argument("--only")
    a = ap.parse_args()
    c_bin = f"{a.engine}/src/robinhood/lamplighter"
    bin_ = a.cand or c_bin
    failed, total = [], 0
    for case in CASES:
        if a.only and a.only not in case["name"]:
            continue
        shutil.rmtree(TOP, ignore_errors=True)
        FS.mkdir(parents=True)
        def make(paths):
            for p in paths:
                if p.endswith("/"):
                    (FS / p).mkdir(parents=True)
                else:
                    (FS / p).write_text(p + "\n")
        make(case["tree"])
        for rel, mode in case.get("modes", {}).items():
            os.chmod(FS / rel, mode)
        (TOP / "conf").write_text(CONF.format(fs=FS, db=DB))
        (TOP / "fidmap").write_text("")
        (TOP / "changelog").write_text("")
        sql(f"DROP DATABASE IF EXISTS {DB}; CREATE DATABASE {DB}; "
            f"GRANT ALL PRIVILEGES ON {DB}.* TO 'robinhood'@'%';", db=None)
        (TOP / "cleared").write_text("".join(f"testfs-{m} {r}\n" for m, r in case.get("cleared", {}).items()))
        env = dict(os.environ, LD_PRELOAD=FAKE, LL_FAKE_LUSTRE=f"{FS}:testfs", LL_FAKE_FIDMAP=str(TOP / "fidmap"),
                   LL_FAKE_CHANGELOG=str(TOP / "changelog"), LD_LIBRARY_PATH=f"{a.engine}/src/modules/.libs",
                   LL_FAKE_CLEARLOG=str(TOP / "clears"), LL_FAKE_CLEARED=str(TOP / "cleared"))
        run(c_bin, ["--scan", "--once", "--alter-db"], env)
        # something only the database knows (a scan would not set it)
        sql(f"UPDATE ENTRIES SET creation_time={KNOWN}")
        created = {rel: str(KNOWN) for rel in tree_fids({}) if rel}
        make(case.get("later", []))
        for rel, mode in case.get("chmod", {}).items():
            os.chmod(FS / rel, mode)
        before = tree_fids({})
        # the migration: new FIDs, and the records Lustre writes for it
        (TOP / "fidmap").write_text("".join(f"{rel} {fid}\n" for rel, fid in case["new"].items()))
        subst = {rel: f"[{f}]" for rel, f in before.items()}
        subst.update({f"+{rel}": fid.split()[0] for rel, fid in case["new"].items()})
        (TOP / "changelog").write_text("".join(r.format(**subst) + "\n" for r in case["records"]))
        after = tree_fids(case["new"])
        time.sleep(1.1)        # names older than a scan's start are its to clean
        for step, args in (("--readlog", ["--readlog", "--once"]), ("then --scan", ["--scan", "--once"])):
            total += 1
            name = f"{case['name']} [{step}]"
            (TOP / "clears").write_text("")
            log = run(bin_, args, env)
            retries = sum("Retryable DB error" in line for line in log.splitlines())
            bad = check(after, created)
            if step == "--readlog":
                bad += check_clears(case, log)
            if bad:
                # the daemon's errors, if any, to tell why
                bad += [f"log: {line}" for line in log.splitlines()
                        if any(w in line for w in ("Error", "ERROR", "rror ", "eadlock", "CRIT"))][:20]
            if bad:
                failed.append(name)
                print(f"  FAIL  {name}")
                for line in bad:
                    print(f"        {line}")
            else:
                print(f"  PASS  {name}" + (f"  ({retries} database retries)" if retries else ""))
            time.sleep(1.1)
    print(f"chglogtest{' (Rust)' if a.cand else ''}: {total - len(failed)} of {total} steps correct")
    return 1 if failed or not total else 0


if __name__ == "__main__":
    sys.exit(main())
