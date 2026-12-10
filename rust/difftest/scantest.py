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
    reset_tree = true      # optional: the tree as it was before the
                           # reference's step, for the candidate's (modes,
                           # times, entries created: actions that change the
                           # tree, stage 6d on)
    args = ["--scan", "--once"]    # the engine's arguments (-f added;
                                   # "{tree}": the side's tree)
    program = "lamplighter-diff"   # optional: another program of the
                                   # engine's (each side's own), not the daemon
    signal = "TERM"        # optional: send this signal `after` seconds,
    after = 1.5            # on the real clock; then only the exit code,
    keep = ["^SigHdlr"]    # the log lines matching `keep` and the
    vars = ["LastScanStatus"]   # variables in `vars` are compared
    rc = 0                 # the reference's expected exit code (default 0,
                           # or 128 + the signal)
    then = [{ signal = "USR1", after = 2.0 }, { open_db = true, when = "updated" }]
                           # optional: more signals, in order; `open_db`
                           # opens the database gate instead (below);
                           # `when` (a regex): first wait for a log line
                           # that matches it (both sides log it; stderr
                           # and the files in {logs} are watched); the
                           # step's own signal takes a `when` too.
                           # Other actions: `clock = 301` moves time()
                           # forward (from now on, in seconds), `shell =
                           # "mv log log.1"` runs in {logs}; `pause = 0.5`
                           # waits that long after the `when`; (Lustre)
                           # `changelog = "..."` adds records for a daemon
                           # reading them (as the step's `changelog`, the
                           # FIDs of the tree after the step's `run`)
    logfiles = ["log"]     # optional: files in {logs} whose contents are
                           # compared after the step (normalized as the
                           # log; on the real clock, the lines `keep` selects)
    logs_dirs = ["copy"]   # optional (case): directories made in each side's
                           # {logs} before the case (targets for copies)
    copies = ["copy"]      # optional: directories of {logs} whose entries
                           # are compared after the step (path, type, mode,
                           # owner, size, mtime, contents' SHA-1): what the
                           # actions wrote outside the tree (stage 6e)
    tree_files = true      # optional: the tree's entries, as each side's
                           # step left it, compared the same way
    queries = ["SELECT fileclass, COUNT(*) FROM ENTRIES GROUP BY fileclass"]
                           # optional, on the real clock: queries whose
                           # results are compared (timestamps vary there)
    fix_replace = [["old", "new"]]
                           # with `fixed`: edits of the reference's
                           # configuration only, giving C an input on which
                           # it is right (the correct result)
    fix_args = ["--check-thresholds", "--once"]
                           # with `fixed`: the reference's arguments for the
                           # step instead (an input on which C is right)
    fixed = "..."          # a C bug the Rust code fixes (doc/RUST-PLAN.md):
    expect = { rc = 0, log = ["..."], queries = ["..."] }
                           # then the candidate's parts named here (rc,
                           # log, queries, logfiles, stdout, vars) are
                           # compared with this correct result, not with
                           # C's; the other parts are still compared with C
    fix_ref = { log = [["^ExecCmd \\| las$", "ExecCmd | last"]] }
                           # or: C's part, with these substitutions made
                           # on each line (regex, replacement), is the
                           # correct result (for a fix that changes a line;
                           # [regex, replacement, n]: on the first n lines
                           # that match only)

A step with an `open_db` reaches the database through a port that
refuses connections until `open_db` opens it (then forwards to MariaDB):
the engine waits in its first connection's retries (three, a second
apart), with its signal thread running, so a reload sent then is done
before the scan starts and the whole scan runs with its values. The gate
opens on the line the reload logs for the value it changes (`when`), and
SIGHUP is sent on the engine's first failed connection (the step's
`when`): after it has read its configuration. Fixed delays failed on a
busy machine: an engine slow to start read the edited file at start-up
(the reload then changed nothing), or C gave up its retries (exit 6).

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
{logs} in a case's `replace` (and a step's `reload`) is each side's own
directory, emptied when the case starts: log files go there.

Normalized: log prefixes, the database names and configuration files,
the scan durations, where a line too long was cut (it depends on the
prefix), the timing columns of the pipeline statistics and how much was
batched, the lines the pipeline's flush and its workers log as they
end, and the ms-per-entry variables: they measure the machine and
its threads' timing, not the engine.

