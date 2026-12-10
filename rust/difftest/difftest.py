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
    fixed = "..."       # a C bug the Rust code fixes (doc/RUST-PLAN.md); then
    fix_ref = { stdout = [["^noeo$", "noeol"]] }   # C's lines with these
                        # substitutions (regex, replacement) are the correct
                        # result, or: expect = { stdout = [...], exit = 0 }
                        # (parts: exit, stdout, stderr, sql, logfiles)
    files = ["{src}/doc/templates/**/*.conf"]   # optional: one comparison per
                        # matching file, with {file} in the commands
    argsets = [["-P"], ["--run=a", "--run"]]    # optional: one comparison
                        # per list, appended to both commands
    args = ["..."]      # optional: arguments appended to both commands
    replace = [["log_file = stderr;", "log_file = {logs}/log;"]]
                        # optional: a copy of difftest.conf with these
                        # edits, one per side, as {lconf}; {logs} is that
                        # side's own empty directory (made afresh each run)
    logfiles = ["log", "report"]   # optional: files in {logs} whose
                        # contents are compared (normalized as the logs;
                        # a missing file is a difference)
    normalize = [["^\\d+\\.\\d+ ", "<time> "]]   # optional: substitutions
                        # on both sides' output (a program's own clock or
                        # thread ids in its messages)
    setup = "bash {here}/schema_reset.sh {file}"
                        # optional: a shell command run before each side's
                        # command (data both sides change: each starts
                        # from the same state)

Placeholders: {ref} the C reference build, {cur} the current build (make),
{rust} cargo's release directory, {conf} the harness's engine config,
{cdump} the C cfgdump (c/cfgdump.c, linked with the reference parser),
{cload} the C cfgload (c/cfgload.c, the reference configuration modules),
{cdb} the C dbtest (c/dbtest.c, the reference list manager),
{cwr} the C wrtest (c/wrtest.c, the reference list manager's writes),
{src} the repository, {here} this directory, {logs} and {lconf} (above).
Log line prefixes (date, time, [pid/thread]) and the names of temporary
tables (TMP_TABLE_<pid>_<thread>) are normalized, since they differ
between any two runs, and so is each side's {logs} directory. Each side gets LD_LIBRARY_PATH for the
engine modules of the build its command comes from: the current build's
for its own tools, the reference's for everything else (the C harnesses,
which load the reference's modules, and the Rust candidates, which look
for the same module files).

