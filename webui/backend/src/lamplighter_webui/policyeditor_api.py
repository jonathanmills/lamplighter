# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policy Editor API (policyeditor/; doc/policy-editor.md).

policy.view reads policies, their config text and the last reconcile
report; policy.edit previews, creates, changes and deletes them;
policy.reconcile applies a reconcile, adopts editor-written files and
confirms the identity after a restore. Every change is audited, and
policy_history keeps the config text before and after.

Request bodies are checked against the one schema (policyeditor/schema.py)
before anything else happens: unknown fields, and values outside their
patterns, are refused with the field they belong to.
"""

from __future__ import annotations

import difflib
import shlex
import logging
import threading
import time
from typing import Any

from fastapi import APIRouter, Body, Depends, HTTPException, Path, Query, Request
from fastapi.responses import JSONResponse
from pydantic import ValidationError

from .acl import Perm
from .audit import audit
from .auth import Principal, require
from .config import Settings
from .policyeditor.checker import CoreSyntaxChecker
from .policyeditor.impact import estimate, load_cells, sample
from .policyeditor.managed import ManagedDir
from .db import make_engine
from .policyeditor import approval, listing
from .policyeditor.reconcile import (Editor, Identity, NeedsManagement, OverCeiling, SchemaChange, SelfApproval,
                                     parse_doc, schema_errors)
from sqlalchemy import text
from .policyeditor.render import DOC_PREFIX, render, summary
from .policyeditor.schema import ID_RE, catalog
from .policyeditor.state import Conflict, SqlPolicyRepo
from .store import policy_counts

log = logging.getLogger(__name__)
router = APIRouter(prefix="/api/v1/policy-editor")
PolicyIdPath = Path(pattern=ID_RE.pattern)


def make_editor(settings: Settings, store_engine, source_engine=None) -> Editor | None:
    pe = settings.policy_editor
    if pe is None or not pe.enabled:
        return None
    source = source_engine or make_engine(settings.database)

    def entries_columns() -> set[str]:
        # Robinhood's database, read only: which status-manager columns exist
        with source.connect() as c:
            return {str(r[0]) for r in c.execute(text(
                "SELECT COLUMN_NAME FROM information_schema.COLUMNS "
                "WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'ENTRIES'"))}
    checker = CoreSyntaxChecker(binary=pe.core_binary, main_config=pe.core_config,
                                managed_dir=pe.managed_dir, timeout=pe.check_timeout_seconds,
                                extra_env=dict(pe.checker_env))
    managed = ManagedDir.at(pe.managed_dir, pe.history_dir, pe.quarantine_dir)
    return Editor(SqlPolicyRepo(store_engine), managed, checker,
                  Identity(pe.fs_name, settings.database.name), write_enabled=pe.write_enabled,
                  history_keep_days=pe.history_keep_days, history_keep_min=pe.history_keep_min,
                  schema_probe=entries_columns, approval_rules=approval.Rules.from_config(pe.approval))


def start_reconcile(editor: Editor) -> threading.Thread:
    """Start-up reconcile, in the background (the checker may take seconds)."""
    def run():
        # The directories and an empty index.conf, even with writes off: the
        # hand-written config includes index.conf, and the core does not
        # start without it. An empty index loads no policy.
        try:
            editor.managed.ensure()
            editor.ensure_index()
        except OSError as e:
            log.error("policy editor: cannot prepare %s: %s", editor.managed.root, e)
        editor.reconcile(apply=editor.write_enabled)
    t = threading.Thread(target=run, name="policy-reconcile", daemon=True)
    t.start()
    return t


def _editor(request: Request) -> Editor:
    ed = getattr(request.app.state, "policy_editor", None)
    if ed is None:
        raise HTTPException(404, "The policy editor is not enabled (policy_editor.enabled).")
    return ed


def _client(request: Request) -> str | None:
    return request.client.host if request.client else None


def _tier1(raw: Any):
    if not isinstance(raw, dict):
        return None, [{"field": None, "message": "a policy document (JSON object) is expected"}]
    try:
        return parse_doc(raw), []
    except ValidationError as e:
        return None, schema_errors(e)


def _invalid(errors: list[dict]) -> JSONResponse:
    return JSONResponse({"detail": "The policy does not match the schema.", "errors": errors}, status_code=422)


@router.get("/schema")
def schema(request: Request, p: Principal = Depends(require(Perm.POLICY_VIEW))) -> dict:
    ed = _editor(request)
    pe = request.app.state.settings.policy_editor
    # Fileclasses seen by the newest collector run (a cheap read of the
    # collector's own table), with their size: suggestions and a ceiling
    # for what a rule can select. Not the impact preview.
    try:
        counts = policy_counts(request.app.state.store_engine)
    except Exception:       # noqa: BLE001 - suggestions only
        counts = None
    fileclasses = ([{"name": k, "entries": v["entries"], "bytes": v["bytes"]}
                    for k, v in sorted(counts["fileclasses"].items()) if k]
                   if counts else [])
    return {**catalog(lustre=pe.lustre), "maintenance": _maintenance(request),
            "fileclasses": fileclasses, "fileclasses_as_of": counts["as_of"] if counts else None,
            "approval_rules": ed.approval_rules.describe(),
            "editor": {"write_enabled": ed.write_enabled, "fs_name": ed.identity.fs_name,
                       "db_name": ed.identity.db_name, "managed_dir": pe.managed_dir,
                       "index_include": f'%include "{pe.managed_dir.rstrip("/")}/index.conf"'}}


def _schema(ed: Editor, row, doc, columns: set[str] | None) -> dict:
    """The schema state of a policy whose type changes Robinhood's schema."""
    if doc is None or not doc.policy_type.changes_schema:
        return {"changes_schema": False, "schema": None}
    state = None if columns is None else ed.schema_state(doc, row.schema_staged, columns)
    return {"changes_schema": True, "schema": state or "unknown"}