Lustre (stage 5c, --lustre, scan-cases-lustre/*.toml): Lustre builds of
both engines scan a case's tree as a Lustre filesystem, through
c/fakelustre.so (FIDs, the .lustre directories, layouts): `fs_type =
lustre`, and a case's `stripes` (the lines of $LL_FAKE_STRIPES) give its
files' layouts (a step's `stripes` replaces them from that step on;
`fix_stripes`, with `fixed`: the reference's layouts only, an input on
which C is right). `fix_ref` may also correct the reference's
`database` dump (its lines in order, tables headed "== <table>").
The schema is the Lustre reference's (--dbtest).

Changelogs (stage 5c, Lustre mode): a step's `changelog` is the records
the fake MDTs give (c/fakelustre.c's $LL_FAKE_CHANGELOG lines: "<MDT>
<index> <type> <flags> t=<FID> [p=<FID> <name> [s=<FID> sp=<FID>
<sname>]]"), for `--readlog`. "{path}" in a record is the FID that path
(below the tree) had before the step's `run`, "{+path}" the one it has
after it ("{}" the tree's root). Indexes go on from step to step: the
reader starts after the last one it acknowledged. The clears are compared
too: the last record each MDT was cleared to, and the refused clears.
A case's `projids` (the lines of $LL_FAKE_PROJIDS: "<path> <projid>" or
"<path> err=<errno>") give its entries' project ids (0 when not listed);
a step's replace them from that step on. `hsm` does the same for the
files' HSM states ($LL_FAKE_HSM: "<path> <states> <archive id>
[<action>]" or "<path> err=<errno>"; no state when not listed).
The HSM requests (llapi_hsm_request) are recorded in each side's
{logs}/hsmreq (compare it with `logfiles`); the requests for the FIDs
listed in the environment's hsmreq_err file ("<FID> <errno>", a case's
`hsmreq_err` or a step's run writing it) fail. A daemon step's `shell`
action may change the HSM states while the engine runs (writing
/build/difftest-env/scan/hsm, stage 6g); the candidate starts from the
states the reference started from.

In daemon mode (no --once, a signal ends the run), the clears are
compared too, and each side starts from the step's records alone (the
records a `changelog` action adds come while it runs).

A case's `env` (a table) adds environment variables to both sides' runs
(c/sqllog.c's LL_SLOW_DIR and LL_SLOW_SECS: a directory whose first
reading is slow, a scan thread that hangs; LL_FAKE_STATFS: a filesystem's
usage; c/fakelustre.c's LL_FAKE_OSTS and LL_FAKE_POOLS); "{logs}" in a
value is each side's own directory.

A policy run (stage 6c) waits on time(): C's rh_sleep() waits until the
clock has moved, so a frozen clock never ends it. A step with `run_clock
= true` starts both sides' clock at the step's second and lets it run
($LL_FAKE_TIME="<second>+"); what then depends on the machine's timing
is normalized: the run's duration and rates, the lines its waits and
limit checks log (whether they come depends on how fast the workers
were), and any number within two minutes after the step's second (times
written then: the run's start and end, the entries' update times). Such
a step also sets the tripwire ($LL_TRIPWIRE: the tree; `tripwire =
false` to leave it off): c/sqllog.c aborts the process on any call that
would change something in the tree (removing, renaming, linking,
creating, changing modes, owners, times or xattrs, opening for writing),
so a dry run that reaches an action fails the step. A step's `sql` (a
list of statements) is run on both sides' databases before it (a
maintenance date in VARS, for instance).

Actions that delete (stage 6f): a case with `own_trees = true` gives
each side a tree of its own (/build/scantree/<tree>-ref and -cand),
built by the same `prepare`, changed by the same `run`s (with $SIDE set
to "ref" or "cand", and $HSMREQ_ERR to that side's file of failing HSM
requests); each side scans and acts on its own. The entry ids differ
(inode numbers, the stand-in's FIDs), so everything compared shows an id
as the path it names ("<id:sub/f>", "<id:.>" for the root: the path the
side's tree had for that inode when last seen, before or after a step;
hard links: the first name; which name the database gives such an
entry depends on hashes of its ids: a case's `log_replace`, which then
applies to every part compared, makes the names one), each side's tree
as the case's tree path,
and the database's name hashes (NAMES.pkn, made of ids) as "<sha1>";
`.lustre` is left out of `tree_files`. Those cases need distinct sort
times: entries that tie would come in either side's inode order.

A file's `[fix_all]` table (`fixed`, `fix_ref`, `log_replace`) applies
to each of its cases: a C bug that shows in all of them (its
substitutions come after a step's own).

A case's `log_replace` (a list of [regex, replacement]) is applied to
both sides' logs: for what differs between the runs without being the
engines' behaviour (the stand-in's limits, a path each side has its
own); it says why in a comment.

Usage: scantest.py --ref DIR --cand CMD [--only NAME] [--lustre --dbtest D] scan-cases/*.toml
  --cand: the candidate engine ("ref" runs the reference against itself,
  which checks that the comparison is deterministic)
"""

import argparse
import signal as signal_mod
import difflib
import os
import re
import shutil
import subprocess
import sys
import time
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
DBS = {"ref": "robinhood_scan_ref", "cand": "robinhood_scan_cand"}
TREES = Path("/build/scantree")
ENV = Path("/build/difftest-env/scan")
SQL_SHIM = "/build/difftest-c/sqllog.so"
# the case's own environment variables (`env`)
CASE_ENV: dict[str, str] = {}
FAKE_LUSTRE = "/build/difftest-c-lustre/fakelustre.so"
DBTEST = "/build/difftest-c/dbtest"
# the Lustre mode's environment for each side's engine (set for each case)
LUSTRE_ENV: dict[str, dict[str, str]] = {}
FAKE_TIME = 1796000000


def logs_dir(side: str) -> Path:
    return ENV / f"logs-{side}"


def clock_file(side: str) -> Path:
    return ENV / f"clock-{side}"

LOG_PREFIX = re.compile(r"^\d{4}/\d\d/\d\d \d\d:\d\d:\d\d [^ \[\n]*\[\d+/\d+\] ", re.M)
TMP_TABLE = re.compile(r"TMP_TABLE_\d+_\d+")
DURATION = re.compile(r"Duration = [0-9.]+s")
# (with the padding: a time of 100 ms or more is one column wider)
DECIMAL = re.compile(r" *\d+\.\d+")
BATCHED = re.compile(r" [0-9.]+% batched \(avg batch size: [0-9.]+\)$")
MS_VARS = re.compile(r"^(LastScan(Avg|Cur)MsPerEntry)\t.*$", re.M)
PARENT_FD = re.compile(r"<parent_fd=\d+>")
CL_VARS = re.compile(r"^(CL_Last\w+\t\d+:\d+\.\d+):\d+\.\d+$", re.M)
# EntryProcessor_Terminate logs how many threads still run each time one
# ends, if it is still waiting then: how many lines, and their counts,
# depend on the threads' timing; and a worker logs its end after telling
# it, so the process may exit first
FLUSH_WAIT = re.compile(r"^EntryProc \| (Waiting for (entry processor pipeline flush|current operations to end): "
                        r"|Pipeline worker thread #\d+ terminated$)"
                        # the one-shot statistics thread, detached: whether
                        # it connects and logs this before the process
                        # exits is the threads' timing (both engines)
                        r"|^Main \| Statistics thread started$")
# a policy run on the running clock (`run_clock`): the lines its waits and
# limit checks log, and the rate limiter's (timing)
RUN_TIMING = re.compile(r"^(\w+ \| (Waiting for the end of current pass: |End of current pass$|Limit potentially "
                        r"reached |queue is empty$|requests: OK \+ in flight = |Policy is running \(started )"
                        r"|adaptive_check_delay_us \||(enqueue_thr|sched_push|rate_limit) \|)")
RUN_TIME = re.compile(r"(time=|aborted after )[^;]*;")
RUN_RATE = re.compile(r"\([^()]*/sec\)")
NUMBER = re.compile(r"\b\d{10}\b")
CHILD = re.compile(r"Child \d+ terminated")
# an alert summary's head (stage 6d): its date and the program's pid
ALERT_DATE = re.compile(r"Date: \d{4}/\d\d/\d\d \d\d:\d\d:\d\d")
ALERT_PID = re.compile(r"\(pid \d+\)")
# the seconds the case's steps on the running clock started at, on the
# faked clock and on the real one: C loads its modules with RTLD_DEEPBIND,
# so their own calls to time() (the checker's and alerter's times) bypass
# the shim and read the real clock (stage 6d)
RUN_STARTS: list[int] = []
# the durations the case's configuration names (`last_access > 1h`): a run
# on the running clock compares with "now" minus each, whose second
# depends on when each side computed it
RUN_AGES: list[int] = []
CFG_DURATION = re.compile(r"\b(\d+)\s*([smhdw])\b")
UNIT = {"s": 1, "m": 60, "h": 3600, "d": 86400, "w": 604800}


