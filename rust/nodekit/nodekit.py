#!/usr/bin/env python3.12
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
"""nodekit: the Rust policy engine side by side with the installed C engine,
on a real Lustre test filesystem, run by hand (stage 6h,
doc/RUST-POLICY-RUNS.md). See README.md before running anything.

Phases, each a separate command that says what it will do and waits for
"yes":

  check     read-only: versions, the filesystem, the configuration, the
            database account, the tripwire; writes nothing but its report
  dryrun    the production database copied into two scratch databases
            (production is only read); C and Rust --dry-run on each of the
            site's policies, each on its own copy, under the tripwire (any
            call that would change the filesystem aborts the engine)
  sandbox   real actions, only in <fs>/<sandbox>: two identical trees (C
            acts on one, Rust on the other), generated policies scoped to
            them, a fresh scratch database for each; the tripwire lets
            changes through only strictly below each side's tree
  daemon    both daemons briefly without --once (a scan and a periodic
            purge of the sandbox), then SIGTERM
  cleanup   drops the scratch databases, removes the sandbox

Every phase fails closed: it stops at the first unexpected condition,
writes its report and exits 2. It never retries or improvises.

Usage: nodekit.py [-c nodekit.conf] [--yes] <phase>
"""

from __future__ import annotations

import argparse
import configparser
import datetime
import grp
import hashlib
import os
import pwd
import re
import secrets
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tarfile
import time
from pathlib import Path

KIT = Path(__file__).resolve().parent
RUST = KIT / "bin" / "lamplighter-rust"
SHIM = KIT / "lib" / "sqllog.so"
MARKER = ".nodekit-sandbox"
HSM_SMS = ("lhsm", "backup", "shook")


class Stop(Exception):
    """a phase stops here: the reason goes to the report"""


# --- the report -----------------------------------------------------------------

class Report:
    def __init__(self, work: Path, phase: str, scrub: "Scrubber"):
        stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
        base, n = stamp, 1
        while (work / "reports" / f"{phase}-{stamp}").exists() or (work / "runs" / f"{phase}-{stamp}").exists():
            n += 1
            stamp = f"{base}-{n}"
        self.dir = work / "reports" / f"{phase}-{stamp}"
        self.dir.mkdir(parents=True)
        # the engines' own files (configurations, logs): raw, on the node
        # only; the report gets scrubbed copies
        self.runs = work / "runs" / f"{phase}-{stamp}"
        self.runs.mkdir(parents=True)
        self.phase = phase
        self.scrub = scrub
        self.lines: list[str] = []
        self.results: list[tuple[str, str, str]] = []

    def say(self, msg: str) -> None:
        print(msg, flush=True)
        self.lines.append(msg)

    def result(self, name: str, verdict: str, detail: str = "") -> None:
        self.results.append((name, verdict, detail))
        self.say(f"  {verdict:<6} {name}" + (f": {detail}" if detail else ""))

    def file(self, name: str, text: str) -> None:
        (self.dir / name).write_text(self.scrub(text))

    def close(self, failure: str | None) -> Path:
        out = [f"nodekit {self.phase} report", f"kit: {kit_version()}", ""]
        out += [f"{v:<6} {n}" + (f": {d}" if d else "") for n, v, d in self.results]
        out += ["", "STOPPED: " + failure if failure else "phase complete", "", "== log"] + self.lines
        files = [f for f in sorted(self.runs.rglob("*")) if f.is_file()]
        for f in files:
            self.scrub.learn(f.read_text(errors="replace"))
        for f in sorted(self.dir.glob("*.txt")):
            f.write_text(self.scrub(f.read_text()))
        (self.dir / "summary.txt").write_text(self.scrub("\n".join(out) + "\n"))
        for f in files:
            if f.is_file():
                dst = self.dir / "runs" / f.relative_to(self.runs)
                dst.parent.mkdir(parents=True, exist_ok=True)
                dst.write_text(self.scrub(f.read_text(errors="replace")))
        self.scrub.save_map()
        tgz = self.dir.with_suffix(".tar.gz")
        with tarfile.open(tgz, "w:gz") as t:
            t.add(self.dir, arcname=self.dir.name)
        return tgz


def kit_version() -> str:
    try:
        return (KIT / "VERSION").read_text().strip()
    except OSError:
        return "unknown"


# --- names out of the reports -----------------------------------------------------