def _maintenance(request: Request) -> list[str]:
    """The operator's steps for a schema change of this filesystem (shell-quoted)."""
    pe = request.app.state.settings.policy_editor
    unit = shlex.quote(f"lamplighter@{pe.fs_name}")
    return [f"systemctl stop {unit}",
            f"lamplighter -f {shlex.quote(pe.core_config)} --alter-db --check-thresholds --once",
            f"systemctl start {unit}"]


def _ceiling_errors(level) -> list[dict]:
    return [{"field": f, "message": r} for r, f in zip(level.reasons, level.fields)]


def _approval(ed: Editor, row, latest) -> dict:
    """Two-person state of a policy, for the list and the page."""
    destructive = bool(latest and latest.policy_type.destructive)
    pending = bool(destructive and latest.enabled and row.approved_revision != row.revision)
    level = approval.classify(latest, ed.approval_rules).as_dict() if latest else None
    return {"destructive": destructive, "pending_approval": pending, "approval": level, "author": row.modified_by,
            "approved_revision": row.approved_revision, "approved_by": row.approved_by,
            "approved_at": row.approved_at}


@router.get("/policies")
def list_policies(request: Request, p: Principal = Depends(require(Perm.POLICY_VIEW))) -> dict:
    ed = _editor(request)
    rep = ed.last_report
    rows = ed.repo.all()
    parsed = {row.id: _tier1(row.doc) for row in rows}   # one read, one parse per policy
    # Robinhood's columns only if a policy changes the schema (cached briefly)
    columns = (ed._columns() if any(d and d.policy_type.changes_schema for d, _ in parsed.values()) else None)
    out = []
    for row in rows:
        d, errors = parsed[row.id]
        problems = list((rep.invalid if rep else {}).get(row.id, []))
        if d is None:
            problems = [f"{e['field']}: {e['message']}" for e in errors]
        out.append({"id": row.id, "type": row.doc.get("type"), "description": row.doc.get("description", ""),
                    "enabled": row.enabled, "revision": row.revision, "modified_at": row.modified_at,
                    "modified_by": row.modified_by, **_approval(ed, row, d), **_schema(ed, row, d, columns),
                    "summary": summary(d) if d else None, "problems": problems})
    return {"policies": out, "write_enabled": ed.write_enabled,
            "restart_required": bool(rep and rep.restart_required)}


