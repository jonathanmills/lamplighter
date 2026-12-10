#!/usr/bin/env python3.12
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
"""Differential fuzzing of the configuration parser (stage 1,
doc/RUST-PLAN.md): mutate real configurations at random and require the
C parser (c/cfgdump.c) and the Rust one (examples/cfgdump) to give the
same output, warnings and exit code on every mutant.

Mutations: byte edits (delete, duplicate, swap, random bytes including
NUL and non-ASCII), grammar tokens inserted (braces, operators,
keywords, quotes, comments, %include, $VARIABLES), splices of two files,
and deep nesting near the parser's 10,000-entry stack limit.

A mismatch is saved in --save (default /build/fuzz-failures) with both
outputs, and the run fails. Deterministic for a given --seed.

Usage: fuzz_config.py --cdump C --rdump RUST [--iterations N] [--seed S] CORPUS...
"""

import argparse
import re
import glob
import os
import random
import subprocess
import sys
import tempfile
from pathlib import Path

TOKENS = [b"{", b"}", b"(", b")", b";", b",", b"=", b"==", b"!=", b"<>", b">", b">=", b"<", b"<=",
          b" and ", b" or ", b" not ", b" union ", b" inter ", b" AND ", b"Not", b"\"", b"'", b"\\",
          b"#", b"//", b"%include ", b"%include \"", b"\n", b"\\\n", b"$", b"$LL_TEST_VAR",
          b"$LL_TEST_UNDEFINED", b"x", b"10GB", b"/a/b", b"name", b" ", b"\t", b"\r", b"\f",
          b"\x00", b"\xff", b"\xe9", b"block id { ", b"a == 1", b"k = v;", b"f(x)", b"(a, b)",
          # policies (stage 2a.3)
          b"define_policy p { scope = all; status_manager = none; default_action = none; default_lru_sort_attr = none; }\n",
          b"scope { size > 1 }", b" status == ok", b" p.status != failed", b" last_check > 1d", b" output == x",
          b" xattr.user.a == b", b" tree == \"/a/**/b\"", b" owner == root", b" rm_time > 1", b" type == file",
          b"status_manager = basic;", b"status_manager = checker;", b"status_manager = alerter;", b"**", b"?",
          # fileclasses and rules (stage 2a.4)
          b"FileClass f { definition { size > 1 } }\n", b"Filesets { FileClass g { definition { f } } }\n",
          b" union ", b" inter ", b"target_fileclass = f;", b"ignore_fileclass = f;", b"rule default { condition = true; }",
          b"ignore { size > 1 }", b"purge_action_params { a = \"{path}\"; }", b"action_params { k = v; }",
          b"condition = true;", b"report = no;", b"action = common.log;",
          b"modeguard_config { set_mask = \"2770\"; }\n"]


VALUES = [b"0", b"1", b"-1", b"+5", b" 7", b"12abc", b"99999999999", b"-99999999999", b"4294967296",
          b"18446744073709551615", b"18446744073709551616", b"1.5", b"1e3", b"0x10", b"10%", b"50 %",
          b"yes", b"No", b"TRUE", b"off", b"maybe", b"", b"''", b'""', b"10s", b"5min", b"2h", b"3d", b"1w",
          b"1y", b"-2s", b"10 parsecs", b"10GB", b"3k", b"1Q", b"7EB", b"/abs/path", b"/abs/path/", b"rel/path",
          b"/wild*", b"a@b", b"@b", b"a@", b"stderr", b"syslog", b"local3.warn", b"user.none", b"mark",
          b"fsname", b"devid", b"fsid", b"uuid", b"autocommit", b"transaction", b"periodic", b"periodic(10)",
          b"periodic(0)", b"periodic(1,2)", b"on_event_periodic(1s, 5min)", b"never", b"on_event", b"CRIT",
          b"full", b"loud", b"x" * 300, b"y" * 1100, b"$LL_TEST_VAR", b"$LL_TEST_UNDEFINED", b"a (1, 2)",
          # policies (stage 2a.3)
          b"none", b"basic", b"checker", b"alerter", b"modeguard", b"common", b"test", b"lhsm", b"backup",
          b"BASIC", b"foo", b"basic(removed)", b"basic(archive)", b"lhsm(archive)", b"common.unlink",
          b"common.log", b"COMMON.unlink", b"common.nothing", b"alerter.alert", b"modeguard.enforce_mode",
          b"nomod", b'cmd("/bin/true {path}")', b'cmd("rbh-find {fullpath} {name}")', b'cmd("a \\"b")', b'cmd("")',
          b"cmd", b'cmd("{}")', b"last_access", b"last_mod", b"size", b"size(desc)", b"size(up)", b"rm_time",
          b"creation", b"last_check", b"last_alert", b"output", b"p.last_check", b"ok", b"failed", b"all",
          b"all(1)", b"f", b"F", b"default", b"true", b"\"{name}\"", b"\"{}\"", b"\"2770\"", b"\"77x\"", b"0007"]


