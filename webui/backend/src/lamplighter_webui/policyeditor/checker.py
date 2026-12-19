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

So the checker builds a scratch copy: the managed files, and copies of the
site's config and every file it includes, in which exactly two things are
redirected: the %include of the managed index (to the candidate set) and
every password_file (to an empty dummy, so the web UI never needs
Robinhood's database password, wherever the ListManager block lives).
Nothing is ever written outside the scratch directory, and at most two
checker processes run at once.

The checker is run with an argument list (never a shell), a minimal
environment, a timeout, and as the (unprivileged) web UI user.

list_policies() runs ``--list-policies`` on the same kind of copy, with an
empty managed index: the policies the site wrote itself (listing.py).
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import tempfile
import threading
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


@dataclass(frozen=True)
class ListResult:
    """The engine's listing of the site's own configuration (its JSON, with
    the site's paths), or why there is none."""
    listing: dict | None
    errors: tuple[CheckError, ...] = ()
    warnings: tuple[CheckError, ...] = ()


class SyntaxChecker(Protocol):
    def validate(self, files: dict[str, str]) -> CheckResult: ...

    def list_policies(self) -> ListResult: ...


class CheckerUnavailable(Exception):
    pass


_INCLUDE = re.compile(r'^(?P<pre>\s*%include\s+")(?P<path>[^"]*)(?P<post>".*)$')
_PASSWORD_FILE = re.compile(r"^(?P<pre>\s*password_file\s*=\s*)(?P<val>[^;#]*?)(?P<post>\s*;.*)$")
_IN_FILE_LINE = re.compile(r'in "(?P<file>[^"]+)", line (?P<line>\d+)')
_LINE_IN_FILE = re.compile(r"line (?P<line>\d+) in '(?P<file>[^']+)'")
_LINE = re.compile(r"\bline (?P<line>\d+)\b")
_WARNING = re.compile(r"\bWARNING:\s*(?P<msg>.*)$")
_LOG_PREFIX = re.compile(r"^\d{4}/\d\d/\d\d \d\d:\d\d:\d\d \[[^]]*\] [^|]*\| ")


MAX_INCLUDE_DEPTH = 10          # the core's own limit (conf_lex.l)
MAX_SITE_FILES = 200


def _rewrite(line: str, base_dir: str, include, dummy_password: str) -> str:
    """One line of a site config file in the scratch copy."""
    m = _INCLUDE.match(line)
    if m:
        path = m.group("path")
        if path.startswith("$"):
            return line                            # environment variable: left alone
        target = os.path.normpath(path if path.startswith("/") else os.path.join(base_dir, path))
        return m.group("pre") + include(target) + m.group("post")
    m = _PASSWORD_FILE.match(line)
    if m:
        return m.group("pre") + dummy_password + m.group("post")
    return line


def copy_site_config(main_config: str, scratch: str, managed_index: str, scratch_index: str,
                     dummy_password: str) -> tuple[str, int, dict[str, str]]:
    """Copy the site's config, and every file it includes, into ``scratch``.

    In the copies, the %include of the managed index points at the
    candidate set, every password_file at an empty dummy (wherever the
    ListManager block lives), and every other %include at the copy of its
    file. Relative names resolve against the including file, as in the
    core. A file that cannot be read is left included by its own path, so
    the core reports it. Returns (copy of the main config, managed index
    includes found, copy path -> original path).
    """
    site = os.path.join(scratch, "site")
    os.makedirs(site, exist_ok=True)
    managed_index = os.path.normpath(managed_index)
    originals: dict[str, str] = {}
    found = 0

    def copy(path: str, depth: int) -> str:
        nonlocal found
        if depth > MAX_INCLUDE_DEPTH or len(originals) >= MAX_SITE_FILES:
            return path                            # the core reports nesting itself
        try:
            text = Path(path).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            return path
        dest = os.path.join(scratch, "main.conf") if depth == 0 else \
            os.path.join(site, f"{len(originals)}-{os.path.basename(path)}")
        originals[dest] = path

        def include(target: str) -> str:
            nonlocal found
            if target == managed_index:
                found += 1
                return scratch_index
            return copy(target, depth + 1)

        base = os.path.dirname(path)
        Path(dest).write_text("\n".join(_rewrite(line, base, include, dummy_password)
                                        for line in text.splitlines()) + "\n", encoding="utf-8")
        return dest

    main_copy = copy(os.path.abspath(main_config), 0)
    return main_copy, found, originals


def site_uses_manager(main_config: str, managed_dir: str, manager: str) -> bool | None:
    """Whether the site's own configuration (the main file and everything it
    includes, but not the editor's managed directory) defines a policy with
    this status manager. None if it cannot be read: the caller then assumes
    it might not (and asks for confirmation)."""
    pattern = re.compile(rf"^\s*status_manager\s*=\s*{re.escape(manager)}\b", re.M)
    managed = os.path.normpath(managed_dir)
    seen: set[str] = set()

    def walk(path: str, depth: int) -> bool | None:
        if depth > MAX_INCLUDE_DEPTH or path in seen or len(seen) >= MAX_SITE_FILES:
            return False
        seen.add(path)
        try:
            text = Path(path).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            return None
        if pattern.search(text):
            return True
        unknown = False
        for line in text.splitlines():
            m = _INCLUDE.match(line)
            if not m or m.group("path").startswith("$"):
                continue
            target = os.path.normpath(m.group("path") if m.group("path").startswith("/")
                                      else os.path.join(os.path.dirname(path), m.group("path")))
            if os.path.dirname(target) == managed:
                continue                            # the editor's own files are counted elsewhere
            r = walk(target, depth + 1)
            if r:
                return True
            unknown = unknown or r is None
        return None if unknown else False

    return walk(os.path.abspath(main_config), 0)


def parse_output(output: str, rc: int, scratch: str, managed_dir: str,
                 originals: dict[str, str] | None = None) -> tuple[CheckError, ...]:
    """Errors from the checker's output (warnings count as errors)."""
    originals = originals or {}
    def where(msg: str) -> tuple[str | None, int | None]:
        m = _IN_FILE_LINE.search(msg) or _LINE_IN_FILE.search(msg)
        if m:
            f = m.group("file")
            if f.startswith(scratch + "/policies.d/"):
                f = f[len(scratch) + len("/policies.d/"):]
            elif f in originals:
                f = originals[f]                   # a site config file
            elif f.startswith(scratch):
                f = None
            return f, int(m.group("line"))
        m = _LINE.search(msg)
        return None, (int(m.group("line")) if m else None)

    def clean(msg: str) -> str:
        msg = re.sub(r"^Error \d+ reading [a-z ]+configuration:\s*", "", msg)
        return _unscratch(msg, scratch, managed_dir, originals).strip()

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


def _unscratch(text: str, scratch: str, managed_dir: str, originals: dict[str, str]) -> str:
    """Scratch paths in checker output back to the site's own paths."""
    for dest in sorted(originals, key=len, reverse=True):
        text = text.replace(dest, originals[dest])
    return text.replace(scratch + "/policies.d", managed_dir)


# At most this many checker processes at once, process-wide: a slow or
# hanging checker (e.g. an %include on a stalled mount) must not pile up.
_RUNS = threading.BoundedSemaphore(2)


@dataclass
class CoreSyntaxChecker:
    binary: str                    # /usr/sbin/lamplighter
    main_config: str               # the site's hand-written config for this filesystem
    managed_dir: str               # /var/lib/lamplighter/policies.d
    timeout: float = 30.0
    extra_env: dict[str, str] = field(default_factory=dict)
    scratch_parent: str | None = None

    def site_uses_manager(self, manager: str) -> bool | None:
        return site_uses_manager(self.main_config, self.managed_dir, manager)

    def _blocked(self) -> CheckResult | None:
        """Why the engine cannot be run at all, if it cannot."""
        if not os.access(self.binary, os.X_OK):
            return CheckResult(False, (CheckError(f"syntax checker {self.binary} not found"),),
                               available=False)
        if not os.access(self.main_config, os.R_OK):
            return CheckResult(False, (CheckError(f"cannot read {self.main_config}"),), available=False)
        return None

    def validate(self, files: dict[str, str]) -> CheckResult:
        if (blocked := self._blocked()) is not None:
            return blocked
        if not _RUNS.acquire(timeout=self.timeout):
            return CheckResult(False, (CheckError("the syntax checker is busy; try again"),), available=False)
        try:
            return self._run(files)
        finally:
            _RUNS.release()

    def list_policies(self) -> ListResult:
        """The policies in the site's own files (not the editor's)."""
        if (blocked := self._blocked()) is not None:
            return ListResult(None, blocked.errors)
        if not _RUNS.acquire(timeout=self.timeout):
            return ListResult(None, (CheckError("the syntax checker is busy; try again"),))
        try:
            with tempfile.TemporaryDirectory(prefix="lamplighter-pe-", dir=self.scratch_parent) as scratch:
                return self._list(scratch)
        finally:
            _RUNS.release()

    def _list(self, scratch: str) -> ListResult:
        # (a site whose configuration does not include the index yet is
        # listed too)
        p, _, originals = self._engine(scratch, {INDEX_NAME: ""}, "--list-policies")
        if isinstance(p, CheckResult):
            return ListResult(None, p.errors)
        # warnings (an unknown parameter) are in what the engine logs
        found = parse_output((p.stderr if p.returncode == 0 else p.stdout + p.stderr).strip(), p.returncode,
                             scratch, self.managed_dir, originals)
        if p.returncode != 0:
            return ListResult(None, found)
        try:
            listing = json.loads(p.stdout)
        except ValueError:
            return ListResult(None, (CheckError("unexpected output from the engine's --list-policies"),))
        _site_paths(listing, scratch, originals)
        return ListResult(listing, warnings=found)

    def _engine(self, scratch: str, files: dict[str, str], option: str) \
            -> tuple[subprocess.CompletedProcess | CheckResult, int, dict[str, str]]:
        """Run the engine with ``option`` on the scratch copy: its result (or
        why it could not run), the includes of the managed index found, and
        the copies' original paths."""
        index = os.path.join(self.managed_dir, INDEX_NAME)
        pdir = Path(scratch, "policies.d")
        pdir.mkdir()
        for name, text in files.items():
            if "/" in name or name.startswith("."):
                raise ValueError(f"bad managed file name {name!r}")
            Path(pdir, name).write_text(text, encoding="utf-8")
        dummy = Path(scratch, "dummy-password")
        dummy.write_text("x\n", encoding="utf-8")
        main_copy, found, originals = copy_site_config(
            self.main_config, scratch, index, str(pdir / INDEX_NAME), str(dummy))
        env = {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "LANG": "C", "LC_ALL": "C", **self.extra_env}
        try:
            p = subprocess.run([self.binary, "-f", main_copy, option],
                               cwd=scratch, env=env, stdin=subprocess.DEVNULL, capture_output=True,
                               encoding="utf-8", errors="replace", timeout=self.timeout, check=False)
        except subprocess.TimeoutExpired:
            return (CheckResult(False, (CheckError(f"the syntax checker took longer than {self.timeout:g}s"),),
                                available=False), found, originals)
        output = (p.stdout + p.stderr).strip()
        if p.returncode in (126, 127) or "error while loading shared libraries" in output:
            # the checker could not even start (missing library, not
            # executable): that says nothing about the policy
            return (CheckResult(False, (CheckError(f"the syntax checker cannot run: {output[-300:]}"),),
                                output, available=False), found, originals)
        return p, found, originals

    def _run(self, files: dict[str, str]) -> CheckResult:
        with tempfile.TemporaryDirectory(prefix="lamplighter-pe-", dir=self.scratch_parent) as scratch:
            p, found, originals = self._engine(scratch, files, "--test-syntax")
            if found == 0:
                index = os.path.join(self.managed_dir, INDEX_NAME)
                return CheckResult(False, (CheckError(
                    f'neither {self.main_config} nor a file it includes has the line %include "{index}": '
                    "add it so the core reads the editor's policies"),), available=False)
            if isinstance(p, CheckResult):
                return p
            output = (p.stdout + p.stderr).strip()
            errors = parse_output(output, p.returncode, scratch, self.managed_dir, originals)
            ok = p.returncode == 0 and not errors and "has been read successfully" in output
            if not ok and not errors:
                errors = (CheckError(f"unexpected checker output (exit {p.returncode})"),)
            return CheckResult(ok, errors, _unscratch(output, scratch, self.managed_dir, originals))


def _site_paths(listing, scratch: str, originals: dict[str, str]) -> None:
    """Every {"file", "line"} of a listing, in place: the site's own path."""
    if isinstance(listing, list):
        for x in listing:
            _site_paths(x, scratch, originals)
    elif isinstance(listing, dict):
        at = listing.get("at")
        if isinstance(at, dict) and isinstance(at.get("file"), str):
            f = originals.get(at["file"], at["file"])
            at["file"] = None if f.startswith(scratch) else f
        for x in listing.values():
            _site_paths(x, scratch, originals)


@dataclass
class UnavailableChecker:
    """Used when the editor has no checker configured: nothing may be written."""
    reason: str = "no syntax checker configured"

    def validate(self, files: dict[str, str]) -> CheckResult:
        return CheckResult(False, (CheckError(self.reason),), available=False)

    def list_policies(self) -> ListResult:
        return ListResult(None, (CheckError(self.reason),))