# The listing starts the engine: requests close together share one answer.
CONFIGURED_SECONDS = 10
_configured_lock = threading.Lock()


@router.get("/configured")
def configured_policies(request: Request, p: Principal = Depends(require(Perm.POLICY_VIEW))) -> dict:
    """The policies in the site's own configuration files, read-only: as
    they are on disk now, which may not be what the daemon has loaded."""
    ed, state = _editor(request), request.app.state
    with _configured_lock:
        cached = getattr(state, "configured_policies", None)
        if cached and time.monotonic() - cached[0] < CONFIGURED_SECONDS:
            return cached[1]
        res = ed.checker.list_policies()
        errors = [{"message": e.message, "file": e.file, "line": e.line} for e in res.errors]
        if res.listing is None:
            return {"available": False, "errors": errors}
        if res.listing.get("format") != 1:
            return {"available": False, "errors": [{"message": "The engine and the web UI are different versions.",
                                                    "file": None, "line": None}]}
        out = {"available": True, "as_of": int(time.time()), "policies": listing.describe(res.listing),
               "warnings": [w.message for w in res.warnings]}
        state.configured_policies = (time.monotonic(), out)
        return out


@router.get("/policies/{policy_id}")
def get_policy(request: Request, policy_id: str = PolicyIdPath,
               p: Principal = Depends(require(Perm.POLICY_VIEW))) -> dict:
    ed = _editor(request)
    row = ed.repo.get(policy_id)
    if row is None:
        raise HTTPException(404, f"No policy {policy_id}.")
    doc, errors = _tier1(row.doc)
    text = render(doc).text if doc else None
    out = {"id": row.id, "revision": row.revision, "doc": row.doc, "modified_at": row.modified_at,
           "modified_by": row.modified_by, "errors": errors, **_approval(ed, row, doc),
           **_schema(ed, row, doc, ed._columns() if doc and doc.policy_type.changes_schema else None),
           "maintenance": _maintenance(request),
           "text": text, "summary": summary(doc) if doc else None,
           "history": [{k: v for k, v in h.items() if k not in ("text_before", "text_after")}
                       for h in ed.repo.history(policy_id, limit=20)]}
    if out["pending_approval"]:
        # who may not approve it (the page hides Approve for them)
        try:
            out["draft_authors"] = sorted(ed.draft_authors(row))
        except Conflict:
            out["draft_authors"] = None             # unknown: nobody can approve it
        # what the approver reviews: the change from the revision in force
        before = ""
        if row.approved_doc is not None:
            approved, _ = _tier1(row.approved_doc)
            before = render(approved).text if approved else ""
        # the encoded document line is left out: it is derived, and unreadable
        lines = lambda t: [ln for ln in t.splitlines(keepends=True) if not ln.startswith(DOC_PREFIX)]
        out["diff"] = "".join(difflib.unified_diff(
            lines(before), lines(text or ""),
            fromfile=f"approved (revision {row.approved_revision})" if row.approved_revision else "nothing approved yet",
            tofile=f"revision {row.revision} by {row.modified_by}"))
    return out