def mutate_value(rng: random.Random, data: bytes) -> bytes:
    """Replace one parameter value: syntax stays valid, semantics change."""
    spots = [m for m in re.finditer(rb"=\s*([^;{}\n]*);", data)]
    if not spots:
        return data
    m = rng.choice(spots)
    return data[:m.start(1)] + rng.choice(VALUES) + data[m.end(1):]


def mutate(rng: random.Random, data: bytes, corpus: list[bytes]) -> bytes:
    if rng.random() < 0.5:
        for _ in range(rng.choice([1, 1, 2, 3])):
            data = mutate_value(rng, data)
        return data
    b = bytearray(data)
    for _ in range(rng.choice([1, 1, 1, 1, 2, 3, 6])):   # mostly light: more mutants still parse
        op = rng.random()
        pos = rng.randint(0, len(b)) if b else 0
        if op < 0.25 and b:                                   # delete a range
            del b[pos:pos + rng.randint(1, 8)]
        elif op < 0.45:                                        # insert a token
            b[pos:pos] = rng.choice(TOKENS)
        elif op < 0.55 and b:                                  # duplicate a range
            end = min(len(b), pos + rng.randint(1, 40))
            b[pos:pos] = b[pos:end]
        elif op < 0.65 and len(b) > 2:                         # swap two bytes
            i, j = rng.randrange(len(b)), rng.randrange(len(b))
            b[i], b[j] = b[j], b[i]
        elif op < 0.75:                                        # random bytes
            b[pos:pos] = bytes(rng.randrange(256) for _ in range(rng.randint(1, 4)))
        elif op < 0.85 and corpus:                             # splice another file
            other = rng.choice(corpus)
            s = rng.randint(0, len(other))
            b[pos:pos] = other[s:s + rng.randint(1, 200)]
        else:                                                  # truncate
            del b[pos:]
    return bytes(b)


def deep(rng: random.Random) -> bytes:
    n = rng.choice([9990, 9995, 9997, 9998, 9999, 10000, 10001, 10005, 5000, 20000])
    kind = rng.choice(["paren", "set", "not", "block"])
    if kind == "paren":
        return b"a {\n b { " + b"(" * n + b"x == 1" + b")" * n + b" }\n}\n"
    if kind == "set":
        return b"a {\n b { " + b"(" * n + b"x" + b")" * n + b" }\n}\n"
    if kind == "not":
        return b"a {\n b { " + b"not (" * n + b"x == 1" + b")" * n + b" }\n}\n"
    return b"a " + b"b { " * n + b"x = 1;" + b"}" * n + b"\n"


# log lines carry the time and process ID, different in any two runs
LOG_PREFIX = re.compile(rb"^\d{4}/\d\d/\d\d \d\d:\d\d:\d\d [^ \[\n]*\[\d+/\d+\] ", re.M)


def run(cmd: list[str], env: dict | None = None) -> tuple[int, bytes, bytes]:
    try:
        p = subprocess.run(cmd, capture_output=True, timeout=20,
                           env={**os.environ, **env} if env else None)
        return p.returncode, p.stdout, LOG_PREFIX.sub(b"<log> ", p.stderr)
    except subprocess.TimeoutExpired:
        return -999, b"TIMEOUT", b""