class Scrubber:
    """Site names out of a report: the filesystem's path and name, host
    names, the database server and names, user and group names, and the
    components of paths outside the sandbox (hashed with a salt kept on the
    node, in <work>/scrub-map.txt, so the maintainer can map them back)."""

    def __init__(self, work: Path, fs_path: str, sandbox: str):
        salt_file = work / "scrub-salt"
        if not salt_file.exists():
            salt_file.write_text(secrets.token_hex(16))
            salt_file.chmod(0o600)
        self.salt = salt_file.read_text().strip()
        self.map_file = work / "scrub-map.txt"
        self.fs = fs_path.rstrip("/") or "/"
        self.sandbox = sandbox
        self.literal: list[tuple[str, str]] = []
        host = socket.gethostname()
        for h in {host, host.split(".")[0], socket.getfqdn()}:
            if h and h != "localhost":
                self.add(h, "<host>")
        # the Lustre mount: "<nid>[:<nid>]:/<fsname>"
        try:
            for line in Path("/proc/mounts").read_text().splitlines():
                dev, mnt, kind = line.split()[:3]
                if mnt == self.fs and kind == "lustre" and ":/" in dev:
                    nids, fsname = dev.rsplit(":/", 1)
                    self.add(dev, "<mgs>:/<fsname>")
                    self.add(fsname, "<fsname>")
                    for nid in re.split(r"[:,]", nids):
                        self.add(nid, "<nid>")
                        self.add(nid.split("@")[0], "<nid>")
        except OSError:
            pass
        self.words: dict[str, str] = {}
        for p in pwd.getpwall():
            if p.pw_uid >= 1000 and p.pw_uid != 65534 and len(p.pw_name) >= 3:
                self.words[p.pw_name] = f"<user:{self.h(p.pw_name)}>"
        for g in grp.getgrall():
            if g.gr_gid >= 1000 and g.gr_gid != 65534 and len(g.gr_name) >= 3:
                self.words.setdefault(g.gr_name, f"<group:{self.h(g.gr_name)}>")
        self.words_re = re.compile(r"(?<![\w.-])(" + "|".join(map(re.escape, sorted(self.words, key=len,
                                   reverse=True))) + r")(?![\w-])") if self.words else None
        self.path_re = re.compile(re.escape(self.fs) + r"((?:/[^/\s,;:)(\]\['\"<>]+)+)")
        self.seen: dict[str, str] = {}

    MOUNT = re.compile(r"([\w.,:-]+@[\w]+(?:[:,][\w.-]+@[\w]+)*):/([\w-]+)")

    def learn(self, text: str) -> None:
        """the Lustre mount as the engines log it ("fs=<nids>:/<fsname>"),
        in case /proc/mounts did not give it"""
        for m in self.MOUNT.finditer(text):
            self.add(m.group(0), "<mgs>:/<fsname>")
            self.add(m.group(2), "<fsname>")
            for nid in re.split(r"[:,]", m.group(1)):
                self.add(nid, "<nid>")
                self.add(nid.split("@")[0], "<nid>")

    def h(self, s: str) -> str:
        return hashlib.sha256((self.salt + s).encode()).hexdigest()[:8]

    def add(self, text: str, placeholder: str) -> None:
        if text and len(text) >= 3:
            self.literal.append((text, placeholder))

    def path(self, m: re.Match) -> str:
        parts = m.group(1).split("/")[1:]
        if parts and parts[0] == self.sandbox:
            return "<fs>/" + "/".join(parts)
        out = []
        for c in parts:
            k = "p" + self.h(c)
            self.seen[k] = c
            out.append(k)
        return "<fs>/" + "/".join(out)

    def __call__(self, text: str) -> str:
        text = self.path_re.sub(self.path, text)
        text = text.replace(self.fs, "<fs>")
        for lit, ph in sorted(self.literal, key=lambda x: -len(x[0])):
            text = text.replace(lit, ph)
        if self.words_re is not None:
            text = self.words_re.sub(lambda m: self.words[m.group(1)], text)
        return text

    def save_map(self) -> None:
        if self.seen:
            with open(self.map_file, "a") as f:
                for k, v in sorted(self.seen.items()):
                    f.write(f"{k}\t{v}\n")
            self.map_file.chmod(0o600)


# --- the configuration -----------------------------------------------------------

def strip_comments(text: str) -> str:
    """'#' to the end of the line, outside quotes"""
    out = []
    for line in text.splitlines():
        q = None
        for i, c in enumerate(line):
            if q:
                if c == q:
                    q = None
            elif c in "\"'":
                q = c
            elif c == "#":
                line = line[:i]
                break
        out.append(line)
    return "\n".join(out) + "\n"


INCLUDE = re.compile(r'^\s*%include\s+"?([^"\s]+)"?\s*$', re.M)


def flatten(path: Path, depth: int = 0) -> str:
    """the configuration with its %include files inlined (comments out)"""
    if depth > 20:
        raise Stop(f"%include nested too deep at {path}")
    text = strip_comments(path.read_text())

    def inc(m: re.Match) -> str:
        p = os.path.expandvars(m.group(1))
        f = Path(p) if p.startswith("/") else path.parent / p
        if not f.is_file():
            raise Stop(f"included file not found: {p}")
        return flatten(f, depth + 1)
    return INCLUDE.sub(inc, text)


def blocks(text: str, name: str) -> list[tuple[int, int, str]]:
    """the blocks `name { ... }` at any depth: (start of the body, end, body)"""
    out = []
    for m in re.finditer(r"(?<![\w])" + re.escape(name) + r"\s*\{", text):
        i, depth = m.end(), 1
        while i < len(text) and depth:
            if text[i] == "{":
                depth += 1
            elif text[i] == "}":
                depth -= 1
            i += 1
        if depth:
            raise Stop(f"unbalanced braces after '{name}'")
        out.append((m.end(), i - 1, text[m.end():i - 1]))
    return out


def param(body: str, key: str) -> list[str]:
    return [m.group(1).strip().strip('"') for m in re.finditer(r"(?<![\w])" + key + r"\s*=\s*([^;]*);", body)]