Usage: difftest.py --ref DIR --cur DIR --rust DIR [--only NAME] cases/*.toml
"""

import argparse
import difflib
import json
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


LOGS = "/tmp/difftest-logs"


def normalize(text: str, sort: bool) -> list[str]:
    text = re.sub(LOGS + r"/(ref|cand)\b", "<logs>", text)
    lines = TMP_TABLE.sub("TMP_TABLE_<pid>", LOG_PREFIX.sub("<log> ", text)).splitlines()
    return sorted(lines) if sort else lines


def prepare_logs(side: str, conf: str, replace: list[list[str]]) -> str:
    """{logs} for this side, empty, and {lconf}: difftest.conf with the
    case's edits ({logs} in them is this side's directory)."""
    import shutil
    d = Path(LOGS) / side
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir(parents=True)
    text = Path(conf).read_text()
    for old, new in replace:
        if old not in text:
            raise SystemExit(f"replace: {old!r} is not in {conf}")
        text = text.replace(old, new.replace("{logs}", str(d)))
    (d / "difftest.conf").write_text(text)
    return str(d)


def read_logfiles(d: str, names: list[str]) -> list[str]:
    out = []
    for n in names:
        f = Path(d) / n
        out.append(f"== {n}" + ("" if f.exists() else " (missing)"))
        if f.exists():
            out += normalize(f.read_text(errors="replace"), False)
    return out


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
    ap.add_argument("--dump-expect", action="store_true",
                    help="for a failing case marked `fixed`, print the candidate's parts as its `expect` table")
    ap.add_argument("files", nargs="+")
    a = ap.parse_args()
    subst = {"ref": a.ref, "cur": a.cur, "rust": a.rust, "conf": a.conf, "cdump": a.cdump, "cload": a.cload, "cdb": a.cdb, "cwr": a.cwr,
             "src": a.src, "here": str(Path(__file__).resolve().parent)}

    def expand(cmd, file=None):
        return [part.format(**subst, logs="{logs}", lconf="{lconf}", file=file or "") for part in cmd]

    def expand_keep(cmd, file=None):
        # {logs} and {lconf} are each side's, filled in when it runs
        keep = {"logs": "{logs}", "lconf": "{lconf}"}
        return [part.format(**subst, **keep, file=file or "") for part in cmd]

    def libs(cmd):
        # (the reference's modules, for its programs and the C harnesses;
        # the Rust programs name the same files in their messages)
        return f"{a.ref}/src/modules/.libs"

    import glob

    def instances(case):
        if "argsets" in case:
            for argset in case["argsets"]:
                yield f"{case['name']}: {' '.join(argset)}", argset
            return
        if "files" not in case:
            yield case["name"], None
            return
        found = sorted({f for pat in case["files"] for f in glob.glob(pat.format(**subst), recursive=True)})
        if not found:
            raise SystemExit(f"{case['name']}: no file matches {case['files']}")
        for f in found:
            yield f"{case['name']}: {f.replace(subst['src'] + '/', '')}", f

    failed, total, ordinal = [], 0, {}
    for f in a.files:
        ordinal[f] = -1
        for case in tomllib.loads(Path(f).read_text())["case"]:
          ordinal[f] += 1
          for name, file in instances(case):
            if a.only and a.only not in name:
                continue
            total += 1
            argset = file if isinstance(file, list) else []
            file = None if argset else file
            rfile = file
            # a C bug the Rust code fixes, shown by an input on which C is
            # right: the reference reads a copy of the file with these bytes
            # appended (fix_input = { "name.conf" = "\n" }: a comment on a
            # last line without a newline), in a directory of the same name
            fix_in = case.get("fix_input", {}).get(Path(file).name) if file else None
            if fix_in is not None:
                if not case.get("fixed"):
                    raise SystemExit(f"{name}: `fix_input` needs `fixed` (the C bug it corrects)")
                import os
                copy = "/tmp/difftest-fix-input" + os.path.abspath(file)
                os.makedirs(os.path.dirname(copy), exist_ok=True)
                Path(copy).write_bytes(Path(file).read_bytes() + fix_in.encode())
                rfile = copy
            ref, cand = expand(case["reference"], rfile), expand(case["candidate"], file)
            ref += expand(case.get("args", []), rfile) + argset
            cand += expand(case.get("args", []), file) + argset
            env = {k: v.format(**subst, logs="{logs}", lconf="{lconf}", file=file or "")
                   for k, v in case.get("env", {}).items()}
            sql = case.get("sql", False)
            argv0 = case.get("argv0")
            logfiles = case.get("logfiles", [])
            def setup():
                if case.get("setup"):
                    subprocess.run(["bash", "-ec", case["setup"].format(**subst, file=file or "")], check=True)
            if "replace" in case or logfiles:
                # each side its own {logs} and {lconf}, made just before it runs
                def side_cmd(cmd, side):
                    d = prepare_logs(side, a.conf, case.get("replace", []))
                    fill = lambda x: x.replace("{logs}", d).replace("{lconf}", d + "/difftest.conf")
                    return [fill(x) for x in cmd], {k: fill(v) for k, v in env.items()}, d
                rcmd, renv, rdir = side_cmd(expand_keep(case["reference"], rfile) + expand_keep(case.get("args", []), rfile), "ref")
                setup()
                r = run(rcmd, libs(rcmd), renv, sql, argv0)
                rlogs = read_logfiles(rdir, logfiles)
                ccmd, cenv, cdir = side_cmd(expand_keep(case["candidate"], file) + expand_keep(case.get("args", []), file), "cand")
                setup()
                c = run(ccmd, libs(ccmd), cenv, sql, argv0)
                clogs = read_logfiles(cdir, logfiles)
            else:
                setup()
                r = run(ref, libs(ref), env, sql, argv0)
                setup()
                c = run(cand, libs(cand), env, sql, argv0)
                rlogs = clogs = []
            if rfile != file:
                # the copy's path, where the reference names its file
                def back(v):
                    if isinstance(v, (bytes, str)):
                        a, b = (rfile, file) if isinstance(v, str) else (rfile.encode(), file.encode())
                        return v.replace(a, b)
                    return v
                r = tuple(back(v) for v in r)
            sort, with_err = case.get("sort", False), case.get("stderr", False)
            parts = [("exit code", [str(r[0])], [str(c[0])]),
                     ("stdout", normalize(r[1], sort), normalize(c[1], sort))]
            if with_err:
                parts.append(("stderr", normalize(r[2], sort), normalize(c[2], sort)))
            if sql:
                parts.append(("SQL", normalize(r[3], False), normalize(c[3], False)))
            if logfiles:
                parts.append(("log files", rlogs, clogs))
            # a C bug the Rust code fixes (`fixed`): the parts `expect` names
            # are the correct result, or C's with `fix_ref` substitutions
            expect, fix_ref = case.get("expect", {}), case.get("fix_ref", {})
            # a case run on several files may state the result per file
            # (its name: `[case.expect."transaction.conf"]`)
            if file:
                expect = expect.get(Path(file).name, expect)
                fix_ref = fix_ref.get(Path(file).name, fix_ref)
            if (expect or fix_ref) and not case.get("fixed"):
                raise SystemExit(f"{name}: `expect` and `fix_ref` need `fixed` (the C bug they correct)")
            keys = {"exit code": "exit", "stdout": "stdout", "stderr": "stderr", "SQL": "sql", "log files": "logfiles"}

            def corrected(what, x):
                key = keys.get(what)
                if key in expect:
                    v = expect[key]
                    return [str(e) for e in (v if isinstance(v, list) else [v])]
                if key in fix_ref:
                    out = []
                    for line in x:
                        orig = line
                        for pat, repl in fix_ref[key]:
                            line = re.sub(pat, repl, line)
                        # (a substitution may add lines: "\n" splits them;
                        # a line it empties is dropped)
                        if line == "" and orig != "":
                            continue
                        out.extend(line.split("\n"))
                    return sorted(out) if sort and key in ("stdout", "stderr") else out
                return x

            parts = [(what, corrected(what, x), y) for what, x, y in parts]
            # `normalize`: what differs between any two runs of a program
            # (its clock, its thread ids), on both sides
            if case.get("normalize"):
                def norm(lines):
                    out = []
                    for line in lines:
                        for pat, repl in case["normalize"]:
                            line = re.sub(pat, repl, line)
                        out.append(line)
                    return out
                parts = [(what, norm(x), norm(y)) for what, x, y in parts]
            bad = [(what, x, y) for what, x, y in parts if x != y]
            if not bad:
                if not a.quiet:
                    print(f"  PASS  {name}  ({len(parts[1][1])} lines)")
                continue
            failed.append(name)
            if a.dump_expect and case.get("fixed"):
                # the candidate's differing parts, as the case's `expect`
                # (after checking by hand that they are the correct result)
                keys = {"exit code": "exit", "stdout": "stdout", "stderr": "stderr", "SQL": "sql",
                        "log files": "logfiles"}
                print(f"#EXPECT {f} {ordinal[f]}")
                print(f'[case.expect."{Path(file).name}"]' if file else "[case.expect]")
                for what, x, y in bad:
                    print(f"{keys[what]} = " + json.dumps(y, ensure_ascii=False, indent=4).replace("\n]", ",\n]"))
                print("#END")
                continue
            print(f"  FAIL  {name}")
            for what, x, y in bad:
                print(f"        {what} differs:")
                for line in list(difflib.unified_diff(x, y, "reference", "candidate", lineterm="", n=1))[:40]:
                    print("        " + line)
    print(f"difftest: {total - len(failed)} of {total} cases identical")
    return 1 if failed or not total else 0


if __name__ == "__main__":
    sys.exit(main())