@router.post("/policies/{policy_id}/approve")
def approve_policy(request: Request, policy_id: str = PolicyIdPath, body: dict = Body(...),
                   p: Principal = Depends(require(Perm.POLICY_APPROVE))) -> Any:
    """The second person: approves exactly the revision they reviewed."""
    ed = _editor(request)
    rev = body.get("revision")
    if isinstance(rev, bool) or not isinstance(rev, int) or rev < 1:
        return _invalid([{"field": "revision", "message": "the revision you reviewed is required"}])
    try:
        result = ed.approve(policy_id, rev, p.user.uid,
                            may_approve_large=p.grants.allows(Perm.POLICY_APPROVE_LARGE))
    except NeedsManagement as e:
        audit("policy.approve", user=p.user.uid, outcome="denied", client=_client(request), policy=policy_id,
              revision=rev, reason="large: " + str(e))
        raise HTTPException(403, f"This policy needs management's approval ({e}): someone with "
                                 "policy.approve_large must approve it.")
    except OverCeiling as e:
        audit("policy.approve", user=p.user.uid, outcome="denied", client=_client(request), policy=policy_id,
              revision=rev, reason="over ceiling: " + str(e))
        raise HTTPException(409, f"Above the site's ceiling ({e}): it must be edited first.")
    except SelfApproval as e:
        audit("policy.approve", user=p.user.uid, outcome="denied", client=_client(request), policy=policy_id,
              revision=rev, reason="own change")
        raise HTTPException(403, str(e).capitalize() + ".")
    except Conflict as e:
        audit("policy.approve", user=p.user.uid, outcome="conflict", client=_client(request), policy=policy_id)
        raise HTTPException(409, str(e))
    if not result["approved"]:
        if not result["check"]["available"]:
            # a timeout or a busy checker: nothing is wrong with the policy
            return JSONResponse({"detail": "The syntax checker could not run just now; try again.", **result},
                                status_code=503, headers={"Retry-After": "5"})
        audit("policy.approve", user=p.user.uid, outcome="rejected", client=_client(request), policy=policy_id,
              revision=rev)
        return JSONResponse({"detail": "The core's parser rejects this revision now.", **result}, status_code=422)
    audit("policy.approve", user=p.user.uid, client=_client(request), policy=policy_id, revision=rev,
          written=result["files"].get("written"))
    return result


# Previews run the checker (seconds, possibly) in the shared worker threads:
# at most this many at once, the rest are refused (503) and the page retries.
_PREVIEW_SLOTS = threading.BoundedSemaphore(2)


@router.post("/preview")
def preview(request: Request, body: dict = Body(...),
            p: Principal = Depends(require(Perm.POLICY_EDIT))) -> Any:
    """Realtime: Tier 1 always; Tier 2 (the core's parser) unless ``tier2`` is false."""
    ed = _editor(request)
    doc, errors = _tier1(body.get("doc"))
    if doc is None:
        return {"valid": False, "errors": errors, "text": None, "summary": None, "check": None}
    level = approval.classify(doc, ed.approval_rules)
    if level.level == approval.REFUSED:
        return {"valid": False, "errors": _ceiling_errors(level), "text": render(doc).text,
                "summary": summary(doc), "check": None, "approval": level.as_dict()}
    out = {"valid": True, "errors": [], "summary": summary(doc), "text": render(doc).text, "check": None,
           "approval": level.as_dict()}
    if body.get("tier2", True):
        if not _PREVIEW_SLOTS.acquire(blocking=False):
            return JSONResponse({"detail": "The syntax checker is busy; try again."}, status_code=503,
                                headers={"Retry-After": "2"})
        try:
            out.update(ed.preview(doc))
        finally:
            _PREVIEW_SLOTS.release()
        out["valid"] = out["check"]["ok"]
    return out


def _schema_conflict(request: Request, p: Principal, policy_id: str, e: SchemaChange) -> JSONResponse:
    audit("policy.schema_change", user=p.user.uid, outcome="refused", client=_client(request), policy=policy_id)
    return JSONResponse({"detail": str(e), "code": "schema-change",
                         "maintenance": _maintenance(request)}, status_code=409)


def _confirmed(request: Request, p: Principal, flag: Any) -> bool:
    """A confirmed schema change is an operator's decision (policy.reconcile)."""
    if flag is not True:
        return False
    if not p.grants.allows(Perm.POLICY_RECONCILE):
        raise HTTPException(403, "Confirming a schema change needs the policy.reconcile permission.")
    return True


