# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""The managed directory (/var/lib/lamplighter/policies.d) and its
history and quarantine directories.

Every file operation goes through here:
- names are checked against one pattern (no '/', no '..', no dot files)
  and every path is confirmed to sit directly in its directory;
- symbolic links are never followed (O_NOFOLLOW; lstat);
- writes go to a temp file in the same directory, are fsynced, then
  renamed over the target, and the directory is fsynced: a file being
  replaced is never missing, even for a moment;
- a file is never deleted: before it is replaced it is copied to the
  history directory (or quarantine), and a file that is removed is moved
  there, under a name carrying a UTC timestamp and the reason.
"""

from __future__ import annotations

import os
import re
import stat
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

from .render import INDEX_NAME

FILE_RE = re.compile(r"^[a-z][a-z0-9_]{0,39}\.conf$")
_MAX_FILE = 1 << 20


class UnsafePath(Exception):
    pass


def _check_name(name: str) -> str:
    if not FILE_RE.fullmatch(name):
        raise UnsafePath(f"refusing file name {name!r}")
    return name


@dataclass
class ManagedDir:
    root: Path
    history: Path
    quarantine: Path
    file_mode: int = 0o644

    @classmethod
    def at(cls, root: str, history: str, quarantine: str) -> "ManagedDir":
        return cls(Path(root), Path(history), Path(quarantine))

    def _path(self, d: Path, name: str) -> Path:
        p = d / _check_name(name)
        if p.parent != d:
            raise UnsafePath(f"refusing path {p}")
        return p

    def ensure(self) -> None:
        for d, mode in ((self.root, 0o755), (self.history, 0o750), (self.quarantine, 0o750)):
            if not d.exists():
                d.mkdir(parents=True)
                os.chmod(d, mode)        # explicit: the service runs with UMask=0077
            st = os.lstat(d)
            if not stat.S_ISDIR(st.st_mode):
                raise UnsafePath(f"{d} is not a directory")

    def listing(self) -> tuple[dict[str, str], list[str]]:
        """(managed files: name -> text, other entries' names).

        Other entries (wrong names, links, directories, unreadable or huge
        files) are never read; reconcile quarantines them.
        """
        files: dict[str, str] = {}
        other: list[str] = []
        if not self.root.is_dir():
            return files, other
        for entry in sorted(os.listdir(self.root)):
            if not FILE_RE.fullmatch(entry):
                other.append(entry)
                continue
            text = self.read(entry)
            if text is None:
                other.append(entry)
            else:
                files[entry] = text
        return files, other

    def read(self, name: str) -> str | None:
        """A managed file's text; None if missing or not a plain, small, UTF-8 file."""
        p = self._path(self.root, name)
        try:
            fd = os.open(p, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        except OSError:
            return None
        try:
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode) or st.st_size > _MAX_FILE:
                return None
            with os.fdopen(fd, "rb", closefd=False) as fh:
                data = fh.read(_MAX_FILE + 1)
        finally:
            os.close(fd)
        try:
            return data.decode("utf-8")
        except UnicodeDecodeError:
            return None

    def write(self, name: str, text: str) -> None:
        """Atomically replace (or create) a managed file."""
        target = self._path(self.root, name)
        fd, tmp = tempfile.mkstemp(prefix=".tmp-", dir=self.root)
        try:
            with os.fdopen(fd, "wb") as fh:
                fh.write(text.encode("utf-8"))
                fh.flush()
                os.fchmod(fh.fileno(), self.file_mode)
                os.fsync(fh.fileno())
            os.rename(tmp, target)
        except BaseException:
            try:
                os.unlink(tmp)
            except OSError:
                pass
            raise
        self._sync_dir(self.root)

    def move_aside(self, name: str, to: str, reason: str) -> Path:
        """Move an entry of the managed dir to history or quarantine."""
        dest_dir = {"history": self.history, "quarantine": self.quarantine}[to]
        if not re.fullmatch(r"[a-z-]{1,32}", reason):
            raise ValueError("bad reason")
        # Entries with unsafe names are quarantined too: only the name
        # given by listing() is used, and only as a final path component.
        if "/" in name or name in (".", "..") or "\0" in name:
            raise UnsafePath(f"refusing name {name!r}")
        src = self.root / name
        dest = self._dest(dest_dir, name, reason)
        os.rename(src, dest)
        self._sync_dir(self.root)
        self._sync_dir(dest_dir)
        return dest

    def backup(self, name: str, to: str, reason: str) -> Path:
        """Keep a copy of an entry before it is replaced (atomically) by write().

        The entry stays in place, so a failed write leaves the old file, never
        a gap. A regular file is copied byte for byte; a symbolic link is
        recreated (never followed). Anything else raises UnsafePath: the
        caller moves it aside instead.
        """
        dest_dir = {"history": self.history, "quarantine": self.quarantine}[to]
        if not re.fullmatch(r"[a-z-]{1,32}", reason):
            raise ValueError("bad reason")
        src = self._path(self.root, name)
        st = os.lstat(src)
        dest = self._dest(dest_dir, name, reason)
        if stat.S_ISLNK(st.st_mode):
            os.symlink(os.readlink(src), dest)
        elif stat.S_ISREG(st.st_mode):
            fd = os.open(src, os.O_RDONLY | os.O_NOFOLLOW)
            try:
                out = os.open(dest, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o640)
                try:
                    while chunk := os.read(fd, 1 << 20):
                        os.write(out, chunk)
                    os.fsync(out)
                finally:
                    os.close(out)
            finally:
                os.close(fd)
        else:
            raise UnsafePath(f"{src} is neither a file nor a link")
        self._sync_dir(dest_dir)
        return dest

    def _dest(self, dest_dir: Path, name: str, reason: str) -> Path:
        stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
        safe = re.sub(r"[^A-Za-z0-9_.-]", "_", name)[:80]
        dest = dest_dir / f"{safe}.{stamp}.{reason}"
        n = 1
        while os.path.lexists(dest):
            n += 1
            dest = dest_dir / f"{safe}.{stamp}.{reason}.{n}"
        return dest

    def exists(self, name: str) -> bool:
        return os.path.lexists(self._path(self.root, name))

    @staticmethod
    def _sync_dir(d: Path) -> None:
        fd = os.open(d, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


def policy_file(policy_id: str) -> str:
    return f"{policy_id}.conf"


assert FILE_RE.fullmatch(INDEX_NAME)