def case_ages(case: dict) -> list[int]:
    """the durations in the case's configuration edits, in seconds"""
    text = " ".join(str(r) for pair in case.get("replace", []) for r in pair)
    return sorted({int(n) * UNIT[u] for n, u in CFG_DURATION.findall(text)})


def run_times(line: str) -> str:
    """times written by a step on the running clock (this one's or an
    earlier one's, still in the database), and those times less one of
    the configuration's durations"""
    def norm(m):
        v = int(m.group(0))
        if any(t <= v <= t + 120 for t in RUN_STARTS):
            return "<now>"
        for a in RUN_AGES:
            if any(t - a <= v <= t - a + 120 for t in RUN_STARTS):
                return f"<now-{a}>"
        return m.group(0)
    return NUMBER.sub(norm, line)


def run_clock_norm(lines: list[str], keep_order: bool = False) -> list[str]:
    """what depends on timing in a step on the running clock"""
    out = []
    for line in lines:
        if RUN_TIMING.match(line):
            continue
        line = RUN_RATE.sub("(<rate>/sec)", RUN_TIME.sub(r"\1<t>;", line))
        line = ALERT_PID.sub("(pid <pid>)", ALERT_DATE.sub("Date: <date>", line))
        out.append(run_times(CHILD.sub("Child <pid> terminated", line)))
    return out if keep_order else sorted(out)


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


GATE_PORT = 3399


class DbGate:
    """A port that refuses connections until opened, then forwards each
    one to MariaDB (db_gate cases)"""

    def __init__(self) -> None:
        self.server = None

    def open(self) -> None:
        import socket
        import threading
        srv = socket.create_server(("127.0.0.1", GATE_PORT), reuse_port=True)
        self.server = srv

        def pipe(a, b):
            try:
                while data := a.recv(65536):
                    b.sendall(data)
            except OSError:
                pass
            finally:
                for s in (a, b):
                    try:
                        s.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass

        def serve():
            while True:
                try:
                    c, _ = srv.accept()
                except OSError:
                    return
                m = socket.create_connection(("mariadb", 3306))
                threading.Thread(target=pipe, args=(c, m), daemon=True).start()
                threading.Thread(target=pipe, args=(m, c), daemon=True).start()

        threading.Thread(target=serve, daemon=True).start()

    def close(self) -> None:
        if self.server is not None:
            self.server.close()
            self.server = None


GATE = DbGate()


def conf_for(side: str, tree: Path | None, replace: list[list[str]], gate: bool = False) -> Path:
    """difftest.conf, on this side's database (and tree), with the case's
    replacements (and through the database gate)"""
    text = (HERE / "difftest.conf").read_text()
    if gate:
        text = text.replace("server = mariadb;", f"server = 127.0.0.1;\n        port = {GATE_PORT};")
    for old, new in replace:
        if old not in text:
            raise SystemExit(f"replace: {old!r} is not in difftest.conf")
        text = text.replace(old, new.replace("{logs}", str(logs_dir(side))))
    text = text.replace("db = robinhood_difftest;", f"db = {DBS[side]};")
    if tree is not None:
        text = text.replace("fs_path = /data;", f"fs_path = {tree};\n    check_mounted = no;")
    ENV.mkdir(parents=True, exist_ok=True)
    path = ENV / f"{side}{'-gated' if gate else ''}.conf"
    path.write_text(text)
    return path


def write_stripes(side: str, where: dict) -> None:
    """Lustre: the layouts each side's c/fakelustre.so gives (`fix_stripes`:
    the reference's, an input on which C is right)"""
    text = where.get("stripes", "")
    if side == "ref" and where.get("fix_stripes") is not None:
        text = where["fix_stripes"]
    (ENV / f"stripes-{side}").write_text(text)


def fresh_db(ref: str, side: str, conf: Path) -> None:
    db = DBS[side]
    mysql("-e", f"DROP DATABASE IF EXISTS {db}; CREATE DATABASE {db}; "
                f"GRANT ALL PRIVILEGES ON {db}.* TO 'robinhood'@'%';")
    # the schema, created by the reference list manager (as setup_lustre.sh)
    subprocess.run([DBTEST, str(conf), "@lmgrcreate"], cwd="/tmp", capture_output=True,
                   env=dict(os.environ, LD_LIBRARY_PATH=f"{ref}/src/modules/.libs", **LUSTRE_ENV.get(side, {})),
                   check=True)


def dump(side: str) -> list[str]:
    db = DBS[side]
    out = []
    for t in mysql("-e", "SHOW TABLES", db=db).split():
        out.append(f"== {t}")
        out += sorted(mysql("-e", f"SELECT * FROM {t}", db=db).splitlines())
    # (the changelog variables end with when the step was done: the real
    # clock's gettimeofday)
    # (and each side's own directory: a backup backend there)
    text = CL_VARS.sub(r"\1:<time>", MS_VARS.sub(r"\1\t<ms>", "\n".join(out)))
    return text.replace(str(logs_dir(side)), "<logs>").splitlines()


def mask_ctimes(side: str, lines: list[str]) -> list[str]:
    """ENTRIES.last_mdchange (the ctime) as "<ctime>": in a `reset_tree`
    step, putting the tree back for the candidate changes the ctimes (the
    column's place from the table's columns: the dump has no header)"""
    cols = [l.split("\t")[0] for l in mysql("-e", "SHOW COLUMNS FROM ENTRIES", db=DBS[side]).splitlines()]
    if "last_mdchange" not in cols:
        return lines
    col, n = cols.index("last_mdchange"), len(cols)
    out, section = [], None
    for line in lines:
        if line.startswith("== "):
            section = line[3:]
        elif section == "ENTRIES":
            f = line.split("\t")
            if len(f) == n:
                f[col] = "<ctime>"
                line = "\t".join(f)
        out.append(line)
    return out