class SiteConfig:
    """the production configuration, read only"""

    def __init__(self, path: Path):
        self.path = path
        self.text = flatten(path)
        lm = blocks(self.text, "ListManager")
        if len(lm) != 1:
            raise Stop(f"expected one ListManager block in {path}, found {len(lm)}")
        my = blocks(lm[0][2], "MySQL")
        if len(my) != 1:
            raise Stop(f"expected one MySQL block in ListManager, found {len(my)}")
        body = my[0][2]
        self.my_start = lm[0][0] + my[0][0]
        self.my_end = lm[0][0] + my[0][1]
        dbs = param(body, "db")
        if len(dbs) != 1:
            raise Stop(f"expected one 'db' in ListManager::MySQL, found {len(dbs)}")
        self.db = dbs[0]
        self.server = (param(body, "server") or ["localhost"])[0]
        g = blocks(self.text, "General")
        fsp = param(g[0][2], "fs_path") if g else []
        if len(fsp) != 1:
            raise Stop("expected one General::fs_path")
        self.fs_path = os.path.expandvars(fsp[0])
        self.policies: dict[str, str] = {}
        for m in re.finditer(r"define_policy\s+(\w+)\s*\{", self.text):
            body = blocks(self.text[m.start():], "define_policy " + m.group(1))
            self.policies[m.group(1)] = body[0][2] if body else ""

    def hsm(self, name: str) -> str | None:
        """why a policy is left out: it uses a status manager or actions
        of an HSM (none on the test filesystem)"""
        body = self.policies.get(name, "")
        rules = "".join(b[2] for b in blocks(self.text, f"{name}_rules"))
        params = "".join(b[2] for b in blocks(self.text, f"{name}_parameters"))
        for sm in HSM_SMS:
            if re.search(r"status_manager\s*=\s*" + sm + r"\b", body):
                return f"status manager {sm}"
            if re.search(r"(?<![\w])" + sm + r"\.\w+", body + rules + params):
                return f"{sm} actions"
        return None

    def scratch(self, db: str, logs: Path) -> str:
        """this configuration on a scratch database, logging to `logs`"""
        if db == self.db:
            raise Stop("refusing a scratch configuration on the production database")
        body = self.text[self.my_start:self.my_end]
        new = re.sub(r"(?<![\w])db\s*=\s*[^;]*;", f"db = {db};", body)
        text = self.text[:self.my_start] + new + self.text[self.my_end:]
        log = blocks(text, "Log")
        files = (f"log_file = {logs}/log;\n    report_file = {logs}/report;\n    alert_file = {logs}/alert;\n"
                 f"    changelogs_file = {logs}/changelogs;\n")
        if log:
            s, e, b = log[0]
            b = re.sub(r"(?<![\w])(log_file|report_file|alert_file|changelogs_file|syslog_facility)\s*=\s*[^;]*;",
                       "", b)
            text = text[:s] + "\n    " + files + b + text[e:]
        else:
            text += "\nLog {\n    " + files + "}\n"
        # what the engines will read: one database, the scratch one
        lm = blocks(text, "ListManager")
        got = param(blocks(lm[0][2], "MySQL")[0][2], "db") if len(lm) == 1 else []
        if got != [db]:
            raise Stop(f"the scratch configuration names databases {got}, expected [{db}]")
        return text


# --- the kit -----------------------------------------------------------------------