def known_divergence(c: tuple[int, bytes, bytes], r: tuple[int, bytes, bytes]) -> bool:
    """A documented difference (doc/RUST-PLAN.md, "undefined behaviour"):
    an unknown user or group name with uid_gid_as_numbers, which C turns
    into an uninitialised id while Rust fails as C intends."""
    msgs = (b"couldn't resolve uid for user '", b"couldn't resolve gid for group '")
    return c[0] == 0 and r[0] == 1 and any(m in r[2] for m in msgs) and not any(m in c[2] for m in msgs)


# the end of the file, in a syntax error: one line earlier without the
# final newline the comment fix is tested with
EOF_LINE = re.compile(rb"(unexpected \$end[^\n]*? at '' line )(\d+)")


# the message a scheduler's missing sub-block left in C's error buffer
STALE_SCHED = re.compile(rb"(reading policy run configuration:\\x0a)Missing configuration block '[^']*'")


def fixed_divergence(data: bytes, path: str, cmd: list[str], c, r) -> str | None:
    """A difference that is a C bug the Rust code fixes (doc/RUST-PLAN.md,
    "C bugs fixed in the Rust code"), shown by an input on which C is
    right, or by that fix's exact outcome. The name of the fix, or None."""
    rest = cmd[:-1]
    # a comment on a last line without a newline: C is right once the
    # newline is there
    if not data.endswith(b"\n"):
        Path(path).write_bytes(data + b"\n")
        try:
            fixed = run([*rest, path])
            fixed = (fixed[0], EOF_LINE.sub(lambda m: m.group(1) + str(int(m.group(2)) - 1).encode(), fixed[1]),
                     fixed[2])
            if fixed == r:
                return "comment at the end of the file"
        finally:
            Path(path).write_bytes(data)
    # a scheduler that cannot be loaded: C's error kept the message a
    # previous scheduler's missing (optional) block left in the buffer
    def unstale(x):
        return (x[0], STALE_SCHED.sub(rb"\1", x[1]), x[2])
    if b"Failed to load scheduler '" in r[2] and unstale(c) == r:
        return "stale message after a scheduler that cannot be loaded"
    # a scheduler list with spaces after a name or an empty name: C is
    # right once the names are trimmed and the empty ones dropped
    sched = re.compile(rb'(schedulers\s*=\s*")([^"\n]*)(")')
    if sched.search(data):
        def trim(m):
            names = [n.strip() for n in m.group(2).split(b",")]
            return m.group(1) + b",".join(n for n in names if n) + m.group(3)
        Path(path).write_bytes(sched.sub(trim, data))
        try:
            if unstale(run([*rest, path])) == r:
                return "scheduler names with spaces or empty names"
        finally:
            Path(path).write_bytes(data)
    # a value longer than 1023 bytes, which C cut: Rust with C's cut of the
    # parsed values (LL_CUT_VALUES, test drivers only) is C
    if run([CAND[0], *rest[1:], path], {"LL_CUT_VALUES": "1023"}) == c:
        return "values longer than 1023 bytes"
    if c[0] == 0 and r[0] == 1 and b"' refers to itself" in r[1]:
        return "fileclass naming itself"
    if c[0] == 1 and b"Could not load status manager" in c[1] and b"Could not load status manager" not in r[1]:
        return "second status manager without attributes"
    if r[0] == 1 and b"is already a target of policy rule" in r[1] \
            and b"is already a target of policy rule" not in c[1]:
        return "duplicate target within a rule"
    if c[0] == r[0] == 0 and b"invalid value for '" in c[2]:
        cl = [x for x in c[1].split(b"\n") if not x.startswith(b"smicfg")]
        rl = [x for x in r[1].split(b"\n") if not x.startswith(b"smicfg")]
        if cl == rl and c[2] == r[2]:
            return "invalid modeguard mask"
    # a changelog reader id of 16 to 31 bytes: Rust reports it too long; C
    # never does, and copied it past its buffer (into the next MDT's name,
    # which then overwrote it), then went on: OK, or a later block's error
    m = re.search(rb"Client id '(.*)' is too long \(max length=16\)", r[1])
    if r[0] == 1 and m and 16 <= len(m.group(1)) < 32 and b"Client id '" not in c[1]:
        return "changelog reader id of 16 bytes or more"
    if re.search(rb"[A-Za-z0-9_.-]{128,}", data) and (
            b"Duplicate fileclass declaration" in r[1] or b"unknown fileclass" in c[1]
            or b"is undefined" in c[1] or b"already used by another rule" in r[1]):
        return "names longer than 127 bytes"
    return None