def normalize_log(text: str) -> list[str]:
    text = LOG_PREFIX.sub("", text)
    text = TMP_TABLE.sub("TMP_TABLE_<pid>", text)
    for side, db in DBS.items():
        text = text.replace(db, "<db>").replace(str(ENV / f"{side}-gated.conf"), "<conf>") \
            .replace(str(ENV / f"{side}.conf"), "<conf>").replace(str(logs_dir(side)), "<logs>")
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
        # (a descriptor's number: what the process has open)
        line = PARENT_FD.sub("<parent_fd=<n>>", line)
        lines.append(line)
    return sorted(lines)


FAKE_SEQ = 0x200000400


def tree_fids(tree: Path) -> dict[str, str]:
    """path below the tree ("" for the root) -> its FID, as
    c/fakelustre.c gives it"""
    fids = {"": f"[0x{FAKE_SEQ:x}:0x{os.lstat(tree).st_ino:x}:0x0]"}
    for root, dirs, files in os.walk(tree):
        for n in dirs + files:
            path = os.path.join(root, n)
            fids[os.path.relpath(path, tree)] = f"[0x{FAKE_SEQ:x}:0x{os.lstat(path).st_ino:x}:0x0]"
    return fids


def resolve_changelog(text: str, before: dict[str, str], after: dict[str, str]) -> str:
    def fid(m: re.Match) -> str:
        key = m.group(1)
        table, key = (after, key[1:]) if key.startswith("+") else (before, key)
        if key not in table:
            raise SystemExit(f"changelog: no FID for {{{m.group(1)}}}")
        return table[key]
    lines = [re.sub(r"\{([^{}]*)\}", fid, line.strip()) for line in text.strip().splitlines() if line.strip()]
    return "".join(line + "\n" for line in lines)


def write_changelog(text: str, before: dict[str, str], after: dict[str, str]) -> None:
    (ENV / "changelog").write_text(resolve_changelog(text, before, after))


def clears(side: str) -> list[str]:
    """the last clear of each MDT, and the refused ones (the thread that
    cleared and the batching of clears are timing)"""
    path = ENV / f"clears-{side}"
    if not path.exists():
        return []
    last, refused = {}, []
    for line in path.read_text().splitlines():
        mdt, reader, endrec, _thread, rc = line.split()
        if rc != "0":
            refused.append(f"refused: {mdt} {reader} {endrec} rc={rc}")
        else:
            last[mdt] = max(last.get(mdt, 0), int(endrec))
    return [f"last clear: {m} {r}" for m, r in sorted(last.items())] + sorted(set(refused))


def case_subst(case: dict, text: str) -> str:
    """the case's `log_replace` substitutions"""
    for pat, repl in case.get("log_replace", []):
        text = re.sub(pat, repl, text, flags=re.M)
    return text


# own_trees (stage 6f): each side's inode -> path below its tree, as last
# seen; the filesystem key of a POSIX database's ids
IDMAP: dict[str, dict[int, str]] = {}
FSKEY: dict[str, str] = {}
FID_RE = re.compile(r"0x200000400:0x([0-9a-f]+):0x0")
SHA1_RE = re.compile(r"\b[0-9a-f]{40}\b")


def see_tree(side: str, tree: Path) -> None:
    """the side's tree's entries, by inode (.lustre left out; a hard link:
    its first name)"""
    if not tree.exists():
        # (a run removed it: the root is never acted on by the Rust engine)
        return
    seen: dict[int, str] = {os.lstat(tree).st_ino: "."}
    for root, dirs, files in os.walk(tree):
        if root == str(tree):
            dirs[:] = [d for d in dirs if d != ".lustre"]
        for n in sorted(dirs + files):
            path = os.path.join(root, n)
            ino = os.lstat(path).st_ino
            rel = os.path.relpath(path, tree)
            if ino not in seen or rel < seen[ino]:
                seen[ino] = rel
    IDMAP.setdefault(side, {}).update(seen)


def own_ids(side: str, text: str, trees: dict[str, Path], case_tree: Path) -> str:
    """an own_trees side's text: ids as paths, its tree as the case's"""
    m = IDMAP.get(side, {})
    name = lambda ino: f"<id:{m[ino]}>" if ino in m else None
    text = FID_RE.sub(lambda x: name(int(x.group(1), 16)) or x.group(0), text)
    if side not in FSKEY:
        ids = mysql("-e", "SELECT id FROM ENTRIES LIMIT 1", db=DBS[side]).split()
        if ids and ":" in ids[0] and not ids[0].startswith("0x"):
            FSKEY[side] = ids[0].split(":")[0]
    if side in FSKEY:
        k = re.escape(FSKEY[side])
        text = re.sub(rf"\b{k}:([0-9A-F]+)\b", lambda x: name(int(x.group(1), 16)) or x.group(0), text)
        text = re.sub(rf"\b{k}/(\d+)\b", lambda x: name(int(x.group(1))) or x.group(0), text)
    return text.replace(str(trees[side]), str(case_tree))


def tree_state(tree: Path) -> dict[str, tuple[int, int, int]]:
    """path below the tree -> (mode, atime, mtime) in ns, for reset_tree"""
    out = {}
    for root, dirs, files in os.walk(tree):
        for n in dirs + files:
            path = os.path.join(root, n)
            st = os.lstat(path)
            out[os.path.relpath(path, tree)] = (st.st_mode, st.st_atime_ns, st.st_mtime_ns)
    return out


def reset_tree(tree: Path, state: dict[str, tuple[int, int, int]]) -> None:
    """the tree as `state` recorded it, for the candidate: what the
    reference's actions created is removed, the modes and times they changed
    are put back (the entries keep their inodes, the entry ids of a POSIX
    database). Deleted entries cannot be brought back this way."""
    import stat
    now = tree_state(tree)
    for rel in sorted(set(now) - set(state), key=len, reverse=True):
        path = tree / rel
        if path.is_dir() and not path.is_symlink():
            shutil.rmtree(path)
        else:
            path.unlink()
    for rel, (mode, atime, mtime) in sorted(state.items(), key=lambda x: len(x[0]), reverse=True):
        path = tree / rel
        if not stat.S_ISLNK(mode):
            os.chmod(path, stat.S_IMODE(mode))
        os.utime(path, ns=(atime, mtime), follow_symlinks=False)