class Kit:
    def __init__(self, conf: Path, yes: bool):
        cp = configparser.ConfigParser()
        if not cp.read(conf):
            raise SystemExit(f"cannot read {conf} (copy nodekit.conf.example)")
        s = cp["nodekit"]
        self.conf_path = conf
        self.site_conf = Path(s["config"])
        self.c_engine = s.get("c_engine", "/usr/sbin/lamplighter")
        # the C engine's module directory, when it is not the installed
        # one's (1.4.0 and later have no C engine: the 1.3.4 package's
        # files, unpacked; README.md)
        self.c_libdir = s.get("c_libdir", "")
        self.mysql_defaults = s["mysql_defaults"]
        self.prefix = s.get("scratch_prefix", "lamplighter_nodekit")
        self.work = Path(s.get("work_dir", "/var/tmp/lamplighter-nodekit"))
        self.sandbox_name = s.get("sandbox_name", "lamplighter-rusttest")
        self.only = [p.strip() for p in s.get("policies", "").split(",") if p.strip()]
        self.timeout = s.getint("timeout", 3600)
        self.daemon_seconds = s.getint("daemon_seconds", 60)
        self.yes = yes
        if not re.fullmatch(r"[a-z][a-z0-9_]{2,40}", self.prefix):
            raise SystemExit("scratch_prefix: lower-case letters, digits and _ only")
        if not re.fullmatch(r"[\w.-]+", self.sandbox_name):
            raise SystemExit("sandbox_name: a single directory name")
        self.work.mkdir(parents=True, exist_ok=True)
        self.work.chmod(0o700)
        self.meta = f"{self.prefix}_meta"

    # -- helpers
    def confirm(self, rep: Report, plan: list[str]) -> None:
        rep.say("This phase will:")
        for p in plan:
            rep.say(f"  - {p}")
        if self.yes:
            rep.say("(--yes given)")
            return
        if input("Type 'yes' to go on: ").strip() != "yes":
            raise Stop("not confirmed")

    def mysql(self, sql: str, db: str | None = None, check: bool = True) -> str:
        cmd = ["mysql", f"--defaults-file={self.mysql_defaults}", "-N", "-B", "-e", sql] + ([db] if db else [])
        p = subprocess.run(cmd, capture_output=True, text=True, errors="replace")
        if check and p.returncode:
            raise Stop(f"mysql: {p.stderr.strip()}")
        return p.stdout

    def scratch_db(self, role: str) -> str:
        return f"{self.prefix}_{role}"

    def own_dbs(self) -> set[str]:
        if not self.mysql(f"SHOW DATABASES LIKE '{self.meta}'").strip():
            return set()
        return set(self.mysql("SELECT name FROM made", db=self.meta).split())

    def fresh_db(self, name: str, prod: str) -> None:
        """a scratch database: never production, never one the kit did not
        make"""
        if name == prod or not name.startswith(self.prefix + "_") or name == self.meta:
            raise Stop(f"refusing to write database {name}")
        exists = bool(self.mysql(f"SHOW DATABASES LIKE '{name}'").strip())
        if exists and name not in self.own_dbs():
            raise Stop(f"database {name} exists and was not made by the kit: remove it or change scratch_prefix")
        self.mysql(f"CREATE DATABASE IF NOT EXISTS {self.meta}; "
                   f"CREATE TABLE IF NOT EXISTS {self.meta}.made (name VARCHAR(64) PRIMARY KEY); "
                   f"INSERT IGNORE INTO {self.meta}.made VALUES ('{name}');")
        self.mysql(f"DROP DATABASE IF EXISTS {name}; CREATE DATABASE {name};")

    def copy_db(self, src: str, dst: str, schema_only: bool = False) -> None:
        if dst == src:
            raise Stop("refusing to copy a database onto itself")
        dump = subprocess.Popen(["mysqldump", f"--defaults-file={self.mysql_defaults}", "--single-transaction",
                                 "--skip-lock-tables", "--routines"] + (["--no-data"] if schema_only else []) + [src],
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        load = subprocess.run(["mysql", f"--defaults-file={self.mysql_defaults}", dst], stdin=dump.stdout,
                              capture_output=True, text=True)
        dump.stdout.close()
        err = dump.stderr.read().decode(errors="replace")
        if dump.wait() or load.returncode:
            raise Stop(f"copying {src} to {dst}: {err.strip()} {load.stderr.strip()}")

    def env(self, fs: str, allow: str | None, clock: int) -> dict[str, str]:
        e = dict(os.environ)
        e["LD_PRELOAD"] = (str(SHIM) + " " + e.get("LD_PRELOAD", "")).strip()
        e["LL_TRIPWIRE"] = fs
        e.pop("LL_TRIPWIRE_ALLOW", None)
        if allow:
            e["LL_TRIPWIRE_ALLOW"] = allow
        e["LL_FAKE_TIME"] = f"{clock}+"
        for k in ("LL_SQL_LOG", "LL_TIME_OFFSET_FILE", "LL_SLOW_DIR", "LL_FAKE_STATFS"):
            e.pop(k, None)
        return e

    def c_env(self, env: dict | None = None) -> dict:
        """the C engine's environment: its module directory (c_libdir)"""
        e = dict(os.environ if env is None else env)
        if self.c_libdir:
            e["LD_LIBRARY_PATH"] = (self.c_libdir + ":" + e.get("LD_LIBRARY_PATH", "")).rstrip(":")
        return e

    def engine(self, which: str, conf: Path, args: list[str], env: dict, logs: Path,
               daemon_for: int = 0) -> tuple[int, str]:
        exe = self.c_engine if which == "c" else str(RUST)
        if which == "c":
            env = self.c_env(env)
        cmd = [exe, "-f", str(conf), "-L", str(logs / "log")] + args
        (logs / "cmd").write_text(" ".join(cmd) + "\n")
        if daemon_for:
            p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env, cwd=logs)
            try:
                out, err = p.communicate(timeout=daemon_for)
            except subprocess.TimeoutExpired:
                p.send_signal(signal.SIGTERM)
                out, err = p.communicate(timeout=600)
            rc = p.returncode
        else:
            try:
                p = subprocess.run(cmd, capture_output=True, text=True, errors="replace", env=env, cwd=logs,
                                   timeout=self.timeout)
            except subprocess.TimeoutExpired:
                raise Stop(f"{which} engine ran over {self.timeout} s: {' '.join(args)}")
            rc, out, err = p.returncode, p.stdout, p.stderr
        (logs / "stdout").write_text(out)
        (logs / "stderr").write_text(err)
        if "TRIPWIRE:" in err:
            raise Stop(f"the tripwire stopped the {which} engine: {err[err.index('TRIPWIRE:'):].splitlines()[0]}")
        return rc, err

    def versions(self, rep: Report) -> None:
        p = subprocess.run([self.c_engine, "--version"], capture_output=True, text=True, errors="replace",
                           env=self.c_env())
        rep.say(f"C engine: {self.c_engine}: " + " ".join((p.stdout + p.stderr).split()[:8]))
        digest = hashlib.sha256(RUST.read_bytes()).hexdigest()[:16]
        rep.say(f"Rust engine: the kit's test daemon ({kit_version()}, sha256 {digest}...)")

    # -- the filesystem checks every phase makes
    def filesystem(self, site: SiteConfig) -> str:
        fs = os.path.realpath(site.fs_path)
        if not os.path.isdir(fs):
            raise Stop(f"fs_path {site.fs_path} is not a directory")
        if fs == "/":
            raise Stop("fs_path is /")
        return fs

    def sandbox(self, fs: str) -> Path:
        return Path(fs) / self.sandbox_name

    # ------------------------------------------------------------------ phases
    def check(self, rep: Report) -> None:
        self.confirm(rep, ["read versions, the configuration, the filesystem and the database account",
                           "run the tripwire's self-test in the work directory", "write nothing else"])
        self.versions(rep)
        site = SiteConfig(self.site_conf)
        fs = self.filesystem(site)
        rep.scrub.add(site.db, "<db>")
        rep.scrub.add(site.server, "<dbhost>")
        rep.result("configuration read", "OK", f"{len(site.policies)} policies")
        for p in sorted(site.policies):
            why = site.hsm(p)
            rep.say(f"    policy {p}: " + (f"left out ({why})" if why else "compared"))
        t = subprocess.run(["stat", "-f", "-c", "%T", fs], capture_output=True, text=True)
        rep.result("filesystem type", "OK" if "lustre" in t.stdout else "NOTE", t.stdout.strip())
        p = subprocess.run([self.c_engine, "-f", str(self.site_conf), "--test-syntax"], capture_output=True,
                           text=True, errors="replace", env=self.c_env())
        rep.result("C --test-syntax on the configuration", "OK" if p.returncode == 0 else "FAIL",
                   "" if p.returncode == 0 else (p.stdout + p.stderr).strip()[-300:])
        n = self.mysql("SELECT COUNT(*) FROM ENTRIES", db=site.db).strip()
        rep.result("production database readable", "OK", f"{n} entries")
        rep.file("grants.txt", self.mysql("SHOW GRANTS"))
        rep.result("database account grants", "NOTE", "grants.txt: the kit needs CREATE/DROP on "
                   f"{self.prefix}_% and the engines' account ALL on {self.prefix}_%")
        sb = self.sandbox(fs)
        rep.result("sandbox", "OK" if not sb.exists() else ("OK" if (sb / MARKER).exists() else "FAIL"),
                   f"{sb}: " + ("absent" if not sb.exists() else "made by the kit" if (sb / MARKER).exists()
                                else "EXISTS AND WAS NOT MADE BY THE KIT"))
        # the tripwire works (in the work directory, never the filesystem)
        tw = self.work / "tripwire-test"
        shutil.rmtree(tw, ignore_errors=True)
        (tw / "allowed").mkdir(parents=True)
        e = dict(os.environ, LD_PRELOAD=str(SHIM), LL_TRIPWIRE=str(tw), LL_TRIPWIRE_ALLOW=str(tw / "allowed"))
        a = subprocess.run(["touch", str(tw / "allowed" / "x")], env=e, capture_output=True, text=True)
        b = subprocess.run(["touch", str(tw / "x")], env=e, capture_output=True, text=True)
        c = subprocess.run(["rmdir", str(tw / "allowed")], env=e, capture_output=True, text=True)
        ok = a.returncode == 0 and "TRIPWIRE" in b.stderr and "TRIPWIRE" in c.stderr and (tw / "allowed").exists()
        shutil.rmtree(tw, ignore_errors=True)
        rep.result("tripwire self-test", "OK" if ok else "FAIL")
        if not ok:
            raise Stop("the tripwire does not work here: no other phase may run")

    def dryrun(self, rep: Report) -> None:
        site = SiteConfig(self.site_conf)
        fs = self.filesystem(site)
        rep.scrub.add(site.db, "<db>")
        rep.scrub.add(site.server, "<dbhost>")
        names = self.only or sorted(site.policies)
        run, skipped = [], []
        for p in names:
            if p not in site.policies:
                raise Stop(f"policy {p} (nodekit.conf) is not defined in the configuration")
            why = site.hsm(p)
            (skipped if why else run).append((p, why))
        dbs = {s: self.scratch_db(f"dry_{s}") for s in ("c", "rust")}
        self.confirm(rep, [f"copy database {site.db} (read only) into {dbs['c']} and {dbs['rust']}",
                           f"dry-run each policy with C then Rust: {', '.join(p for p, _ in run) or '(none)'}",
                           f"leave out: {', '.join(f'{p} ({w})' for p, w in skipped) or '(none)'}",
                           f"under the tripwire on {fs}: any change there aborts the engine"])
        for p, why in skipped:
            rep.result(f"dry run {p}", "SKIP", why)
        for s, db in dbs.items():
            self.fresh_db(db, site.db)
            self.copy_db(site.db, db)
        rep.result("databases copied", "OK")
        clock = int(time.time())
        for p, _ in run:
            got = {}
            for s, db in dbs.items():
                logs = rep.runs / f"dry-{p}-{s}"
                logs.mkdir()
                conf = logs / "engine.conf"
                conf.write_text(site.scratch(db, logs))
                rc, err = self.engine(s, conf, [f"--run={p}", "--target=all", "--dry-run", "--once", "-l", "DEBUG"],
                                      self.env(fs, None, clock), logs)
                got[s] = (rc, err, logs)
            compare(rep, f"dry run {p}", got, dbs)

    def build_tree(self, side_dir: Path) -> None:
        """the sandbox's test tree (the same for both sides)"""
        side_dir.mkdir()
        (side_dir / ".keep").write_text("the side's root is never empty\n")
        old, recent = time.time() - 90 * 86400, time.time() - 3600
        files = {"old1.dat": (500, old), "old2.dat": (40000, old - 10), "old3.dat": (3, old - 20),
                 "new.dat": (10, recent), "keep-old.dat": (7, old - 30), "swap.dat": (5, old - 40),
                 "a/old4.dat": (100, old - 50), "a/b/old5.dat": (60, old - 60), "a/b/new2.dat": (9, recent),
                 "mv/m1.dat": (11, old - 70), "mv/m2.dat": (12, old - 80)}
        for rel, (size, t) in files.items():
            f = side_dir / rel
            f.parent.mkdir(parents=True, exist_ok=True)
            f.write_bytes(b"x" * size)
            os.utime(f, (t, t))
        os.symlink("old2.dat", side_dir / "lnk")
        for d in ("empty1", "empty2", "a/empty3", "keepdir/sub"):
            (side_dir / d).mkdir(parents=True)
        for d in ("empty1", "empty2", "a/empty3"):
            os.utime(side_dir / d, (old, old))
        (side_dir / "moved").mkdir()
        test_hook("tree")

    def sandbox_conf(self, site: SiteConfig, side: Path, db: str, logs: Path, trigger: str = "") -> str:
        """a configuration of the kit's own: the production one's General
        and ListManager (on the scratch database), and policies scoped to
        this side's tree"""
        base = site.scratch(db, logs)
        keep = []
        for name in ("General", "ListManager", "Log"):
            for s, e, b in blocks(base, name):
                keep.append(f"{name} {{{b}}}")
        t = str(side)
        scope = f'tree == "{t}" and path != "{t}"'
        trig = trigger or "kit_purge_trigger { trigger_on = periodic; check_interval = 1h; }"
        return "\n".join(keep) + f"""
FS_Scan {{ nb_threads_scan = 2; }}
EntryProcessor {{ nb_threads = 2; }}

define_policy kit_purge {{
    scope {{ type != directory and {scope} }}
    status_manager = none;
    default_action = common.unlink;
    default_lru_sort_attr = last_mod;
}}
kit_purge_parameters {{ nb_threads = 1; report_actions = yes; pre_sched_match = cache_only; post_sched_match = cache_only; }}
kit_purge_rules {{
    ignore {{ name == "keep*" or name == ".keep" or tree == "{t}/mv" or tree == "{t}/moved" }}
    rule default {{ condition {{ last_mod > 30d }} }}
}}
{trig}

define_policy kit_rmdir {{
    scope {{ type == directory and {scope} }}
    status_manager = none;
    default_action = common.rmdir;
    default_lru_sort_attr = last_mod;
}}
kit_rmdir_parameters {{ nb_threads = 1; report_actions = yes; }}
kit_rmdir_rules {{
    ignore {{ name == "keep*" or tree == "{t}/moved" or path == "{t}/mv" }}
    rule default {{ condition {{ dircount == 0 and last_mod > 30d }} }}
}}

define_policy kit_move {{
    scope {{ type == file and tree == "{t}/mv" }}
    status_manager = none;
    default_action = common.move;
    default_lru_sort_attr = last_mod;
}}
kit_move_parameters {{ nb_threads = 1; report_actions = yes; action_params {{ targetpath = "{t}/moved/{{name}}"; }} }}
kit_move_rules {{ rule default {{ condition {{ last_mod > 30d }} }} }}
"""

    def sandbox_prepare(self, rep: Report, phase: str) -> tuple[SiteConfig, str, Path, dict[str, str]]:
        site = SiteConfig(self.site_conf)
        fs = self.filesystem(site)
        rep.scrub.add(site.db, "<db>")
        rep.scrub.add(site.server, "<dbhost>")
        sb = self.sandbox(fs)
        if sb.is_symlink():
            raise Stop(f"{sb} is a symbolic link")
        if sb.exists() and not (sb / MARKER).exists():
            raise Stop(f"{sb} exists and was not made by the kit")
        if os.path.realpath(sb.parent) != fs:
            raise Stop(f"{sb} is not directly in {fs}")
        dbs = {s: self.scratch_db(f"{phase}_{s}") for s in ("c", "rust")}
        return site, fs, sb, dbs

    def make_sandbox(self, sb: Path, fs: str) -> None:
        if sb.exists():
            if not (sb / MARKER).exists():
                raise Stop(f"{sb} exists and was not made by the kit")
            remove_sandbox(sb, fs)
        sb.mkdir()
        (sb / MARKER).write_text(f"made by nodekit {kit_version()}\n")
        if os.stat(sb).st_dev != os.stat(fs).st_dev:
            raise Stop(f"{sb} is not on the filesystem {fs}")

    def make_schema(self, rep: Report, site: SiteConfig, fs: str, side: Path, db: str, name: str) -> None:
        """a scratch database's schema, made by the C engine (the Rust test
        daemon expects it): a check of the thresholds, which changes nothing
        in the filesystem (the tripwire stays whole)"""
        logs = rep.runs / name
        logs.mkdir()
        conf = logs / "engine.conf"
        conf.write_text(self.sandbox_conf(site, side, db, logs))
        rc, err = self.engine("c", conf, ["--check-thresholds=kit_purge", "--once"],
                              self.env(fs, None, int(time.time())), logs)
        if rc:
            raise Stop(f"the C engine could not make the schema of {db} (exit {rc}, {name}/log)")

    def sandbox_phase(self, rep: Report) -> None:
        site, fs, sb, dbs = self.sandbox_prepare(rep, "sb")
        self.confirm(rep, [f"(re)create {sb} with two identical trees, c/ and rust/",
                           f"fresh scratch databases {dbs['c']} and {dbs['rust']}",
                           "scan each tree (partial scans), then: a dry run of the purge, a purge limited to "
                           "2 files, the removal of empty directories, a move into moved/, a rescan, a full "
                           "purge (after a file is put in the place of one the scan saw), a rescan",
                           f"real removals and moves only strictly below {sb}/c and {sb}/rust (tripwire: any "
                           f"change elsewhere in {fs} aborts the engine)"])
        self.make_sandbox(sb, fs)
        sides = {s: sb / s for s in ("c", "rust")}
        for s, d in sides.items():
            self.build_tree(d)
            self.fresh_db(dbs[s], site.db)
            self.make_schema(rep, site, fs, d, dbs[s], f"schema-sb-{s}")
        clock = int(time.time())
        steps = [("scan", ["--scan={side}", "--once"], None),
                 ("purge dry run", ["--run=kit_purge", "--target=all", "--dry-run", "--once"], None),
                 ("purge, 2 files", ["--run=kit_purge(all,max-count=2)", "--once"], None),
                 ("rmdir", ["--run=kit_rmdir", "--target=all", "--once"], None),
                 ("move", ["--run=kit_move", "--target=all", "--once"], None),
                 # (a move leaves the entry's old name next to its new one, in
                 # C as in Rust, until a scan: which one a run then reports
                 # depends on the FIDs, which differ between the sides)
                 ("rescan after the move", ["--scan={side}", "--once"], None),
                 # (last: from here on, the engines part on purpose)
                 ("purge after a file was replaced", ["--run=kit_purge", "--target=all", "--once"], "swap"),
                 ("rescan", ["--scan={side}", "--once"], "after-swap")]
        ignore: set[str] = set()
        for k, (title, args, before) in enumerate(steps):
            if before == "swap":
                for d in sides.values():
                    (d / "swap.dat").unlink()
                    (d / "swap.dat").write_bytes(b"NEW FILE")
                    t = time.time() - 100 * 86400
                    os.utime(d / "swap.dat", (t, t))
                test_hook("swap")
            got = {}
            for s, d in sides.items():
                logs = rep.runs / f"sb{k}-{s}"
                logs.mkdir()
                conf = logs / "engine.conf"
                conf.write_text(self.sandbox_conf(site, d, dbs[s], logs))
                dry = "--dry-run" in args
                rc, err = self.engine(s, conf, [a.replace("{side}", str(d)) for a in args] + ["-l", "DEBUG"],
                                      self.env(fs, None if dry else str(d), clock + 600 * k), logs)
                got[s] = (rc, err, logs)
            trees = {s: listing(d) for s, d in sides.items()}
            names = {s: sorted("<side>" if n == d.name else n for n in
                         self.mysql("SELECT name FROM NAMES", db=dbs[s]).splitlines()) for s, d in sides.items()}
            if before == "swap":
                # (from here on, the file the identity check concerns is
                # where the two engines part on purpose)
                ignore.add("swap.dat")
            # (the counts: C removed one more file, which Rust's tree keeps)
            step_ignore = ignore | ({"Policy run summary:", "| done: "} if before == "swap" else
                                    {"entries found"} if before == "after-swap" else set())
            compare(rep, f"sandbox: {title}", got, dbs, trees=trees, names=names,
                    expected=IDENTITY if before in ("swap", "after-swap") else None, ignore=step_ignore)
            if k == 0 and not any(names.values()):
                raise Stop("the scans found nothing")

    def daemon(self, rep: Report) -> None:
        site, fs, sb, dbs = self.sandbox_prepare(rep, "dmn")
        self.confirm(rep, [f"(re)create {sb} with two identical trees, c/ and rust/",
                           f"fresh scratch databases {dbs['c']} and {dbs['rust']}",
                           f"scan each tree once (partial scans run once), then run each engine as a daemon "
                           f"for {self.daemon_seconds} s: a purge every 5 s (real removals below its tree "
                           "only), then SIGTERM"])
        self.make_sandbox(sb, fs)
        sides = {s: sb / s for s in ("c", "rust")}
        for s, d in sides.items():
            self.build_tree(d)
            self.fresh_db(dbs[s], site.db)
            self.make_schema(rep, site, fs, d, dbs[s], f"schema-dmn-{s}")
        trig = "kit_purge_trigger { trigger_on = periodic; check_interval = 5s; }"
        for title, args, secs in (("daemon: scan", ["--scan={side}", "--once"], 0),
                                  ("daemon: periodic purge, SIGTERM", ["--run=kit_purge"], self.daemon_seconds)):
            got = {}
            for s, d in sides.items():
                logs = rep.runs / f"daemon-{s}" if secs else rep.runs / f"daemon-scan-{s}"
                logs.mkdir()
                conf = logs / "engine.conf"
                conf.write_text(self.sandbox_conf(site, d, dbs[s], logs, trig))
                rc, err = self.engine(s, conf, [a.replace("{side}", str(d)) for a in args] + ["-l", "DEBUG"],
                                      self.env(fs, str(d), int(time.time())), logs, daemon_for=secs)
                if secs and rc != 128 + signal.SIGTERM:
                    raise Stop(f"the {s} engine did not run as a daemon until SIGTERM (exit {rc}; "
                               f"daemon-{s}/log)")
                got[s] = (rc, err, logs)
            trees = {s: listing(d) for s, d in sides.items()}
            names = {s: sorted("<side>" if n == d.name else n for n in
                             self.mysql("SELECT name FROM NAMES", db=dbs[s]).splitlines()) for s, d in sides.items()}
            compare(rep, title, got, dbs, trees=trees, names=names, keep=DAEMON_KEEP if secs else None)

    def cleanup(self, rep: Report) -> None:
        site = SiteConfig(self.site_conf)
        fs = self.filesystem(site)
        own = sorted(self.own_dbs())
        sb = self.sandbox(fs)
        self.confirm(rep, [f"drop the scratch databases: {', '.join(own) or '(none)'} and {self.meta}",
                           f"remove {sb}" + ("" if (sb / MARKER).exists() else " (absent or not the kit's: left)")])
        for db in own:
            if db == site.db or not db.startswith(self.prefix + "_"):
                raise Stop(f"refusing to drop {db}")
            self.mysql(f"DROP DATABASE IF EXISTS {db}")
            rep.result(f"dropped {db}", "OK")
        self.mysql(f"DROP DATABASE IF EXISTS {self.meta}")
        if (sb / MARKER).exists():
            remove_sandbox(sb, fs)
            rep.result(f"removed {sb}", "OK")


