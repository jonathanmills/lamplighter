# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Tier 2 validation: the core's own parser decides.

validate(files) -> CheckResult. ``files`` is the complete managed
directory as it would be after a change (index.conf plus one file per
policy). It is checked in the context of the site's full hand-written
config, so references to its fileclasses, and clashes with its policies,
are caught.

v1 runs ``lamplighter -f <copy> --test-syntax`` (it parses everything and
exits; it does not connect to the database). The spike on 2026-12-05
(doc/policy-editor.md, "Syntax checker") found:

- exit 0 and "has been read successfully" when the config is accepted;
  exit 1 with "Error reading configuration file ..." otherwise; other
  exit codes for scanner failures (e.g. 2 for %include of a directory);
- an unknown parameter is only a WARNING (exit 0): treated as an error;
- lexer errors name the file and line; policy errors give only a line;
- it opens the ListManager password_file, and fails if it cannot.

So the checker builds a scratch copy: the managed files, and a copy of the
main config in which exactly two things are redirected: the %include of the
managed index (to the scratch copy) and password_file (to an empty dummy,
so the web UI never needs Robinhood's database password). Relative
%include names in the main config are made absolute, as the copy lives
elsewhere. The site's other files are read in place. Nothing is ever
written outside the scratch directory.

The checker is run with an argument list (never a shell), a minimal
environment, a timeout, and as the (unprivileged) web UI user.
"""

from __future__ import annotations

import os
import re
import subprocess
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Protocol

from .render import INDEX_NAME


@dataclass(frozen=True)
class CheckError:
    message: str
    file: str | None = None    # managed file name (e.g. "scratch_log.conf"), or a site path
    line: int | None = None


@dataclass(frozen=True)
class CheckResult:
    ok: bool
    errors: tuple[CheckError, ...] = ()
    output: str = ""           # the checker's full output, for the admin
    available: bool = True     # False: no checker could run (Tier 2 unavailable)


class SyntaxChecker(Protocol):
    def validate(self, files: dict[str, str]) -> CheckResult: ...


class CheckerUnavailable(Exception):
    pass


_INCLUDE = re.compile(r'^(?P<pre>\s*%include\s+")(?P<path>[^"]*)(?P<post>".*)$')
_PASSWORD_FILE = re.compile(r"^(?P<pre>\s*password_file\s*=\s*)(?P<val>[^;#]*?)(?P<post>\s*;.*)$")
_IN_FILE_LINE = re.compile(r'in "(?P<file>[^"]+)", line (?P<line>\d+)')
_LINE_IN_FILE = re.compile(r"line (?P<line>\d+) in '(?P<file>[^']+)'")
_LINE = re.compile(r"\bline (?P<line>\d+)\b")
_WARNING = re.compile(r"\bWARNING:\s*(?P<msg>.*)$")
_LOG_PREFIX = re.compile(r"^\d{4}/\d\d/\d\d \d\d:\d\d:\d\d \[[^]]*\] [^|]*\| ")


def prepare_main_config(text: str, config_dir: str, managed_index: str, scratch_index: str,
                        dummy_password: str) -> tuple[str, int]:
    """The scratch copy of the main config. Returns (text, index includes found)."""
    out, found = [], 0
    for line in text.splitlines():
        m = _INCLUDE.match(line)
        if m:
            path = m.group("path")
            if path.startswith("$"):
                pass                               # environment variable: left alone
            elif os.path.normpath(os.path.join(config_dir, path)) == os.path.normpath(managed_index):
                line, found = m.group("pre") + scratch_index + m.group("post"), found + 1
            elif not path.startswith("/"):
                line = m.group("pre") + os.path.join(config_dir, path) + m.group("post")
        else:
            m = _PASSWORD_FILE.match(line)
            if m:
                line = m.group("pre") + dummy_password + m.group("post")
        out.append(line)
    return "\n".join(out) + "\n", found


def parse_output(output: str, rc: int, scratch: str, managed_dir: str) -> tuple[CheckError, ...]:
    """Errors from the checker's output (warnings count as errors)."""
    def where(msg: str) -> tuple[str | None, int | None]:
        m = _IN_FILE_LINE.search(msg) or _LINE_IN_FILE.search(msg)
        if m:
            f = m.group("file")
            if f.startswith(scratch + "/policies.d/"):
                f = f[len(scratch) + len("/policies.d/"):]
            elif f.startswith(scratch):
                f = None                           # the main config copy
            return f, int(m.group("line"))
        m = _LINE.search(msg)
        return None, (int(m.group("line")) if m else None)

    def clean(msg: str) -> str:
        msg = re.sub(r"^Error \d+ reading [a-z ]+configuration:\s*", "", msg)
        msg = msg.replace(scratch + "/policies.d", managed_dir)
        return msg.replace(scratch + "/main.conf", "<main config>").strip()

    errors: list[CheckError] = []
    fatal = False
    lines = output.splitlines()
    for i, raw in enumerate(lines):
        line = _LOG_PREFIX.sub("", raw)
        w = _WARNING.search(line)
        if w:
            f, n = where(w.group("msg"))
            errors.append(CheckError(clean(w.group("msg")), f, n))
        elif line.startswith("Error reading configuration file"):
            # the message may go on over the following lines
            msg = " ".join([line.split(": ", 1)[-1]] + [x for x in lines[i + 1:] if x.strip()])
            f, n = where(msg)
            errors.append(CheckError(clean(msg), f, n))
            fatal = True
            break
    if rc != 0 and not fatal:
        errors.append(CheckError(clean(output.strip().splitlines()[-1]) if output.strip()
                                 else f"the syntax checker failed (exit {rc})"))
    return tuple(errors)


@dataclass
class CoreSyntaxChecker:
    binary: str                    # /usr/sbin/lamplighter
    main_config: str               # the site's hand-written config for this filesystem
    managed_dir: str               # /var/lib/lamplighter/policies.d
    timeout: float = 30.0
    extra_env: dict[str, str] = field(default_factory=dict)
    scratch_parent: str | None = None

    def validate(self, files: dict[str, str]) -> CheckResult:
        if not os.access(self.binary, os.X_OK):
            return CheckResult(False, (CheckError(f"syntax checker {self.binary} not found"),),
                               available=False)
        try:
            main = Path(self.main_config).read_text(encoding="utf-8")
        except OSError as e:
            return CheckResult(False, (CheckError(f"cannot read {self.main_config}: {e.strerror}"),),
                               available=False)
        with tempfile.TemporaryDirectory(prefix="lamplighter-pe-", dir=self.scratch_parent) as scratch:
            pdir = Path(scratch, "policies.d")
            pdir.mkdir()
            for name, text in files.items():
                if "/" in name or name.startswith("."):
                    raise ValueError(f"bad managed file name {name!r}")
                Path(pdir, name).write_text(text, encoding="utf-8")
            dummy = Path(scratch, "dummy-password")
            dummy.write_text("x\n", encoding="utf-8")
            text, found = prepare_main_config(
                main, os.path.dirname(os.path.abspath(self.main_config)),
                os.path.join(self.managed_dir, INDEX_NAME), str(pdir / INDEX_NAME), str(dummy))
            if found == 0:
                return CheckResult(False, (CheckError(
                    f'{self.main_config} has no line %include "{os.path.join(self.managed_dir, INDEX_NAME)}": '
                    "add it so the core reads the editor's policies"),), available=False)
            Path(scratch, "main.conf").write_text(text, encoding="utf-8")
            env = {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "LANG": "C", "LC_ALL": "C", **self.extra_env}
            try:
                p = subprocess.run([self.binary, "-f", str(Path(scratch, "main.conf")), "--test-syntax"],
                                   cwd=scratch, env=env, stdin=subprocess.DEVNULL, capture_output=True,
                                   text=True, timeout=self.timeout, check=False)
            except subprocess.TimeoutExpired:
                return CheckResult(False, (CheckError(f"the syntax checker took longer than {self.timeout:g}s"),),
                                   available=False)
            output = (p.stdout + p.stderr).strip()
            errors = parse_output(output, p.returncode, scratch, self.managed_dir)
            ok = p.returncode == 0 and not errors and "has been read successfully" in output
            if not ok and not errors:
                errors = (CheckError(f"unexpected checker output (exit {p.returncode})"),)
            return CheckResult(ok, errors, output.replace(scratch + "/policies.d", self.managed_dir)
                               .replace(scratch + "/main.conf", "<main config>"))


@dataclass
class UnavailableChecker:
    """Used when the editor has no checker configured: nothing may be written."""
    reason: str = "no syntax checker configured"

    def validate(self, files: dict[str, str]) -> CheckResult:
        return CheckResult(False, (CheckError(self.reason),), available=False)