# own_trees: one time for both sides' trees (set for the case)
FREEZE: list[int] = []


def freeze_atimes(tree: Path) -> None:
    import time
    ahead = FREEZE[0] if FREEZE else int(time.time()) + 86400
    subprocess.run(["find", ".", "(", "-type", "d", "-o", "-type", "l", ")", "-execdir", "touch", "-h", "-a", "-d",
                    f"@{ahead}", "{}", "+"], cwd=tree, check=True)


def run(cmd: list[str], conf: Path, args: list[str], ref: str, now: int, side: str,
        actions: list[dict] | None = None, running: bool = False, tripwire: Path | None = None,
        argv0: str | None = None) -> tuple[int, str, str]:
    """Run an engine. With `actions` (signals, `open_db`, `clock`, `shell`,
    each after its delay and its `when`), on the real clock: each is done
    after its delay, counted from the previous one (the daemons poll for
    signals every second of time(), which the fixed clock stops). With
    `reload` edits, the configuration file is changed just before that
    action (for SIGHUP), and restored once the engine ends. `open_db` opens
    the database gate; it is closed again when the engine ends. With
    `when`, the action waits for a log line that matches it, on stderr or
    in a file of {logs} (or for the engine to end, or 10 seconds). `clock`
    moves this side's time() forward (c/sqllog.c reads the offset from
    $LL_TIME_OFFSET_FILE)."""
    # (a case's `env` may name this side's {logs} directory)
    env = dict(os.environ, LD_PRELOAD=SQL_SHIM, LD_LIBRARY_PATH=f"{ref}/src/modules/.libs",
               **{k: v.replace("{logs}", str(logs_dir(side))) for k, v in CASE_ENV.items()})
    if LUSTRE_ENV:
        env.update(LUSTRE_ENV[side], LD_PRELOAD=f"{SQL_SHIM} {FAKE_LUSTRE}")
    env.pop("LL_SQL_LOG", None)
    env.pop("LL_TIME_OFFSET_FILE", None)
    args = [x.replace("{logs}", str(logs_dir(side))) for x in args]
    env.pop("LL_TRIPWIRE", None)
    if tripwire is not None:
        env["LL_TRIPWIRE"] = str(tripwire)
    if not actions:
        env["LL_FAKE_TIME"] = f"{now}+" if running else str(now)
        full = cmd + args + ["-f", str(conf)]
        p = subprocess.run(([argv0] + full[1:]) if argv0 else full, executable=full[0], capture_output=True,
                           text=True, errors="replace", env=env, timeout=600, cwd="/tmp")
        return p.returncode, p.stdout, p.stderr
    import threading
    import time
    env.pop("LL_FAKE_TIME", None)
    clock_file(side).write_text("0\n")
    env["LL_TIME_OFFSET_FILE"] = str(clock_file(side))
    original = conf.read_text()
    full = cmd + args + ["-f", str(conf)]
    p = subprocess.Popen(([argv0] + full[1:]) if argv0 else full, executable=full[0], stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, text=True,
                         errors="replace", env=env, cwd="/tmp")
    # stdout and stderr read as they come, so `when` can watch the log
    bufs: dict[str, list[str]] = {"out": [], "err": []}
    readers = [threading.Thread(target=lambda f=f, b=b: b.extend(iter(f.readline, "")), daemon=True)
               for f, b in ((p.stdout, bufs["out"]), (p.stderr, bufs["err"]))]
    for t in readers:
        t.start()

    def logged() -> str:
        files = [f.read_text(errors="replace") for f in sorted(logs_dir(side).glob("*")) if f.is_file()]
        return "".join(bufs["err"]) + "".join(files)

    try:
        text = original
        for x in actions:
            time.sleep(x.get("after", 0.0 if "when" in x else 1.0))
            if x.get("when") is not None:
                pat, limit = re.compile(x["when"]), time.monotonic() + 10
                while not pat.search(logged()) and p.poll() is None and time.monotonic() < limit:
                    time.sleep(0.05)
            # `pause`: a wait after the `when` (for a change that logs nothing)
            time.sleep(x.get("pause", 0))
            edits = x.get("reload") or []
            for old, new in edits:
                old = old.replace("{logs}", str(logs_dir(side)))
                if old not in text:
                    p.kill()
                    raise SystemExit(f"reload: {old!r} is not in the configuration")
                text = text.replace(old, new.replace("{logs}", str(logs_dir(side))))
            if edits:
                conf.write_text(text)
            if "signal" in x:
                p.send_signal(getattr(signal_mod, "SIG" + x["signal"]))
            elif x.get("open_db"):
                GATE.open()
            elif "clock" in x:
                clock_file(side).write_text(f"{int(x['clock'])}\n")
            elif "shell" in x:
                subprocess.run(["bash", "-ec", x["shell"]], cwd=logs_dir(side), check=True)
            elif "changelog_text" in x:
                with open(ENV / "changelog", "a") as f:
                    f.write(x["changelog_text"])
        try:
            p.wait(timeout=600)
        except subprocess.TimeoutExpired:
            # (a run that does not end fails the step, not the test run)
            p.kill()
            p.wait()
        for t in readers:
            t.join()
    finally:
        GATE.close()
        conf.write_text(original)
    return p.returncode, "".join(bufs["out"]), "".join(bufs["err"])


def listing(root: Path, skip_lustre: bool = False) -> list[str]:
    """the entries below `root`, for `copies` and `tree_files`: path,
    type, mode, owner, size, mtime and the contents' SHA-1 (`skip_lustre`:
    without <root>/.lustre)"""
    import hashlib
    import stat
    out = []
    if not root.exists():
        return ["(missing)"]
    for dirpath, dirs, files in os.walk(root):
        if skip_lustre and dirpath == str(root):
            dirs[:] = [d for d in dirs if d != ".lustre"]
        for n in sorted(dirs + files):
            path = os.path.join(dirpath, n)
            st = os.lstat(path)
            kind = "dir" if stat.S_ISDIR(st.st_mode) else "link" if stat.S_ISLNK(st.st_mode) else "file"
            digest = ""
            if kind == "file":
                # (without touching its access time: a policy run that
                # follows checks it)
                fd = os.open(path, os.O_RDONLY | os.O_NOATIME)
                with os.fdopen(fd, "rb") as f:
                    digest = hashlib.sha1(f.read()).hexdigest()
            elif kind == "link":
                digest = os.readlink(path)
            size = st.st_size if kind != "dir" else "-"
            out.append(f"{os.path.relpath(path, root)} {kind} {stat.S_IMODE(st.st_mode):04o} {st.st_uid}:{st.st_gid} "
                       f"{size} {int(st.st_mtime) if kind != 'dir' else '-'} {digest}")
    return sorted(out)