def remove_sandbox(sb: Path, fs: str) -> None:
    sb = Path(sb)
    if sb.is_symlink() or os.path.realpath(sb.parent) != fs or not (sb / MARKER).is_file():
        raise Stop(f"refusing to remove {sb}")
    # (no symbolic link is followed: rmtree removes links, not their targets)
    shutil.rmtree(sb)


def test_hook(what: str) -> None:
    """the devenv test's stand-in for Lustre needs its FID links made again
    after the kit changes a tree (rust/nodekit/devtest.sh); unset on a node"""
    h = os.environ.get("NODEKIT_TEST_HOOK")
    if h:
        subprocess.run([h, what], check=True)


def listing(root: Path) -> list[str]:
    out = []
    for dirpath, dirs, files in os.walk(root):
        dirs.sort()
        for n in sorted(dirs + files):
            p = Path(dirpath) / n
            st = os.lstat(p)
            kind = "d" if stat.S_ISDIR(st.st_mode) else "l" if stat.S_ISLNK(st.st_mode) else "f"
            size = st.st_size if kind == "f" else 0
            out.append(f"{kind} {p.relative_to(root)} {size} {st.st_nlink if kind == 'f' else ''}".rstrip())
    return out


# --- comparing the two engines' runs -------------------------------------------------