def _save(request: Request, p: Principal, raw: Any, revision: int | None, path_id: str | None,
          confirm: bool = False) -> Any:
    ed = _editor(request)
    doc, errors = _tier1(raw)
    if doc is None:
        return _invalid(errors)
    if path_id is not None and doc.id != path_id:
        return _invalid([{"field": "id", "message": "a policy cannot be renamed: create a new one"}])
    event = "policy.create" if revision is None else "policy.update"
    try:
        result = ed.save(doc, revision, p.user.uid, confirm_schema_change=confirm)
    except SchemaChange as e:
        return _schema_conflict(request, p, doc.id, e)
    except OverCeiling as e:
        audit(event, user=p.user.uid, outcome="rejected", client=_client(request), policy=doc.id,
              errors=e.reasons)
        return _invalid(_ceiling_errors(e.level))
    except Conflict as e:
        audit(event, user=p.user.uid, outcome="conflict", client=_client(request), policy=doc.id)
        raise HTTPException(409, str(e))
    if not result["saved"]:
        audit(event, user=p.user.uid, outcome="rejected", client=_client(request), policy=doc.id,
              errors=[e["message"] for e in result["check"]["errors"]][:5])
        return JSONResponse({"detail": "The core's parser rejected the policy.", **result}, status_code=422)
    audit(event, user=p.user.uid, client=_client(request), policy=doc.id, type=doc.type,
          revision=result["revision"], written=result["files"].get("written"),
          pending_approval=result.get("pending_approval", False))
    return {**result, "approval": approval.classify(doc, ed.approval_rules).as_dict()}


@router.post("/policies")
def create_policy(request: Request, body: dict = Body(...),
                  p: Principal = Depends(require(Perm.POLICY_EDIT))) -> Any:
    return _save(request, p, body.get("doc"), None, None)


@router.put("/policies/{policy_id}")
def update_policy(request: Request, policy_id: str = PolicyIdPath, body: dict = Body(...),
                  p: Principal = Depends(require(Perm.POLICY_EDIT))) -> Any:
    rev = body.get("revision")
    if isinstance(rev, bool) or not isinstance(rev, int) or rev < 1:
        return _invalid([{"field": "revision", "message": "the revision you edited is required"}])
    return _save(request, p, body.get("doc"), rev, policy_id,
                 _confirmed(request, p, body.get("confirm_schema_change")))


@router.delete("/policies/{policy_id}")
def delete_policy(request: Request, policy_id: str = PolicyIdPath, revision: int = Query(..., ge=1),
                  confirm_schema_change: bool = Query(False),
                  p: Principal = Depends(require(Perm.POLICY_EDIT))) -> Any:
    ed = _editor(request)
    try:
        result = ed.delete(policy_id, revision, p.user.uid,
                           confirm_schema_change=_confirmed(request, p, confirm_schema_change))
    except SchemaChange as e:
        return _schema_conflict(request, p, policy_id, e)
    except Conflict as e:
        audit("policy.delete", user=p.user.uid, outcome="conflict", client=_client(request), policy=policy_id)
        raise HTTPException(409, str(e))
    audit("policy.delete", user=p.user.uid, client=_client(request), policy=policy_id,
          revision=revision, written=result["files"].get("written"))
    return result


def _impact(request: Request, doc) -> dict:
    loaded = load_cells(request.app.state.store_engine)
    if loaded is None:
        return {"available": False, "reason": "No collector run has made the impact histogram yet "
                "(lamplighter-collector, with collector.impact_hist on)."}
    run_id, as_of, cells = loaded
    return {"available": True, "run_id": run_id, "as_of": as_of,
            "total_entries": sum(c.entries for c in cells), **estimate(doc, cells).as_dict()}


@router.post("/impact")
def impact(request: Request, body: dict = Body(...),
           p: Principal = Depends(require(Perm.POLICY_EDIT))) -> Any:
    """Tier 1: what the policy would select, from the collector's histogram
    (no ENTRIES scan). A range; exact when every condition falls on a band
    edge of a histogram attribute."""
    _editor(request)
    doc, errors = _tier1(body.get("doc"))
    if doc is None:
        return _invalid(errors)
    return _impact(request, doc)


@router.get("/policies/{policy_id}/impact")
def stored_impact(request: Request, policy_id: str = PolicyIdPath,
                  p: Principal = Depends(require(Perm.POLICY_VIEW))) -> dict:
    ed = _editor(request)
    row = ed.repo.get(policy_id)
    if row is None:
        raise HTTPException(404, f"No policy {policy_id}.")
    doc, errors = _tier1(row.doc)
    if doc is None:
        raise HTTPException(409, "The stored policy does not match the schema.")
    return _impact(request, doc)


# One sample at a time per process: it reads ENTRIES (bounded rows, 2 s per statement).
_SAMPLE_SLOT = threading.BoundedSemaphore(1)