def files_text(files: dict[str, str | None], norm) -> list[str]:
    """A step's log files, for comparison: each one's name, then its lines"""
    out = []
    for n, text in files.items():
        out.append(f"== {n}" + (" (missing)" if text is None else ""))
        out += norm(text or "")
    return out


def sort_sections(lines: list[str]) -> list[str]:
    """the lines under each "== <name>" header, sorted"""
    out, body = [], []
    for line in lines:
        if line.startswith("== "):
            out += sorted(body) + [line]
            body = []
        else:
            body.append(line)
    return out + sorted(body)


def query(side: str, sql: str) -> list[str]:
    return sorted(mysql("-e", sql, db=DBS[side]).splitlines())


def var(side: str, name: str) -> str:
    return mysql("-e", f"SELECT value FROM VARS WHERE varname='{name}'", db=DBS[side]).strip()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ref", required=True)
    ap.add_argument("--cand", required=True)
    ap.add_argument("--only")
    ap.add_argument("--lustre", action="store_true")
    ap.add_argument("--dbtest")
    ap.add_argument("files", nargs="+")
    a = ap.parse_args()
    global DBTEST
    if a.dbtest:
        DBTEST = a.dbtest
    ref_cmd = [f"{a.ref}/src/robinhood/lamplighter"]
    cand_cmd = ref_cmd if a.cand == "ref" else a.cand.split()
    failed, total = [], 0
    for f in a.files:
        doc = tomllib.loads(Path(f).read_text())
        fix_all = doc.get("fix_all", {})
        for case in doc["case"]:
            if a.only and a.only not in case["name"]:
                continue
            if fix_all:
                # (a C bug all the file's cases show)
                case["fixed"] = case["fixed"] + " And: " + fix_all["fixed"] if case.get("fixed") else fix_all["fixed"]
                case["log_replace"] = case.get("log_replace", []) + fix_all.get("log_replace", [])
                for st in case["step"]:
                    fr = st.setdefault("fix_ref", {})
                    for k, subs in fix_all.get("fix_ref", {}).items():
                        fr[k] = fr.get(k, []) + subs
            CASE_ENV.clear()
            RUN_STARTS.clear()
            RUN_AGES[:] = case_ages(case)
            IDMAP.clear()
            FSKEY.clear()
            FREEZE.clear()
            own = bool(case.get("own_trees"))
            if own:
                # the two trees are built one after the other: their ctimes
                # (the entries' last_mdchange and creation times), on the
                # real clock, are normalized as a run's times are
                RUN_STARTS.append(int(time.time()))
                FREEZE.append(RUN_STARTS[-1] + 86400)
            CASE_ENV.update({k: str(v) for k, v in case.get("env", {}).items()})
            tree = None
            # each side's tree: the case's, or its own (own_trees)
            trees: dict[str, Path] = {}
            if own and "tree" not in case:
                raise SystemExit(f"{case['name']}: `own_trees` needs a `tree`")
            if "tree" in case:
                tree = TREES / case["tree"]
                trees = {side: TREES / f"{case['tree']}-{side}" for side in DBS} if own else {s: tree for s in DBS}
                for t in set(trees.values()):
                    shutil.rmtree(t, ignore_errors=True)
                    t.mkdir(parents=True)
                    subprocess.run(["bash", "-ec", case.get("prepare", "")], cwd=t, check=True)
                    freeze_atimes(t)
                if own:
                    for side in DBS:
                        see_tree(side, trees[side])

            def ids(side: str, text: str) -> str:
                # (own_trees: the case's `log_replace` applies to every part)
                return case_subst(case, own_ids(side, text, trees, tree)) if own else text

            def hsmreq_err(side: str) -> Path:
                return ENV / (f"hsmreq_err-{side}" if own else "hsmreq_err")
            for side in DBS:
                shutil.rmtree(logs_dir(side), ignore_errors=True)
                logs_dir(side).mkdir(parents=True)
                for d in case.get("logs_dirs", []):
                    (logs_dir(side) / d).mkdir(parents=True)
            # a C bug the Rust code fixes, shown by a configuration on which C
            # is right: `fix_replace` edits the reference's only
            if case.get("fix_replace") and not case.get("fixed"):
                raise SystemExit(f"{case['name']}: `fix_replace` needs `fixed` (the C bug it corrects)")

            def edits(side):
                return case.get("replace", []) + (case.get("fix_replace", []) if side == "ref" else [])

            if a.lustre:
                if tree is None:
                    raise SystemExit(f"{case['name']}: a Lustre case needs a `tree`")
                ENV.mkdir(parents=True, exist_ok=True)
                if case.get("fix_stripes") is not None and not case.get("fixed"):
                    raise SystemExit(f"{case['name']}: `fix_stripes` needs `fixed` (the C bug it corrects)")
                if own and case.get("hsmreq_err"):
                    raise SystemExit(f"{case['name']}: with `own_trees`, a step's run writes $HSMREQ_ERR (FIDs differ)")
                for side in DBS:
                    write_stripes(side, case)
                    hsmreq_err(side).write_text(case.get("hsmreq_err", ""))
                    LUSTRE_ENV[side] = {"LL_FAKE_LUSTRE": f"{trees[side]}:lustre",
                                        "LL_FAKE_STRIPES": str(ENV / f"stripes-{side}"),
                                        "LL_FAKE_PROJIDS": str(ENV / "projids"),
                                        "LL_FAKE_HSM": str(ENV / "hsm"),
                                        "LL_FAKE_HSMREQ": str(logs_dir(side) / "hsmreq"),
                                        "LL_FAKE_HSMREQ_ERR": str(hsmreq_err(side))}
                (ENV / "projids").write_text(case.get("projids", ""))
                (ENV / "hsm").write_text(case.get("hsm", ""))

                def edits(side, plain=edits):
                    return [["fs_type = tmpfs;", "fs_type = lustre;"]] + plain(side)
            confs = {side: conf_for(side, trees.get(side), edits(side)) for side in DBS}
            for side in DBS:
                fresh_db(a.ref, side, confs[side])
            gated = {side: conf_for(side, trees.get(side), edits(side), gate=True) for side in DBS}
            for k, step in enumerate(case["step"]):
                total += 1
                name = f"{case['name']} [step {k + 1}]"
                before = tree_fids(tree) if a.lustre and (step.get("changelog") or any(
                    "changelog" in x for x in step.get("then", []))) else {}
                if own and (step.get("changelog") or step.get("then") or step.get("reset_tree")):
                    raise SystemExit(f"{name}: `own_trees` steps take no changelog, signals or reset_tree")
                if step.get("run"):
                    for side, t in (trees.items() if own else [("ref", tree)]):
                        subprocess.run(["bash", "-ec", step["run"]], cwd=t, check=True,
                                       env=dict(os.environ, SIDE=side, HSMREQ_ERR=str(hsmreq_err(side))))
                        freeze_atimes(t)
                if own:
                    for side in DBS:
                        see_tree(side, trees[side])
                for q in step.get("sql", []):
                    for side in DBS:
                        mysql("-e", q, db=DBS[side])
                if a.lustre:
                    for side in DBS:
                        for k2 in ("LL_FAKE_CHANGELOG", "LL_FAKE_CLEARLOG"):
                            LUSTRE_ENV[side].pop(k2, None)
                        (ENV / f"clears-{side}").unlink(missing_ok=True)
                    if step.get("changelog") or any("changelog" in x for x in step.get("then", [])):
                        after = tree_fids(tree)
                        base = resolve_changelog(step.get("changelog", ""), before, after)
                        (ENV / "changelog").write_text(base)
                        for x in step.get("then", []):
                            if "changelog" in x:
                                x["changelog_text"] = resolve_changelog(x["changelog"], before, after)
                        for side in DBS:
                            LUSTRE_ENV[side]["LL_FAKE_CHANGELOG"] = str(ENV / "changelog")
                            LUSTRE_ENV[side]["LL_FAKE_CLEARLOG"] = str(ENV / f"clears-{side}")
                if "projids" in step:
                    (ENV / "projids").write_text(step["projids"])
                if "hsm" in step:
                    (ENV / "hsm").write_text(step["hsm"])
                if "stripes" in step:
                    # (Lustre: the layouts from this step on)
                    for side in DBS:
                        write_stripes(side, step)
                now = FAKE_TIME + 1000 * k
                # the signals, in order: the step's own (`signal`, `after`,
                # `reload`), then those of `then` (a list of the same keys)
                sends = [{k: step[k] for k in ("signal", "after", "reload", "when", "pause") if k in step}] \
                    if "signal" in step else []
                sends += step.get("then", [])
                sig = sends or None
                cf = gated if any(x.get("open_db") for x in sends) else confs
                # `fix_args`, with `fixed`: the reference's arguments, on which
                # C is right (the correct result)
                if step.get("fix_args") and not (step.get("fixed") or case.get("fixed")):
                    raise SystemExit(f"{name}: `fix_args` needs `fixed` (the C bug it corrects)")
                running = bool(step.get("run_clock"))
                if running:
                    RUN_STARTS.extend([now, int(time.time())])
                if running and sig is not None:
                    raise SystemExit(f"{name}: `run_clock` is for steps without signals (those run on the real clock)")
                trip = {s: trees.get(s) for s in DBS} if running and step.get("tripwire", True) else {s: None for s in DBS}
                state = tree_state(tree) if step.get("reset_tree") else None
                # ("{tree}" in an argument: the side's tree; "{logs}": its
                # logs directory)
                targs = lambda side, args: [x.replace("{tree}", str(trees.get(side, tree)))
                                            .replace("{logs}", str(logs_dir(side))) for x in args]
                # (a `shell` action may change the HSM states while the
                # reference runs: the candidate starts from the step's)
                hsm_states = (ENV / "hsm").read_text() if a.lustre else None
                # `program`: another of the engine's programs (lamplighter-diff),
                # each side's own, run under its name
                prog = step.get("program")
                s_ref = [f"{a.ref}/src/robinhood/{prog}"] if prog else ref_cmd
                s_cand = ([f"{a.ref}/src/robinhood/{prog}"] if a.cand == "ref" else
                          [str(Path(cand_cmd[0]).parent / prog)]) if prog else cand_cmd
                r = run(s_ref, cf["ref"], targs("ref", step.get("fix_args", step["args"])), a.ref, now, "ref", sig,
                        running, trip["ref"], argv0=prog)
                if a.lustre and any("changelog_text" in x for x in sends):
                    # (the candidate starts from the step's records alone)
                    (ENV / "changelog").write_text(base)
                # (the case's `log_replace` applies to the log files too)
                rfiles = {n: case_subst(case, (logs_dir("ref") / n).read_text(errors="replace"))
                          if (logs_dir("ref") / n).exists() else None for n in step.get("logfiles", [])}
                rtree = listing(trees["ref"], own) if step.get("tree_files") else []
                if state is not None:
                    reset_tree(tree, state)
                if hsm_states is not None:
                    (ENV / "hsm").write_text(hsm_states)
                c = run(s_cand, cf["cand"], targs("cand", step["args"]), a.ref, now, "cand", sig, running,
                        trip["cand"], argv0=prog)
                cfiles = {n: case_subst(case, (logs_dir("cand") / n).read_text(errors="replace"))
                          if (logs_dir("cand") / n).exists() else None for n in step.get("logfiles", [])}
                ctree = listing(trees["cand"], own) if step.get("tree_files") else []
                if own:
                    rtree = sorted(ids("ref", "\n".join(rtree)).splitlines()) if rtree else []
                    ctree = sorted(ids("cand", "\n".join(ctree)).splitlines()) if ctree else []
                    # (the entries the run made, the paths it moved them to)
                    for side in DBS:
                        see_tree(side, trees[side])
                    r = (r[0], ids("ref", r[1]), ids("ref", r[2]))
                    c = (c[0], ids("cand", c[1]), ids("cand", c[2]))
                    rfiles = {n: None if v is None else ids("ref", v) for n, v in rfiles.items()}
                    cfiles = {n: None if v is None else ids("cand", v) for n, v in cfiles.items()}
                # what each side's actions wrote: its {logs}/<dir>s, and the
                # tree as its step left it
                copies = ([l for d in step.get("copies", []) for l in [f"== {d}"] + listing(logs_dir("ref") / d)]
                          + (["== tree"] + rtree if step.get("tree_files") else []),
                          [l for d in step.get("copies", []) for l in [f"== {d}"] + listing(logs_dir("cand") / d)]
                          + (["== tree"] + ctree if step.get("tree_files") else []))
                if own:
                    # (a backend's copies are named with their entries' FIDs)
                    copies = tuple(sort_sections(ids(side, "\n".join(c_)).splitlines())
                                   for side, c_ in zip(("ref", "cand"), copies))
                def db(side: str) -> list[str]:
                    if not own:
                        return dump(side)
                    # (rows sorted again: their ids are paths now)
                    out, rows = [], []
                    for line in ids(side, "\n".join(dump(side))).splitlines():
                        if line.startswith("== "):
                            out += sorted(rows) + [line]
                            rows = []
                        else:
                            rows.append(SHA1_RE.sub("<sha1>", line))
                    return out + sorted(rows)

                if sig is None:
                    parts = [("exit code", [str(r[0])], [str(c[0])]),
                             ("stdout", normalize_log(r[1]), normalize_log(c[1])),
                             ("log", normalize_log(case_subst(case, r[2])), normalize_log(case_subst(case, c[2]))),
                             ("clears", clears("ref"), clears("cand")),
                             ("log files", files_text(rfiles, normalize_log), files_text(cfiles, normalize_log)),
                             ("copies", copies[0], copies[1]),
                             ("database", *((mask_ctimes("ref", dump("ref")), mask_ctimes("cand", dump("cand"))) if state is not None
                                            else (db("ref"), db("cand"))))]
                    if running:
                        parts = [(what, run_clock_norm(x, what in ("log files", "database", "copies")),
                                  run_clock_norm(y, what in ("log files", "database", "copies"))) for what, x, y in parts]
                    elif RUN_STARTS:
                        parts = [(what, [run_times(l) for l in x], [run_times(l) for l in y]) if what == "database"
                                 else (what, x, y) for what, x, y in parts]
                else:
                    # on the real clock, and stopped where the signal finds
                    # them: the exit codes, the log lines `keep` selects,
                    # the variables `vars` names
                    keep = [re.compile(k) for k in step.get("keep", [])]
                    sel = lambda text: sorted(set(l for l in normalize_log(case_subst(case, text))
                                                 if any(k.search(l) for k in keep)))
                    parts = [("exit code", [str(r[0])], [str(c[0])]),
                             ("log", sel(r[2]), sel(c[2])),
                             ("variables", [f"{v}={var('ref', v)}" for v in step.get("vars", [])],
                              [f"{v}={var('cand', v)}" for v in step.get("vars", [])]),
                             ("queries", [l for q in step.get("queries", []) for l in [f"> {q}"] + query("ref", q)],
                              [l for q in step.get("queries", []) for l in [f"> {q}"] + query("cand", q)]),
                             ("log files", files_text(rfiles, sel), files_text(cfiles, sel)),
                             ("clears", clears("ref"), clears("cand"))]
                if os.environ.get("SCANTEST_SHOW"):
                    # the reference's selected lines, or its whole log (to
                    # check what a case provokes)
                    for line in (parts[1][1] + parts[3][1] if sig is not None else parts[2][1]):
                        print(f"        | {line}")
                # a C bug the Rust code fixes (`fixed`): the parts `expect`
                # names are compared with the correct result instead of C's
                expect, fix_ref = step.get("expect", {}), step.get("fix_ref", {})
                if (expect or fix_ref) and not (step.get("fixed") or case.get("fixed")):
                    raise SystemExit(f"{name}: `expect` and `fix_ref` need `fixed` (the C bug they correct)")
                names = {"exit code": "rc", "log": "log", "queries": "queries", "log files": "logfiles", "copies": "copies",
                         "stdout": "stdout", "variables": "vars", "database": "database", "clears": "clears"}

                def corrected(what, x):
                    key = names.get(what)
                    if key in expect:
                        v = expect[key]
                        return [str(e) for e in (v if isinstance(v, list) else [v])]
                    if key in fix_ref:
                        out = []
                        # ([regex, replacement, n]: on the first n lines it
                        # matches only, for lines alike)
                        left = [sub[2] if len(sub) > 2 else -1 for sub in fix_ref[key]]
                        for line in x:
                            orig = line
                            for k, (pat, repl, *_) in enumerate(fix_ref[key]):
                                if left[k] != 0 and re.search(pat, line):
                                    line = re.sub(pat, repl, line)
                                    left[k] -= 1
                            # (a substitution may add lines: "\n" splits
                            # them; a line it empties is dropped)
                            if line == "" and orig != "":
                                continue
                            out.extend(line.split("\n"))
                        # the reference's parts are sorted (but the log files'
                        # sections, which keep their headers in place: both
                        # sides' are sorted below; the database's rows keep
                        # their order)
                        return out if key in ("logfiles", "database") else sorted(out)
                    return x

                parts = [(what, corrected(what, x), y) for what, x, y in parts]
                # (each log file's and table's lines sorted, on both sides: a
                # correction adds lines, and the running clock's substitutions
                # move some)
                parts = [(what, sort_sections(x), sort_sections(y)) if what in ("log files", "database")
                         else (what, x, y) for what, x, y in parts]
                bad = [(what, x, y) for what, x, y in parts if x != y]
                # the reference must do what the step expects (both sides
                # failing alike, on a broken setup, is not a pass)
                # (SIGHUP and SIGUSR1 do not end the program)
                ends = [getattr(signal_mod, "SIG" + x["signal"]) for x in sends
                        if "signal" in x and x["signal"] not in ("HUP", "USR1")]
                want = step.get("rc", 128 + ends[-1] if ends else 0)
                if r[0] != want and "rc" not in expect:
                    bad.append(("reference exit code (expected)", [str(want)], [str(r[0])]))
                if not bad:
                    if sig is None:
                        print(f"  PASS  {name}  ({len(parts[-1][1])} rows)")
                    else:
                        print(f"  PASS  {name}  ({len(parts[1][1])} log lines, {len(parts[2][1])} values, "
                              f"{len(parts[3][1])} query lines)")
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