LOG_PREFIX = re.compile(r"^\d{4}/\d\d/\d\d \d\d:\d\d:\d\d [^ \[\n]*\[\d+/\d+\] ", re.M)
DROP = re.compile(r"^(STATS \||Main \| Statistics thread started$|EntryProc \| (Waiting for (entry processor pipeline "
                  r"flush|current operations to end): |Pipeline worker thread #\d+ terminated$)|\w+ \| (Waiting for "
                  r"the end of current pass: |End of current pass$|Limit potentially reached |queue is empty$|"
                  r"requests: OK \+ in flight = |Policy is running \(started )|adaptive_check_delay_us \||"
                  r"(enqueue_thr|sched_push|rate_limit) \||CheckFS \||mod_mgt \||CfgLoader \||Main \| .*version)")
SUBS = [(re.compile(r"Duration = [0-9.]+s"), "Duration = <s>"), (re.compile(r"(time=|aborted after )[^;]*;"), r"\1<t>;"),
        (re.compile(r"\([^()]*/sec\)"), "(<rate>/sec)"), (re.compile(r"TMP_TABLE_\d+_\d+"), "TMP_TABLE_<n>"),
        (re.compile(r"\b\d{4}/\d\d/\d\d \d\d:\d\d:\d\d\b"), "<date>"), (re.compile(r"<parent_fd=\d+>"), "<fd>"),
        (re.compile(r"\[?0x[0-9a-f]+:0x[0-9a-f]+:0x[0-9a-f]+\]?"), "<fid>"),
        (re.compile(r"\b[0-9A-F]{8}/\d+\b"), "<id>"), (re.compile(r"Child \d+ terminated"), "Child <n> terminated"),
        (re.compile(r"\b17\d{8}\b"), "<time>"), (re.compile(r"\d+ s ago|\d+s ago"), "<n>s ago")]
