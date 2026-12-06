# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Saving policies, and keeping the managed directory equal to the table.

The rules (doc/policy-editor.md, "State and reconciliation"):

1. Every write to the managed directory holds one advisory lock, so two
   web UI instances never race.
2. Identity guard: if any row was written for another filesystem or
   Robinhood database (e.g. a restored copy), nothing is written until an
   operator confirms.
3. Each stored policy is rendered and validated (schema, then the core's
   parser in the context of the full include set).
4. A missing file is regenerated.
5. A file that differs from its rendered text is moved to the history
   directory and rewritten: the table wins.
6. A file with no row is moved to quarantine, never deleted.
7. A stored policy that fails validation is NOT written (its file, if any,
   is moved to history and dropped from the index); it is flagged and
   start-up continues. A missing policy is safe; a wrong one is not.
8. Editor-written files with no row (first run, or rows lost to a
   restore): nothing is touched until an operator adopts them.

Writes happen only in "apply" mode, which needs policy_editor.write_enabled.
Otherwise the same plan is computed and returned as a report ("would
regenerate X, would quarantine Y"). A running daemon does not reload
policies on SIGHUP (reload_policies() is a TODO in the core), so any
change reports that a restart of lamplighter@<fs> is needed.
"""

from __future__ import annotations

import contextlib
import logging
import re
import threading
import time
from dataclasses import asdict, dataclass, field
from typing import Callable

from pydantic import ValidationError

from .checker import CheckError, CheckResult, SyntaxChecker
from .managed import ManagedDir, UnsafePath, policy_file
from .render import INDEX_NAME, canonical_json, embedded_doc, render, render_definition, render_index
from . import approval
from .schema import PolicyDoc
from .state import Conflict, PolicyRepo

log = logging.getLogger("lamplighter_webui.policyeditor")
LOCK_WAIT = 5        # seconds; below the store connection's 10 s read timeout


@dataclass(frozen=True)
class Identity:
    fs_name: str
    db_name: str


@dataclass
class Action:
    kind: str          # write | replace | remove | quarantine | adopt | write-index
    target: str        # file name in the managed directory
    reason: str        # missing | diverged | orphan | disabled | invalid | unexpected | adopted | ...
    done: bool = False
    error: str | None = None
    moved_to: str | None = None


@dataclass
class Report:
    mode: str                                   # report | apply
    at: float = field(default_factory=time.time)
    status: str = "ok"                          # ok | locked | identity-mismatch | adopt-pending | checker-unavailable | check-failed | error
    message: str = ""
    actions: list[Action] = field(default_factory=list)
    invalid: dict[str, list[str]] = field(default_factory=dict)   # policy id -> reasons
    identity_mismatch: list[dict] = field(default_factory=list)
    adoptable: list[str] = field(default_factory=list)
    restart_required: bool = False
    pruned: list[str] = field(default_factory=list)    # history copies past retention (pruned, or would be)
    pending: dict[str, int | None] = field(default_factory=dict)   # awaiting approval -> approved revision in force
    schema: dict[str, str] = field(default_factory=dict)           # schema-changing policies -> ready|staged|pending
    protected: list[str] = field(default_factory=list)             # files kept: they define existing columns

    def as_dict(self) -> dict:
        return asdict(self)


def _errors_text(errors) -> list[str]:
    return [(f"line {e.line}: " if e.line else "") + e.message for e in errors]


def parse_doc(raw: dict) -> PolicyDoc:
    return PolicyDoc.model_validate(raw)


def schema_errors(e: ValidationError) -> list[dict]:
    """Pydantic errors as {field, message}, for the form."""
    out = []
    for err in e.errors(include_url=False):
        # drop union tags and validator wrappers: keep the document's own path
        parts = [p for i, p in enumerate(err["loc"])
                 if not (isinstance(p, str) and (p.startswith("function-")
                                                 or (p in ("cond", "group") and i and isinstance(err["loc"][i - 1], int))))]
        loc = "".join(f"[{p}]" if isinstance(p, int) else (f".{p}" if i else str(p))
                      for i, p in enumerate(parts))
        msg = err["msg"].removeprefix("Value error, ")
        out.append({"field": loc or None, "message": msg})
    return out


class Editor:
    """Everything that reads or changes editor-managed policies."""

    def __init__(self, repo: PolicyRepo, managed: ManagedDir, checker: SyntaxChecker,
                 identity: Identity, write_enabled: bool = False,
                 history_keep_days: int = 90, history_keep_min: int = 5,
                 schema_probe: Callable[[], set[str]] | None = None,
                 approval_rules: "approval.Rules | None" = None):
        self.repo = repo
        self.approval_rules = approval_rules or approval.Rules()
        self.managed = managed
        self.checker = checker
        self.identity = identity
        self.write_enabled = write_enabled
        self.history_keep_days = history_keep_days
        self.history_keep_min = history_keep_min
        # ENTRIES' column names in Robinhood's database (read only): which
        # schema-changing policies (checksum, archive) have their columns
        self.schema_probe = schema_probe or (lambda: set())
        self._column_cache: tuple[float, set[str]] | None = None
        self.last_report: Report | None = None
        self._mutex = threading.Lock()       # within this process; the DB lock covers instances

    # --- validation -------------------------------------------------------

    @staticmethod
    def files_for(docs: list[PolicyDoc], definition_only: set[str] = frozenset()) -> dict[str, str]:
        """The full managed directory for these documents: enabled ones in
        full, and those in ``definition_only`` (disabled policies whose type
        changes the schema) as their definition alone."""
        kept = sorted((d for d in docs if d.enabled or d.id in definition_only), key=lambda d: d.id)
        files = {policy_file(d.id): (render(d) if d.enabled and d.id not in definition_only
                                     else render_definition(d)).text for d in kept}
        files[INDEX_NAME] = render_index([d.id for d in kept])
        return files

    # --- schema-changing types (checksum, archive) --------------------------

    @staticmethod
    def schema_ready(doc: PolicyDoc, columns: set[str]) -> bool:
        """Robinhood's ENTRIES has every column this policy's status manager adds."""
        t = doc.policy_type
        prefix = t.column_prefix(doc.id)
        return t.changes_schema and all(f"{prefix}_{c}".lower() in columns for c in t.schema_columns)

    def schema_state(self, doc: PolicyDoc, staged: bool, columns: set[str]) -> str | None:
        """None (no schema change), "ready", "staged" or "pending"."""
        if not doc.policy_type.changes_schema:
            return None
        if self.schema_ready(doc, columns):
            return "ready"
        return "staged" if staged else "pending"

    def _disk_plan(self, docs: list[PolicyDoc], rows: dict, columns: set[str]
                   ) -> tuple[list[PolicyDoc], set[str], dict[str, str]]:
        """Which documents go on disk, which as their definition only, and the
        schema state of each schema-changing one.

        A policy whose columns do not exist yet is written only once an
        operator has staged the change: the daemon would not start with it
        until "lamplighter --alter-db" has run. A disabled one whose columns
        exist keeps its definition, so the schema (and the daemon) stay as
        they are."""
        out, definition_only, states = [], set(), {}
        for d in docs:
            row = rows.get(d.id)
            state = self.schema_state(d, bool(row and row.schema_staged), columns)
            if state is None:
                out.append(d)
                continue
            states[d.id] = state
            if state == "pending":
                continue
            out.append(d)
            if not d.enabled:
                definition_only.add(d.id)
        return out, definition_only, states

    def _columns(self, fresh: bool = False) -> set[str] | None:
        """ENTRIES' columns; pages may reuse a reading up to 10 s old, while
        anything that writes or guards reads them afresh."""
        now = time.monotonic()
        if not fresh and self._column_cache and now - self._column_cache[0] < 10:
            return self._column_cache[1]
        try:
            cols = {c.lower() for c in self.schema_probe()}
        except Exception as e:      # noqa: BLE001 - reported by the caller
            log.error("cannot read the columns of Robinhood's ENTRIES: %s", e)
            return None
        self._column_cache = (now, cols)
        return cols

    @staticmethod
    def has_columns(prefix: str, columns: set[str], suffixes=None) -> bool:
        """Any column of a status manager (prefix: the policy's name, or a
        shared manager's, e.g. lhsm) exists: removing its definition is then
        a schema change. One rule everywhere."""
        return any(f"{prefix}_{s}".lower() in columns for s in (suffixes or SCHEMA_SUFFIXES))

    def _valid_set(self, docs: list[PolicyDoc]) -> tuple[list[PolicyDoc], dict[str, list[str]], CheckResult]:
        """Split documents into those the core accepts together and the rest.

        One checker run when all is well; on failure each policy is checked
        on its own to find the culprits, then the rest again together.
        """
        result = self.checker.validate(self.files_for(docs))
        if result.ok or not result.available:
            return (docs if result.ok else []), {}, result
        if docs:
            baseline = self.checker.validate(self.files_for([]))
            if not baseline.ok:
                # the site's own config fails: no policy is to blame
                return [], {}, baseline
        else:
            return [], {}, result
        bad: dict[str, list[str]] = {}
        good = []
        for d in docs:
            if not d.enabled:
                good.append(d)
                continue
            r = self.checker.validate(self.files_for([d]))
            if not r.available:
                # a timeout or a busy checker blames no policy: stop here
                return [], {}, r
            if r.ok:
                good.append(d)
            else:
                bad[d.id] = _errors_text(r.errors)
        # Each culprit is out; the rest must pass together. If they fail
        # only together, result stays failed and nothing is written.
        result = self.checker.validate(self.files_for(good))
        return good, bad, result

    def stored_docs(self) -> tuple[list[PolicyDoc], dict[str, list[str]], dict[str, int | None]]:
        """The revision of each stored policy that belongs on disk, the
        reasons for those that fail the schema, and the policies waiting for
        approval (id -> the approved revision still in force, or None).

        Two-person rule: an enabled destructive policy (purge) is written only
        as a second person approved it. While a newer draft waits, the last
        approved revision stays on disk; a policy never approved is not
        written. Disabling or deleting one needs no approval: both are safe.
        """
        docs, bad, pending = [], {}, {}
        for row in self.repo.all():
            try:
                latest = parse_doc(row.doc)
            except ValidationError as e:
                bad[row.id] = [f"{x['field']}: {x['message']}" for x in schema_errors(e)]
                continue
            if latest.id != row.id:
                bad[row.id] = [f"document id {latest.id!r} does not match the row"]
                continue
            if _needs_approval(latest) and row.approved_revision != row.revision:
                pending[row.id] = row.approved_revision
                if row.approved_doc is None:
                    continue
                try:
                    approved = parse_doc(row.approved_doc)
                except ValidationError as e:
                    bad[row.id] = [f"approved revision: {x['field']}: {x['message']}" for x in schema_errors(e)]
                    continue
                docs.append(approved)
            else:
                docs.append(latest)
        return docs, bad, pending

    def preview(self, doc: PolicyDoc) -> dict:
        """Render, summarize and Tier-2 check a candidate (no writes)."""
        r = render(doc)
        stored, _, _ = self.stored_docs()
        others = [d for d in stored if d.id != doc.id]
        # a disabled policy is not on disk: check its text anyway
        candidate = doc if doc.enabled else doc.model_copy(update={"enabled": True})
        check = self.checker.validate(self.files_for(others + [candidate]))
        if not check.ok and check.available and others:
            # Another stored policy may be what fails (e.g. after a core
            # upgrade): check against the set reconcile would keep.
            kept, _, base = self._valid_set(others)
            if base.ok:
                check = self.checker.validate(self.files_for(kept + [candidate]))
        return {"text": r.text, "check": self._check_dict(check, doc, r)}

    @staticmethod
    def _check_dict(check: CheckResult, doc: PolicyDoc, r) -> dict:
        errors = []
        for e in check.errors:
            ours = e.file == policy_file(doc.id) or (
                e.file is None and e.line is not None and _mentions(e.message, doc))
            errors.append({"message": e.message, "line": e.line if ours else None,
                           "field": r.field_at(e.line) if ours and e.line else None,
                           "file": e.file})
        return {"ok": check.ok, "available": check.available, "errors": errors}

    # --- changes from the API ---------------------------------------------

    def save(self, doc: PolicyDoc, revision: int | None, user: str, confirm_schema_change: bool = False) -> dict:
        """Create (revision None) or update a policy. Tier 2 must pass first.

        Order: validate, write the row (one transaction), render the file,
        atomic rename. If the file step fails the row still holds the truth
        and the next reconcile repairs the disk.
        """
        level = approval.classify(doc, self.approval_rules)
        if level.level == approval.REFUSED:
            raise OverCeiling(level)
        with self._change_lock():
            preview = self.preview(doc)
            if not preview["check"]["ok"]:
                return {"saved": False, **preview}
            old = self.repo.get(doc.id)
            text_before = render(parse_doc(old.doc)).text if old and _parses(old.doc) else None
            payload = canonical_json(doc)
            if revision is None:
                if old is not None:
                    raise Conflict(f"policy {doc.id} already exists")
                row = self.repo.create(doc.id, payload, self.identity.fs_name, self.identity.db_name,
                                       user, preview["text"] if doc.enabled else None)
            else:
                # Disabling a destructive policy, or changing its type, takes
                # it out of force at once (safe), and clears its
                # approval in the same transaction: re-enabling it, or making
                # it destructive again, is a new draft that a second person
                # reviews whole. An old approved revision never comes back.
                # A change of type clears it too (a purge made an rmdir must
                # not keep deleting files as the approved purge meanwhile).
                if old is None:
                    raise Conflict(f"policy {doc.id} was deleted by someone else")
                self._guard_schema_drop(old, doc, confirm_schema_change)
                type_changed = old.doc.get("type") != doc.type
                if confirm_schema_change and type_changed:
                    self.repo.add_schema_drop(doc.id, user)  # honoured until the file no longer defines it
                row = self.repo.update(doc.id, revision, payload, user, text_before,
                                       preview["text"] if doc.enabled else None,
                                       clear_approval=old.approved_revision is not None
                                       and (not _needs_approval(doc) or type_changed),
                                       reset_schema_staged=type_changed and old.schema_staged)
            self._forget_problems(doc.id)
            drop = {doc.id} if confirm_schema_change else set()
            files = self._sync_files(changed={doc.id}, schema_drop=drop)
            return {"saved": True, "revision": row.revision, **preview, "files": files,
                    "pending_approval": _needs_approval(doc), "approved_revision": row.approved_revision}

    def approve(self, policy_id: str, revision: int, user: str, may_approve_large: bool = False) -> dict:
        """A second person approves exactly ``revision`` of a destructive policy.

        Refused for the person who made that revision (admins included), for
        a revision that is not the newest, and unless the core's parser still
        accepts it; a large one (see approval.py) only with may_approve_large,
        and nothing above the site's ceiling. Then the files are brought in line.
        """
        with self._change_lock():
            row = self.repo.get(policy_id)
            if row is None or row.revision != revision:
                raise Conflict(f"policy {policy_id} changed since you read it; reload and review it again")
            try:
                doc = parse_doc(row.doc)
            except ValidationError as e:
                raise Conflict("this revision no longer matches the schema (" + "; ".join(
                    f"{x['field']}: {x['message']}" for x in schema_errors(e)) + "): it must be edited first")
            if not _needs_approval(doc):
                raise Conflict(f"this revision needs no approval ({'disabled' if not doc.enabled else doc.policy_type.title})")
            if row.approved_revision == revision:
                raise Conflict(f"revision {revision} is already approved")
            level = approval.classify(doc, self.approval_rules)
            if level.level == approval.REFUSED:
                raise OverCeiling(level)
            if level.level == approval.MANAGEMENT and not may_approve_large:
                raise NeedsManagement(level.reasons)
            authors = self.draft_authors(row)
            if user in authors:
                raise SelfApproval(f"you wrote part of the change being approved (revisions by "
                                   f"{', '.join(sorted(authors))}): another person must approve it")
            preview = self.preview(doc)
            if not preview["check"]["ok"]:
                return {"approved": False, **preview}
            self.repo.approve(policy_id, revision, user, preview["text"] if doc.enabled else None)
            self._forget_problems(policy_id)
            return {"approved": True, "revision": revision, "files": self._sync_files(changed={policy_id})}

    def delete(self, policy_id: str, revision: int, user: str, confirm_schema_change: bool = False) -> dict:
        with self._change_lock():
            old = self.repo.get(policy_id)
            if old is None:
                raise Conflict(f"no policy {policy_id}")
            self._guard_schema_drop(old, None, confirm_schema_change)
            # Recorded until its file is gone, so a delete whose own sync could
            # not finish (writes off, a busy lock) is still carried out later,
            # and the leftover file is never offered for adoption.
            self.repo.add_schema_drop(policy_id, user)
            text_before = render(parse_doc(old.doc)).text if _parses(old.doc) else None
            self.repo.delete(policy_id, revision, user, text_before)
            self._forget_problems(policy_id)
            return {"deleted": True, "files": self._sync_files(deleted={policy_id})}

    @contextlib.contextmanager
    def _change_lock(self):
        """This process's mutex, then the database lock shared by instances.

        Both waits are bounded, and the database wait stays well under the
        store connection's 10 s read timeout, so a busy lock is a 409
        ("try again"), never a dropped connection.
        """
        if not self._mutex.acquire(timeout=LOCK_WAIT * 3):
            raise Conflict("another change to the policy files is in progress; try again")
        try:
            with self.repo.lock(timeout=LOCK_WAIT) as got:
                if not got:
                    raise Conflict("another change to the policy files is in progress; try again")
                yield
        finally:
            self._mutex.release()

    def _forget_problems(self, policy_id: str) -> None:
        """A save or delete supersedes what the last reconcile said about it."""
        if self.last_report is not None:
            self.last_report.invalid.pop(policy_id, None)

    def ensure_index(self) -> bool:
        """Create an empty index.conf if there is none, in any mode.

        The hand-written config %includes it, and the core refuses to start
        when an included file is missing. An empty include list loads no
        policy, so it is always safe, even with writes off. True if created.
        """
        if self.managed.exists(INDEX_NAME):
            return False
        self.managed.write(INDEX_NAME, render_index([]))
        log.info("policy editor: created an empty %s", self.managed.root / INDEX_NAME)
        return True

    def _guard_schema_drop(self, old, new: PolicyDoc | None, confirmed: bool) -> None:
        """Deleting a policy whose columns exist, or changing its type, takes
        columns away: the daemon will not start until --alter-db drops them.
        Refused unless the caller confirmed it (a maintenance step)."""
        if confirmed:
            return
        try:
            before = parse_doc(old.doc)
        except ValidationError:
            before = None                           # decided from the file on disk below
        if new is not None and old.doc.get("type") == new.type:
            return                                  # same type: same columns (even if the stored doc is broken)
        on_disk = _status_manager_of(self.managed.read(policy_file(old.id)) or "")   # the column prefix
        typed = before is not None and before.policy_type.changes_schema
        if not typed and not on_disk:
            return
        prefix = before.policy_type.column_prefix(old.id) if typed else on_disk
        if prefix in SHARED_MANAGERS and self._manager_still_used(prefix, old.id):
            return                                  # shared columns other policies still need: no drop
        columns = self._columns(fresh=True)
        if columns is None or self.has_columns(prefix, columns) or (on_disk and self.has_columns(on_disk, columns)):
            raise SchemaChange(
                f"{'deleting' if new is None else 'changing the type of'} {old.id} drops its columns from "
                "Robinhood's database: the daemon will not start until 'lamplighter --alter-db' has run. "
                "Disable it instead, or confirm the schema change for a maintenance window")

    def _manager_still_used(self, manager: str, policy_id: str) -> bool:
        """Another policy still uses this shared status manager (another editor
        policy that keeps a definition on disk, or the site's own config), so
        removing this one drops no column. Unknown counts as not used."""
        for row in self.repo.all():
            if row.id == policy_id:
                continue
            try:
                d = parse_doc(row.doc)
            except ValidationError:
                continue
            if d.policy_type.schema_prefix == manager:
                return True
        probe = getattr(self.checker, "site_uses_manager", None)
        return bool(probe and probe(manager))

    def stage_schema(self, policy_id: str, staged: bool, user: str) -> dict:
        """An operator stages (or unstages) a schema change: the policy's file
        is then written although its columns do not exist yet. Until
        'lamplighter --alter-db' has run, the daemon will not start."""
        with self._change_lock():
            row = self.repo.get(policy_id)
            if row is None:
                raise Conflict(f"no policy {policy_id}")
            try:
                doc = parse_doc(row.doc)
            except ValidationError as e:
                raise Conflict("this policy no longer matches the schema (" + "; ".join(
                    f"{x['field']}: {x['message']}" for x in schema_errors(e)) + "): edit it first")
            if not doc.policy_type.changes_schema:
                raise Conflict(f"{doc.policy_type.title} policies change no schema")
            columns = self._columns(fresh=True)
            if columns is None:
                raise Conflict("Robinhood's database schema cannot be read just now; try again")
            if staged and self.schema_ready(doc, columns):
                raise Conflict("its columns exist already: nothing to stage")
            self.repo.set_schema_staged(policy_id, staged)
            return {"staged": staged, "files": self._sync_files(changed={policy_id})}

    def draft_authors(self, row) -> set[str]:
        """Everyone who wrote any revision since the content was last
        reviewed: back to the newest approval (even one cleared since, e.g.
        by a disable), or to the creation. Revisions made while the policy
        was disabled or of another type count too: their content is in the
        draft. None of these people may approve it.

        The whole history is read; if it does not reach an approval or the
        creation, the authors are unknown and approval is refused."""
        authors = {row.modified_by}
        for rev, action, by, doc in self.repo.revisions(row.id):
            if action == "approve":
                return authors              # reviewed up to here by a second person
            authors.add(by)
            if action in ("create", "adopt"):
                return authors
        raise Conflict("the history of this policy does not show who wrote the change: it cannot be approved")

    def _sync_files(self, changed: set[str] = frozenset(), deleted: set[str] = frozenset(),
                    schema_drop: set[str] = frozenset()) -> dict:
        """After a row change: bring that file and the index in line (if allowed)."""
        if not self.write_enabled:
            return {"written": False, "reason": "writes are disabled (policy_editor.write_enabled); "
                    "the file is written when they are enabled"}
        # The whole directory is reconciled (the table wins everywhere), so
        # the index never names a file that is not there. The row is already
        # saved: a failure here is reported, and the next reconcile repairs it.
        try:
            report = self._reconcile(apply=True, adopt=False, held=True, changed=changed, deleted=deleted,
                                     schema_drop=schema_drop)
        except Exception as e:      # noqa: BLE001
            log.exception("writing policy files after a change failed")
            report = Report(mode="apply", status="error", message=str(e))
        self.last_report = report
        self._log(report)
        return {"written": report.status == "ok", "reason": report.message or None,
                "actions": [asdict(a) for a in report.actions], "restart_required": report.restart_required}

    # --- reconcile --------------------------------------------------------

    def reconcile(self, apply: bool = False, adopt: bool = False) -> Report:
        apply = apply and self.write_enabled
        if not self._mutex.acquire(timeout=LOCK_WAIT * 3):
            return Report(mode="apply" if apply else "report", status="locked",
                          message="another change to the policy files is in progress")
        try:
            report = self._reconcile(apply=apply, adopt=adopt)
        except Exception as e:      # noqa: BLE001 - report, never crash start-up
            log.exception("policy reconcile failed")
            report = Report(mode="apply" if apply else "report", status="error", message=str(e))
        finally:
            self._mutex.release()
        self.last_report = report
        self._log(report)
        return report

    def confirm_identity(self, user: str) -> int:
        return self.repo.confirm_identity(self.identity.fs_name, self.identity.db_name, user)

    def _reconcile(self, apply: bool, adopt: bool, held: bool = False,
                   changed: set[str] = frozenset(), deleted: set[str] = frozenset(),
                   schema_drop: set[str] = frozenset()) -> Report:
        """``held``: called after a save or delete (lock held); ``changed`` and
        ``deleted`` name the policies that change made, so their files are
        "updated"/"deleted" rather than drift."""
        rep = Report(mode="apply" if apply else "report")
        lock = _held() if held else self.repo.lock(timeout=0)
        with lock as got:
            if not got:
                rep.status, rep.message = "locked", "another instance holds the policy lock"
                return rep
            rows = self.repo.all()
            rep.identity_mismatch = [{"id": r.id, "fs_name": r.fs_name, "db_name": r.db_name}
                                     for r in rows if (r.fs_name, r.db_name) !=
                                     (self.identity.fs_name, self.identity.db_name)]
            if rep.identity_mismatch:
                rep.status = "identity-mismatch"
                rep.message = (f"{len(rep.identity_mismatch)} stored policies were written for another "
                               f"filesystem or database (configured: {self.identity.fs_name} / "
                               f"{self.identity.db_name}); nothing is written until an operator confirms")
                return rep

            files, other = self.managed.listing()
            docs, rep.invalid, rep.pending = self.stored_docs()
            row_ids = {r.id for r in rows}
            recorded = self.repo.schema_drops()   # confirmed deletes / schema drops not yet on disk

            # adoption candidates: unedited editor files with no row
            adoptable: dict[str, PolicyDoc] = {}
            for name, text in files.items():
                pid = name[:-len(".conf")]
                if name == INDEX_NAME or pid in row_ids or pid in deleted or pid in recorded:
                    continue
                raw = embedded_doc(text)
                try:
                    d = parse_doc(raw) if raw is not None else None
                except ValidationError:
                    d = None
                if d is not None and d.id == pid and render(d).text == text:
                    adoptable[pid] = d
            rep.adoptable = sorted(adoptable)
            if adoptable and not adopt:
                # First run, or rows lost (e.g. an older lamplighter_webui
                # restored): never quarantine editor files a person may still
                # want. A save or another policy's change waits here too.
                rep.status = "adopt-pending"
                rep.message = (f"{len(adoptable)} policy files written by the editor have no stored policy; "
                               "nothing is changed until an operator adopts them (or moves them away)")
                return rep
            if adopt:
                docs += list(adoptable.values())
            else:
                adoptable = {}

            good, bad, check = self._valid_set(docs)
            if not check.available:
                rep.status = "checker-unavailable"
                rep.message = "; ".join(_errors_text(check.errors))
                return rep
            rep.invalid.update(bad)
            if not check.ok:
                rep.status = "check-failed"
                rep.message = ("the syntax check fails " + ("even without any editor policy (the site "
                               "configuration)" if not bad else "for policies that only fail together")
                               + "; nothing is written: " + "; ".join(_errors_text(check.errors)))
                return rep
            for pid in list(adoptable):
                if pid in bad:
                    del adoptable[pid]          # quarantined below like any orphan
            # A destructive file is adopted as a draft, out of force until
            # it is confirmed (management, by default): finding it on disk
            # proves nobody confirmed it under today's rules.
            adopt_drafts = {pid for pid, d in adoptable.items() if _needs_approval(d)}
            for pid in adopt_drafts:
                rep.pending[pid] = None
            good = [d for d in good if d.id not in adopt_drafts]
            columns = self._columns(fresh=True)
            schema_files = {n for n, t in files.items() if _status_manager_of(t)}
            if columns is None and (schema_files or any(d.policy_type.changes_schema for d in good)):
                rep.status = "schema-unknown"
                rep.message = ("Robinhood's database schema cannot be read, and a policy changes it: "
                               "nothing is written")
                return rep
            columns = columns or set()
            # confirmed schema drops, including those whose own sync could not finish
            drops = set(schema_drop) | recorded
            on_disk, definition_only, rep.schema = self._disk_plan(good, {r.id: r for r in rows}, columns)
            desired = self.files_for(on_disk, definition_only)
            disabled = {d.id for d in good if not d.enabled and d.id not in definition_only}

            # the plan: policy files first, then the index, then removals
            writes, removals = [], []
            for name, text in sorted(desired.items()):
                if name == INDEX_NAME:
                    continue
                if name in other:
                    writes.append(Action("replace", name, "unreadable"))
                elif name not in files:
                    writes.append(Action("write", name, "missing"))
                elif files[name] != text:
                    writes.append(Action("replace", name,
                                         "updated" if name[:-len(".conf")] in changed else "diverged"))
            for pid in sorted(adoptable):
                writes.append(Action("adopt", policy_file(pid), "adopted"))
            for name in sorted(files):
                if name == INDEX_NAME or name in desired:
                    continue
                pid = name[:-len(".conf")]
                if pid in disabled:
                    removals.append(Action("remove", name, "disabled"))
                elif pid in deleted or (pid in recorded and pid not in row_ids):
                    removals.append(Action("remove", name, "deleted"))
                elif pid in rep.invalid and pid in row_ids:
                    removals.append(Action("remove", name, "invalid"))
                elif pid in rep.pending:
                    removals.append(Action("remove", name, "awaiting-approval"))   # adopted drafts too
                elif pid in row_ids:
                    removals.append(Action("remove", name, "not-wanted"))
                else:
                    removals.append(Action("quarantine", name, "orphan"))
            for name in other:
                if name not in desired:         # unreadable wanted names are replaced above
                    removals.append(Action("quarantine", name, "unexpected"))
            # Never take away the definition of a policy whose columns exist,
            # unless an operator confirmed that schema change (a delete or a
            # change of type): the daemon would not start until --alter-db.
            # Such a file stays on disk AND in the index.
            kept = []
            for a in removals:
                defined = _status_manager_of(files.get(a.target, ""))
                if (defined and self.has_columns(defined, columns)
                        and a.target[:-len(".conf")] not in deleted | drops):
                    kept.append(Action("keep", a.target, "schema-protected"))
                else:
                    kept.append(a)
            removals = [a for a in kept if a.kind != "keep"]
            protected = [a for a in kept if a.kind == "keep"]
            if protected:
                names = sorted({n[:-len(".conf")] for n in desired if n != INDEX_NAME}
                               | {a.target[:-len(".conf")] for a in protected})
                desired[INDEX_NAME] = render_index(names)
            index_action = None
            if files.get(INDEX_NAME) != desired[INDEX_NAME]:
                index_action = Action("write-index", INDEX_NAME,
                                      "unreadable" if INDEX_NAME in other
                                      else "missing" if INDEX_NAME not in files
                                      else "updated" if held else "diverged")
            rep.actions = writes + ([index_action] if index_action else []) + removals
            rep.protected = [a.target for a in protected]
            notes = []
            if rep.invalid:
                notes.append(f"{len(rep.invalid)} stored policies fail validation and are not written")
            if protected:
                notes.append(f"{len(protected)} file(s) left in place: they define a policy whose columns exist, "
                             "and removing them is a schema change (delete the policy, confirming it, during "
                             "maintenance)")
            rep.message = "; ".join(notes)
            # What will be on disk differs from what was checked above (a
            # definition alone, a protected file, a policy awaiting its schema
            # change): the parser checks exactly that set before anything.
            if definition_only or protected or "pending" in rep.schema.values():
                final = {**desired, **{a.target: files[a.target] for a in protected}}
                last = self.checker.validate(final)
                if not last.ok:
                    rep.status = "checker-unavailable" if not last.available else "check-failed"
                    rep.message = ("the files to be written fail the syntax check; nothing is written: "
                                   + "; ".join(_errors_text(last.errors)))
                    return rep
            to_prune = self.managed.history_to_prune(self.history_keep_days, self.history_keep_min)
            rep.pruned = [p.name for p in to_prune]
            if not apply:
                return rep

            for d in on_disk:                   # a staged change done (columns exist): unstage it
                r = next((x for x in rows if x.id == d.id), None)
                if r is not None and r.schema_staged and rep.schema.get(d.id) == "ready":
                    self.repo.set_schema_staged(d.id, False)
            for a in writes:
                self._do(a, lambda a=a: self._write_policy(a, files, desired, adoptable))
            if any(a.error for a in writes):
                rep.status = "error"
                rep.message = "writing policy files failed; the index was left unchanged"
                return rep
            if index_action:
                self._do(index_action, lambda: self._write_index(index_action, files, desired))
                if index_action.error:
                    rep.status = "error"
                    rep.message = "writing the index failed; nothing was removed"
                    return rep
            for a in removals:
                def move(a=a):
                    dest = self.managed.move_aside(a.target, "quarantine" if a.kind == "quarantine"
                                                   else "history", a.reason)
                    a.moved_to = str(dest)
                self._do(a, move)
            rep.restart_required = any(a.done for a in rep.actions)
            for pid in self.repo.schema_drops():
                text = self.managed.read(policy_file(pid))
                # done once the file is gone (a delete), or the still-existing
                # policy's file no longer defines those columns (a type change)
                if text is None or (pid in row_ids and text == desired.get(policy_file(pid))):
                    self.repo.clear_schema_drop(pid)
            if any(a.error for a in rep.actions):
                rep.status = "error"
            elif to_prune:
                try:
                    self.managed.prune(to_prune)
                except OSError as e:
                    log.error("pruning the policy history failed: %s", e)
                    rep.pruned = []
        return rep

    def _write_policy(self, a: Action, files, desired, adoptable) -> None:
        if a.kind == "adopt":
            d = adoptable[a.target[:-len(".conf")]]
            self.repo.create(d.id, canonical_json(d), self.identity.fs_name, self.identity.db_name,
                             "reconcile", files[a.target], action="adopt", approved=not _needs_approval(d))
            return
        if a.kind == "replace":
            self._keep(a)
            if a.reason == "diverged":
                log.warning("policy file %s differed from the stored policy: copied to %s and rewritten",
                            a.target, a.moved_to)
        self.managed.write(a.target, desired[a.target])

    def _write_index(self, a: Action, files, desired) -> None:
        if a.reason != "missing":
            self._keep(a)
        self.managed.write(INDEX_NAME, desired[INDEX_NAME])

    def _keep(self, a: Action) -> None:
        """Copy the file about to be replaced; write() then renames over it,
        so the name never goes missing. What cannot be copied (e.g. a
        directory in its place) is moved aside first."""
        to = "quarantine" if a.reason == "unreadable" else "history"
        try:
            a.moved_to = str(self.managed.backup(a.target, to, a.reason))
        except UnsafePath:
            a.moved_to = str(self.managed.move_aside(a.target, to, a.reason))

    @staticmethod
    def _do(a: Action, fn) -> None:
        try:
            fn()
            a.done = True
        except Exception as e:      # noqa: BLE001 - recorded per action
            a.error = str(e)
            log.error("policy reconcile: %s %s failed: %s", a.kind, a.target, e)

    @staticmethod
    def _log(rep: Report) -> None:
        log.info("policy reconcile (%s): %s%s", rep.mode, rep.status,
                 f" - {rep.message}" if rep.message else "")
        for a in rep.actions:
            verb = "would " if rep.mode == "report" else ("" if a.done else "FAILED ")
            log.log(logging.WARNING if a.reason in ("diverged", "orphan", "unexpected") else logging.INFO,
                    "policy reconcile: %s%s %s (%s)%s", verb, a.kind, a.target, a.reason,
                    f": {a.error}" if a.error else "")
        for pid, why in rep.invalid.items():
            log.warning("policy %s fails validation and is not written: %s", pid, "; ".join(why))
        for name in rep.protected:
            log.warning("policy reconcile: %s kept: it defines columns in Robinhood's database "
                        "(removing it is a confirmed schema change)", name)


def _needs_approval(doc: PolicyDoc) -> bool:
    """An enabled destructive policy: in force only as a second person approved it."""
    return doc.policy_type.destructive and doc.enabled


def _all_schema_suffixes() -> tuple[str, ...]:
    from .schema import POLICY_TYPES
    return tuple(sorted({"status", *(c for t in POLICY_TYPES.values() for c in t.schema_columns)}))


SCHEMA_SUFFIXES = _all_schema_suffixes()


class SchemaChange(Exception):
    """A change that adds or drops Robinhood columns, not confirmed."""


# Status managers shared by several policies: their columns carry the
# manager's name (lhsm_status...), not the policy's (src/modules: SM_SHARED).
SHARED_MANAGERS = {"lhsm", "backup", "shook"}


def _status_manager_of(text: str) -> str | None:
    """The prefix of the columns a managed file's policy needs in Robinhood's
    database (the policy's name, or a shared manager's, e.g. lhsm), if it has
    a status manager; None otherwise."""
    m = re.search(r"^define_policy ([a-z][a-z0-9_]*) \{", text, re.M)
    sm = re.search(r"^\s*status_manager = ([a-z]+)(\([a-z_]+\))?;", text, re.M)
    if not m or not sm or sm.group(1) == "none":
        return None
    return sm.group(1) if sm.group(1) in SHARED_MANAGERS else m.group(1)


class OverCeiling(Exception):
    """Per-run limits above the site's ceiling (policy_editor.approval)."""
    def __init__(self, level: "approval.Level"):
        super().__init__("; ".join(level.reasons))
        self.level = level
        self.reasons = level.reasons


class NeedsManagement(Exception):
    """A large destructive policy: management (policy.approve_large) approves it."""
    def __init__(self, reasons: list[str]):
        super().__init__("; ".join(reasons))
        self.reasons = reasons


class SelfApproval(Exception):
    """The two-person rule: nobody approves their own change."""


class _held:
    """A lock already held by the caller (save/delete)."""
    def __enter__(self):
        return True

    def __exit__(self, *exc):
        return False


def _parses(raw: dict) -> bool:
    try:
        parse_doc(raw)
        return True
    except ValidationError:
        return False


def _mentions(msg: str, doc: PolicyDoc) -> bool:
    words = {doc.id, *(r.name for r in doc.rules), *(fc for r in doc.rules for fc in r.fileclasses)}
    return any(f"'{w}'" in msg for w in words)


__all__ = ["Action", "CheckError", "Editor", "Identity", "Report", "parse_doc", "schema_errors"]
