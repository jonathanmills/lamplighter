# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""The desired state: lamplighter_webui.policies and policy_history.

Rows are the source of truth for editor-managed policies; the files are
rendered from them. Each row records the filesystem and Robinhood database
it was written for (the identity guard in reconcile.py), and a revision
that every change must name (two admins editing one policy: the second
save fails instead of silently overwriting the first).
"""

from __future__ import annotations

import contextlib
import json
from dataclasses import dataclass
from typing import Iterator, Protocol

from sqlalchemy import text
from sqlalchemy.engine import Engine
from sqlalchemy.exc import IntegrityError

LOCK_NAME = "lamplighter_webui_policy_files"


class Conflict(Exception):
    """The row changed (or appeared, or vanished) since the caller read it."""


@dataclass(frozen=True)
class StoredPolicy:
    id: str
    fs_name: str
    db_name: str
    doc: dict
    revision: int
    enabled: bool
    modified_at: int
    modified_by: str
    approved_doc: dict | None = None      # what a second person approved (destructive types)
    approved_revision: int | None = None
    approved_by: str | None = None
    approved_at: int | None = None
    schema_staged: bool = False           # an operator staged its schema change (maintenance)


class PolicyRepo(Protocol):
    def all(self) -> list[StoredPolicy]: ...
    def get(self, policy_id: str) -> StoredPolicy | None: ...
    def create(self, policy_id: str, doc: str, fs: str, db: str, user: str, text_after: str | None,
               action: str = "create", approved: bool = False) -> StoredPolicy: ...
    def update(self, policy_id: str, revision: int, doc: str, user: str,
               text_before: str | None, text_after: str | None, clear_approval: bool = False,
               reset_schema_staged: bool = False) -> StoredPolicy: ...
    def delete(self, policy_id: str, revision: int, user: str, text_before: str | None) -> None: ...
    def confirm_identity(self, fs: str, db: str, user: str) -> int: ...
    def approve(self, policy_id: str, revision: int, user: str, rendered: str | None) -> StoredPolicy: ...
    def revisions(self, policy_id: str) -> list[tuple[int, str, str, dict | None]]: ...
    def set_schema_staged(self, policy_id: str, staged: bool) -> None: ...
    def add_schema_drop(self, policy_id: str, user: str) -> None: ...
    def schema_drops(self) -> set[str]: ...
    def clear_schema_drop(self, policy_id: str) -> None: ...
    def history(self, policy_id: str, limit: int = 50) -> list[dict]: ...
    def lock(self, timeout: int = 0) -> contextlib.AbstractContextManager[bool]: ...


def _enabled(doc: str) -> bool:
    return bool(json.loads(doc).get("enabled", True))


_COLS = ("id, fs_name, db_name, doc, revision, enabled, UNIX_TIMESTAMP(modified_at), modified_by, "
         "approved_doc, approved_revision, approved_by, UNIX_TIMESTAMP(approved_at), schema_staged")


def _row(r) -> StoredPolicy:
    return StoredPolicy(r[0], r[1], r[2], json.loads(r[3]), int(r[4]), bool(r[5]), int(r[6]), r[7],
                        json.loads(r[8]) if r[8] is not None else None,
                        int(r[9]) if r[9] is not None else None, r[10],
                        int(r[11]) if r[11] is not None else None, bool(r[12]))


class SqlPolicyRepo:
    def __init__(self, engine: Engine):
        self.engine = engine

    def all(self) -> list[StoredPolicy]:
        with self.engine.connect() as c:
            return [_row(r) for r in c.execute(text(f"SELECT {_COLS} FROM policies ORDER BY id"))]

    def get(self, policy_id: str) -> StoredPolicy | None:
        with self.engine.connect() as c:
            r = c.execute(text(f"SELECT {_COLS} FROM policies WHERE id = :i"), {"i": policy_id}).first()
        return _row(r) if r else None

    def _history(self, c, policy_id, revision, action, user, doc_before, doc_after, text_before, text_after):
        c.execute(text("INSERT INTO policy_history (policy_id, revision, action, changed_by, doc_before, "
                       "doc_after, text_before, text_after) VALUES (:p, :r, :a, :u, :db, :da, :tb, :ta)"),
                  {"p": policy_id, "r": revision, "a": action, "u": user, "db": doc_before,
                   "da": doc_after, "tb": text_before, "ta": text_after})

    def create(self, policy_id, doc, fs, db, user, text_after, action="create", approved=False) -> StoredPolicy:
        # approved: an adopted file that needs no confirmation (never a
        # destructive one: reconcile adopts those as drafts)
        try:
            with self.engine.begin() as c:
                c.execute(text("INSERT INTO policies (id, fs_name, db_name, doc, revision, enabled, modified_by, "
                               "approved_doc, approved_revision, approved_by, approved_at) "
                               "VALUES (:i, :f, :d, :doc, 1, :e, :u, :ad, :ar, :ab, IF(:ar IS NULL, NULL, NOW()))"),
                          {"i": policy_id, "f": fs, "d": db, "doc": doc, "e": _enabled(doc), "u": user,
                           "ad": doc if approved else None, "ar": 1 if approved else None,
                           "ab": user if approved else None})
                self._history(c, policy_id, 1, action, user, None, doc, None, text_after)
        except IntegrityError as e:
            raise Conflict(f"policy {policy_id} already exists") from e
        return self.get(policy_id)

    def update(self, policy_id, revision, doc, user, text_before, text_after, clear_approval=False,
               reset_schema_staged=False) -> StoredPolicy:
        with self.engine.begin() as c:
            old = c.execute(text("SELECT doc, revision FROM policies WHERE id = :i FOR UPDATE"),
                            {"i": policy_id}).first()
            if old is None or int(old[1]) != revision:
                raise Conflict(f"policy {policy_id} was changed by someone else (revision "
                               f"{old[1] if old else 'deleted'}, you had {revision})")
            # clear_approval: in the same transaction, so a policy never ends
            # up out of force yet still approved
            extra = (", approved_doc = NULL, approved_revision = NULL, approved_by = NULL, approved_at = NULL"
                     if clear_approval else "")
            if reset_schema_staged:             # a staging belongs to the type it was made for
                extra += ", schema_staged = 0"
            c.execute(text("UPDATE policies SET doc = :doc, enabled = :e, revision = revision + 1, "
                           f"modified_by = :u{extra} WHERE id = :i"),
                      {"doc": doc, "e": _enabled(doc), "u": user, "i": policy_id})
            self._history(c, policy_id, revision + 1, "update", user, old[0], doc, text_before, text_after)
        return self.get(policy_id)

    def delete(self, policy_id, revision, user, text_before) -> None:
        with self.engine.begin() as c:
            old = c.execute(text("SELECT doc, revision FROM policies WHERE id = :i FOR UPDATE"),
                            {"i": policy_id}).first()
            if old is None or int(old[1]) != revision:
                raise Conflict(f"policy {policy_id} was changed by someone else")
            c.execute(text("DELETE FROM policies WHERE id = :i"), {"i": policy_id})
            self._history(c, policy_id, revision + 1, "delete", user, old[0], None, text_before, None)

    def confirm_identity(self, fs, db, user) -> int:
        """Operator confirmation: the rows belong to this filesystem and database."""
        with self.engine.begin() as c:
            rows = c.execute(text("SELECT id, revision FROM policies WHERE fs_name <> :f OR db_name <> :d "
                                  "FOR UPDATE"), {"f": fs, "d": db}).all()
            for pid, rev in rows:
                c.execute(text("UPDATE policies SET fs_name = :f, db_name = :d WHERE id = :i"),
                          {"f": fs, "d": db, "i": pid})
                self._history(c, pid, int(rev), "confirm-identity", user, None, None, None, None)
        return len(rows)

    def approve(self, policy_id, revision, user, rendered) -> StoredPolicy:
        """The second person's approval of exactly ``revision``."""
        with self.engine.begin() as c:
            row = c.execute(text("SELECT doc, revision, approved_doc FROM policies WHERE id = :i FOR UPDATE"),
                            {"i": policy_id}).first()
            if row is None or int(row[1]) != revision:
                raise Conflict(f"policy {policy_id} changed since you read it (now revision "
                               f"{row[1] if row else 'deleted'}, you approved {revision})")
            # modified_at is kept: an approval is not an edit
            c.execute(text("UPDATE policies SET approved_doc = doc, approved_revision = revision, "
                           "approved_by = :u, approved_at = NOW(), modified_at = modified_at WHERE id = :i"),
                      {"u": user, "i": policy_id})
            self._history(c, policy_id, revision, "approve", user, row[2], row[0], None, rendered)
        return self.get(policy_id)

    def add_schema_drop(self, policy_id, user) -> None:
        with self.engine.begin() as c:
            c.execute(text("REPLACE INTO policy_schema_drops (policy_id, confirmed_by) VALUES (:p, :u)"),
                      {"p": policy_id, "u": user})

    def schema_drops(self) -> set[str]:
        with self.engine.connect() as c:
            return {r[0] for r in c.execute(text("SELECT policy_id FROM policy_schema_drops"))}

    def clear_schema_drop(self, policy_id) -> None:
        with self.engine.begin() as c:
            c.execute(text("DELETE FROM policy_schema_drops WHERE policy_id = :p"), {"p": policy_id})

    def set_schema_staged(self, policy_id, staged) -> None:
        with self.engine.begin() as c:
            c.execute(text("UPDATE policies SET schema_staged = :s, modified_at = modified_at WHERE id = :i"),
                      {"s": 1 if staged else 0, "i": policy_id})

    def revisions(self, policy_id) -> list[tuple[int, str, str, dict | None]]:
        """(revision, action, by, document after) per change and approval,
        newest first: the whole history (the two-person check must reach the
        last approval or the creation, however long the draft)."""
        with self.engine.connect() as c:
            rows = c.execute(text("SELECT revision, action, changed_by, doc_after FROM policy_history "
                                  "WHERE policy_id = :p AND action IN ('create', 'update', 'adopt', 'approve') "
                                  "ORDER BY id DESC"), {"p": policy_id}).all()
        return [(int(r[0]), r[1], r[2], json.loads(r[3]) if r[3] else None) for r in rows]

    def history(self, policy_id, limit=50) -> list[dict]:
        with self.engine.connect() as c:
            rows = c.execute(text("SELECT revision, action, UNIX_TIMESTAMP(changed_at), changed_by, "
                                  "text_before, text_after FROM policy_history WHERE policy_id = :p "
                                  "ORDER BY id DESC LIMIT :n"), {"p": policy_id, "n": limit}).all()
        return [{"revision": int(r[0]), "action": r[1], "at": int(r[2]), "by": r[3],
                 "text_before": r[4], "text_after": r[5]} for r in rows]

    @contextlib.contextmanager
    def lock(self, timeout: int = 0) -> Iterator[bool]:
        """The advisory lock serializing every write to the managed directory."""
        with self.engine.connect() as c:
            got = c.execute(text("SELECT GET_LOCK(:n, :t)"), {"n": LOCK_NAME, "t": timeout}).scalar()
            try:
                yield got == 1
            finally:
                if got == 1:
                    c.execute(text("SELECT RELEASE_LOCK(:n)"), {"n": LOCK_NAME})