# the C bugs the Rust code fixes that these runs can show (doc/RUST-PLAN.md)
IDENTITY = "the identity check (C bug fixed, 6f): C removes the file put in the place of the one it selected; Rust skips it"
DAEMON_KEEP = re.compile(r"^(Main \| Daemon started|SigHdlr \|.*(received|Exiting)|kit_purge \| (Executing policy|"
                         r"Error|Checking trigger|kit_purge success)|Main \| .*policy run terminated)")


def norm(text: str, side_dir: str, db: str, logs: str) -> list[str]:
    text = LOG_PREFIX.sub("", text).replace(logs, "<logs>").replace(db, "<db>")
    if side_dir:
        side = Path(side_dir)
        text = text.replace(f"'{side.name}' in {side.parent}", "'<side>' in <sandbox>").replace(side_dir, "<side>")
    out = []
    for line in text.splitlines():
        if DROP.match(line):
            continue
        for r, s in SUBS:
            line = r.sub(s, line)
        out.append(line)
    return sorted(out)


def compare(rep: Report, title: str, got: dict, dbs: dict, trees: dict | None = None, names: dict | None = None,
            expected: str | None = None, keep: re.Pattern | None = None, ignore: set[str] = frozenset()) -> None:
    import difflib
    parts = []
    (crc, cerr, clogs), (rrc, rerr, rlogs) = got["c"], got["rust"]
    if rrc == 95:
        rep.result(title, "SKIP", "not translated in the Rust test daemon: " + rerr.strip().splitlines()[-1])
        return
    parts.append(("exit code", [str(crc)], [str(rrc)]))
    for f in ("log", "report", "alert"):
        a = (clogs / f).read_text(errors="replace") if (clogs / f).exists() else ""
        b = (rlogs / f).read_text(errors="replace") if (rlogs / f).exists() else ""
        na = norm(a, _side(clogs) if trees else "", dbs["c"], str(clogs))
        nb = norm(b, _side(rlogs) if trees else "", dbs["rust"], str(rlogs))
        if keep is not None:
            na, nb = sorted(set(l for l in na if keep.search(l))), sorted(set(l for l in nb if keep.search(l)))
        parts.append((f"{f} file", na, nb))
    if trees:
        parts.append(("tree", trees["c"], trees["rust"]))
    if names:
        parts.append(("NAMES", names["c"], names["rust"]))
    diffs, full = [], []
    for what, a, b in parts:
        if a != b:
            full.append(f"== {what}\n" + "\n".join(difflib.unified_diff(a, b, "C", "Rust", lineterm="", n=1)))
        if ignore:
            a = [l for l in a if not any(i in l for i in ignore)]
            b = [l for l in b if not any(i in l for i in ignore)]
        if a != b:
            diffs.append(f"== {what}\n" + "\n".join(difflib.unified_diff(a, b, "C", "Rust", lineterm="", n=1)))
    slug = re.sub(r"\W+", "-", title).strip("-")
    if full:
        rep.file(f"diff-{slug}.txt", "\n\n".join(full) + "\n")
    if not diffs and full and expected:
        rep.result(title, "EXPECT", f"differs only as expected: {expected} (diff-{slug}.txt)")
    elif not diffs and full:
        rep.result(title, "PASS", f"apart from {', '.join(sorted(ignore))} (diff-{slug}.txt)")
    elif not diffs:
        rep.result(title, "PASS")
    else:
        rep.result(title, "DIFF", f"diff-{slug}.txt")
        raise Stop(f"{title}: the engines differ (diff-{slug}.txt)")