CAND: list[str] = []


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--cdump", required=True)
    ap.add_argument("--rdump", required=True)
    ap.add_argument("--args", default="", help="arguments before the file (e.g. a module list)")
    ap.add_argument("--iterations", type=int, default=5000)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--save", default="/build/fuzz-failures")
    ap.add_argument("--max-failures", type=int, default=10)
    ap.add_argument("corpus", nargs="+")
    a = ap.parse_args()
    CAND[:] = [a.rdump]
    files = sorted({f for pat in a.corpus for f in glob.glob(pat, recursive=True) if os.path.isfile(f)})
    corpus = [Path(f).read_bytes() for f in files]
    rng = random.Random(a.seed)
    failures = 0
    known = 0
    fixed: dict[str, int] = {}
    outcomes = {"ok": 0, "error": 0, "other": 0}
    others: dict = {}
    # mutants live next to the corpus' include files, so relative %include
    # statements resolve to real files sometimes
    with tempfile.TemporaryDirectory(prefix="fuzz-") as tmp:
        path = os.path.join(tmp, "mutant.conf")
        for i in range(a.iterations):
            data = deep(rng) if i % 200 == 199 else mutate(rng, rng.choice(corpus), corpus)
            Path(path).write_bytes(data)
            pre = a.args.split() if a.args else []
            c, r = run([a.cdump, *pre, path]), run([a.rdump, *pre, path])
            kind = "ok" if c[0] == 0 else "error" if c[0] == 1 else "other"
            outcomes[kind] += 1
            if kind == "other":
                others.setdefault((c[0], c[2][:60]), 0)
                others[(c[0], c[2][:60])] += 1
            fix = fixed_divergence(data, path, [a.cdump, *pre, path], c, r) if c != r else None
            if fix:
                fixed[fix] = fixed.get(fix, 0) + 1
            elif c != r and known_divergence(c, r):
                known += 1
            elif c != r:
                failures += 1
                os.makedirs(a.save, exist_ok=True)
                base = os.path.join(a.save, f"seed{a.seed}-{i}")
                Path(base + ".conf").write_bytes(data)
                Path(base + ".c.out").write_bytes(b"rc=%d\n" % c[0] + c[1] + b"\n--stderr--\n" + c[2])
                Path(base + ".rust.out").write_bytes(b"rc=%d\n" % r[0] + r[1] + b"\n--stderr--\n" + r[2])
                print(f"  FAIL  mutant {i}: saved {base}.conf (C rc={c[0]}, Rust rc={r[0]})")
                if failures >= a.max_failures:
                    break
    print(f"fuzz: {a.iterations if failures < a.max_failures else i + 1} mutants, {failures} different "
          f"(C outcomes: {outcomes['ok']} parsed, {outcomes['error']} errors, {outcomes['other']} other)")
    for fix, n in sorted(fixed.items()):
        print(f"      C bug fixed: {fix} x{n}")
    if known:
        print(f"      known divergence x{known}: unknown user or group with uid_gid_as_numbers (doc/RUST-PLAN.md)")
    for (rc, err), n in sorted(others.items(), key=lambda kv: -kv[1]):
        print(f"      other outcome x{n}: exit {rc}, stderr {err!r}")
    if any(rc == -999 for rc, _ in others):
        print("fuzz: timeouts on both sides are not a comparison: investigate")
        return 1
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