@router.post("/impact/sample")
def impact_sample(request: Request, body: dict = Body(...),
                  p: Principal = Depends(require(Perm.POLICY_EDIT))) -> Any:
    """Tier 2: the whole policy on a bounded, stratified sample of ENTRIES."""
    _editor(request)
    doc, errors = _tier1(body.get("doc"))
    if doc is None:
        return _invalid(errors)
    loaded = load_cells(request.app.state.store_engine)
    if loaded is None:
        raise HTTPException(409, "No collector run yet: the sample needs its entry count.")
    if not _SAMPLE_SLOT.acquire(blocking=False):
        return JSONResponse({"detail": "Another sample is running; try again."}, status_code=503,
                            headers={"Retry-After": "5"})
    try:
        run_id, as_of, cells = loaded
        total = sum(c.entries for c in cells)
        budget = request.app.state.settings.policy_editor.sample_rows
        try:
            res = sample(request.app.state.engine, doc, total, budget=budget)
        except Exception as e:      # noqa: BLE001 - e.g. a statement over its 2 s
            log.warning("impact sample failed: %s", e)
            raise HTTPException(503, "The sample could not be read in time; try again later.")
    finally:
        _SAMPLE_SLOT.release()
    audit("policy.impact_sample", user=p.user.uid, client=_client(request), policy=doc.id,
          rows=res.rows, seconds=round(res.seconds, 2))
    return {"run_id": run_id, "as_of": as_of, **res.as_dict()}


@router.post("/policies/{policy_id}/schema")
def stage_schema(request: Request, policy_id: str = PolicyIdPath, body: dict = Body(...),
                 p: Principal = Depends(require(Perm.POLICY_RECONCILE))) -> dict:
    """Stage (or unstage) a policy's schema change for a maintenance window:
    its file is written although its columns do not exist yet. The name must
    be typed back, as for a delete."""
    ed = _editor(request)
    staged = body.get("staged") is True
    if staged and body.get("confirm") != policy_id:
        raise HTTPException(422, "Type the policy's name to confirm.")
    try:
        result = ed.stage_schema(policy_id, staged, p.user.uid)
    except Conflict as e:
        raise HTTPException(409, str(e))
    audit("policy.schema_change", user=p.user.uid, client=_client(request), policy=policy_id,
          staged=staged, written=result["files"].get("written"))
    return {**result, "maintenance": _maintenance(request)}


@router.get("/reconcile")
def last_reconcile(request: Request, p: Principal = Depends(require(Perm.POLICY_VIEW))) -> dict:
    rep = _editor(request).last_report
    return {"report": rep.as_dict() if rep else None}


@router.post("/reconcile")
def run_reconcile(request: Request, body: dict = Body(default={}),
                  p: Principal = Depends(require(Perm.POLICY_RECONCILE))) -> dict:
    """Report (default), or apply; ``adopt`` imports unedited editor files with no row."""
    ed = _editor(request)
    apply, adopt = body.get("apply") is True, body.get("adopt") is True
    if apply and not ed.write_enabled:
        raise HTTPException(409, "Writes are disabled (policy_editor.write_enabled): only a report is possible.")
    rep = ed.reconcile(apply=apply, adopt=adopt)
    audit("policy.reconcile", user=p.user.uid, client=_client(request), mode=rep.mode, adopt=adopt,
          status=rep.status, actions=len(rep.actions), done=sum(a.done for a in rep.actions))
    return {"report": rep.as_dict()}


@router.post("/confirm-identity")
def confirm_identity(request: Request, body: dict = Body(default={}),
                     p: Principal = Depends(require(Perm.POLICY_RECONCILE))) -> dict:
    """After a restore: the stored policies belong to this filesystem and database."""
    ed = _editor(request)
    if body.get("fs_name") != ed.identity.fs_name or body.get("db_name") != ed.identity.db_name:
        raise HTTPException(422, "Type the configured fs_name and db_name to confirm.")
    n = ed.confirm_identity(p.user.uid)
    audit("policy.confirm_identity", user=p.user.uid, client=_client(request),
          fs_name=ed.identity.fs_name, db_name=ed.identity.db_name, rows=n)
    return {"updated": n}