def _side(logs: Path) -> str:
    """the side's tree, read back from the configuration the run used"""
    m = re.search(r'scope \{ type != directory and tree == "([^"]+)"', (logs / "engine.conf").read_text())
    return m.group(1) if m else ""


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("-c", "--config", default=str(KIT / "nodekit.conf"))
    ap.add_argument("--yes", action="store_true", help="do not ask (the devenv test)")
    ap.add_argument("phase", choices=["check", "dryrun", "sandbox", "daemon", "cleanup"])
    a = ap.parse_args()
    if os.geteuid() != 0 and not os.environ.get("NODEKIT_TEST_HOOK"):
        raise SystemExit("run as root (as the engines do)")
    if not RUST.exists() or not SHIM.exists():
        raise SystemExit(f"{RUST} or {SHIM} missing: use the kit tarball, not the source directory")
    kit = Kit(Path(a.config), a.yes)
    fs_guess = ""
    try:
        fs_guess = os.path.realpath(SiteConfig(kit.site_conf).fs_path)
    except Stop:
        pass
    rep = Report(kit.work, a.phase, Scrubber(kit.work, fs_guess or "/nonexistent", kit.sandbox_name))
    rep.say(f"nodekit {kit_version()}, phase {a.phase}, {datetime.datetime.now().isoformat(timespec='seconds')}")
    failure = None
    try:
        {"check": kit.check, "dryrun": kit.dryrun, "sandbox": kit.sandbox_phase, "daemon": kit.daemon,
         "cleanup": kit.cleanup}[a.phase](rep)
    except Stop as e:
        failure = str(e)
    except Exception as e:  # (a bug in the kit: stop, report it)
        failure = f"kit error: {type(e).__name__}: {e}"
    tgz = rep.close(failure)
    print(("STOPPED: " + rep.scrub(failure)) if failure else "phase complete")
    print(f"report: {tgz}  (read it before attaching it to an issue)")
    return 2 if failure else 0


if __name__ == "__main__":
    sys.exit(main())
