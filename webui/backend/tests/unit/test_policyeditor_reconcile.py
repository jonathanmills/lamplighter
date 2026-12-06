# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policy Editor: saving and reconciling (doc/policy-editor.md, "State and
reconciliation"), one case per rule, on a temp directory with an in-memory
table and a stub checker. The real parser is exercised in
tests/realparser; the real table in tests/integration.
"""

from __future__ import annotations

import contextlib
import json
import os
import time
from pathlib import Path

import pytest

from lamplighter_webui.policyeditor.checker import CheckError, CheckResult
from lamplighter_webui.policyeditor.managed import ManagedDir
from lamplighter_webui.policyeditor import approval
from lamplighter_webui.policyeditor.reconcile import Editor, Identity, SelfApproval
from lamplighter_webui.policyeditor.render import INDEX_NAME, canonical_json, render, render_index
from lamplighter_webui.policyeditor.schema import PolicyDoc, Trigger
from lamplighter_webui.policyeditor.state import Conflict, StoredPolicy

ID = Identity("lustre1", "robinhood_lustre1")


class MemoryRepo:
    def __init__(self):
        self.rows: dict[str, StoredPolicy] = {}
        self.history_rows: list[dict] = []
        self.staged: dict[str, bool] = {}
        self.locked = False

    def _view(self, r):
        import dataclasses
        return dataclasses.replace(r, schema_staged=self.staged.get(r.id, False)) if r else None

    def all(self):
        return [self._view(self.rows[k]) for k in sorted(self.rows)]

    def get(self, pid):
        return self._view(self.rows.get(pid))

    def set_schema_staged(self, pid, staged):
        self.staged[pid] = staged

    drops: set = set()

    def add_schema_drop(self, pid, user):
        self.drops = self.drops | {pid}

    def schema_drops(self):
        return set(self.drops)

    def clear_schema_drop(self, pid):
        self.drops = self.drops - {pid}

    def _put(self, pid, doc, fs, db, rev, user, approved=None):
        old = self.rows.get(pid)
        ad, ar, ab = approved if approved else ((old.approved_doc, old.approved_revision, old.approved_by)
                                                 if old else (None, None, None))
        self.rows[pid] = StoredPolicy(pid, fs, db, json.loads(doc), rev, json.loads(doc).get("enabled", True),
                                      int(time.time()), user, ad, ar, ab, int(time.time()) if ar else None)
        return self.rows[pid]

    def create(self, pid, doc, fs, db, user, text_after, action="create", approved=False):
        if pid in self.rows:
            raise Conflict("exists")
        self.history_rows.append({"id": pid, "action": action, "text_after": text_after, "revision": 1,
                                  "by": user, "doc_after": json.loads(doc)})
        return self._put(pid, doc, fs, db, 1, user,
                         (json.loads(doc), 1, user) if approved else (None, None, None))

    def approve(self, pid, revision, user, text):
        r = self.rows.get(pid)
        if r is None or r.revision != revision:
            raise Conflict("changed")
        self.history_rows.append({"id": pid, "action": "approve", "text_after": text, "revision": revision,
                                  "by": user, "doc_after": r.doc})
        self.rows[pid] = StoredPolicy(r.id, r.fs_name, r.db_name, r.doc, r.revision, r.enabled, r.modified_at,
                                      r.modified_by, r.doc, revision, user, int(time.time()))
        return self.rows[pid]

    def update(self, pid, revision, doc, user, text_before, text_after, clear_approval=False,
               reset_schema_staged=False):
        old = self.rows.get(pid)
        if old is None or old.revision != revision:
            raise Conflict("changed")
        if reset_schema_staged:
            self.staged[pid] = False
        if clear_approval:
            self.rows[pid] = StoredPolicy(old.id, old.fs_name, old.db_name, old.doc, old.revision, old.enabled,
                                          old.modified_at, old.modified_by)
        self.history_rows.append({"id": pid, "action": "update", "text_before": text_before,
                                  "text_after": text_after, "revision": revision + 1, "by": user,
                                  "doc_after": json.loads(doc)})
        return self._put(pid, doc, old.fs_name, old.db_name, revision + 1, user)

    def delete(self, pid, revision, user, text_before):
        old = self.rows.get(pid)
        if old is None or old.revision != revision:
            raise Conflict("changed")
        del self.rows[pid]
        self.history_rows.append({"id": pid, "action": "delete", "text_before": text_before})

    def confirm_identity(self, fs, db, user):
        n = 0
        for pid, r in list(self.rows.items()):
            if (r.fs_name, r.db_name) != (fs, db):
                self.rows[pid] = StoredPolicy(r.id, fs, db, r.doc, r.revision, r.enabled, r.modified_at, r.modified_by)
                n += 1
        return n

    def revisions(self, pid):
        return [(h["revision"], h["action"], h["by"], h["doc_after"]) for h in reversed(self.history_rows)
                if h["id"] == pid and h["action"] in ("create", "update", "adopt", "approve")]

    def history(self, pid, limit=50):
        return [h for h in self.history_rows if h["id"] == pid][-limit:]

    @contextlib.contextmanager
    def lock(self, timeout=0):
        if self.locked:
            yield False
            return
        self.locked = True
        try:
            yield True
        finally:
            self.locked = False


class StubChecker:
    """Accepts everything except files naming fileclass 'no_such_class'."""
    def __init__(self, available=True, site_broken=False):
        self.available = available
        self.site_broken = site_broken
        self.calls = 0

    def validate(self, files):
        self.calls += 1
        if not self.available:
            return CheckResult(False, (CheckError("no checker"),), available=False)
        if self.site_broken:
            return CheckResult(False, (CheckError("site config broken"),))
        for name, text in files.items():
            if "no_such_class" in text:
                return CheckResult(False, (CheckError("Policy rule references unknown fileclass "
                                                      "'no_such_class', line 14.", None, 14),))
        return CheckResult(True)


def mk(pid="p1", fc="scratch", enabled=True, **over) -> PolicyDoc:
    d = {"id": pid, "type": "report", "enabled": enabled,
         "rules": [{"name": "r", "fileclasses": [fc],
                    "condition": {"items": [{"attr": "size", "op": ">", "value": "1GB"}]}}]}
    d.update(over)
    return PolicyDoc.model_validate(d)


@pytest.fixture()
def env(tmp_path):
    managed = ManagedDir(tmp_path / "policies.d", tmp_path / "history", tmp_path / "quarantine")
    managed.ensure()
    repo = MemoryRepo()
    checker = StubChecker()
    ed = Editor(repo, managed, checker, ID, write_enabled=True)
    # most tests here are about the two-person rule: the approver is management
    real = ed.approve
    ed.approve = lambda pid, rev, user, may_approve_large=True: real(pid, rev, user, may_approve_large)
    return ed, repo, managed, checker


def store(repo, doc: PolicyDoc, identity=ID):
    repo.create(doc.id, canonical_json(doc), identity.fs_name, identity.db_name, "alice", None)


def disk(managed: ManagedDir) -> dict[str, str]:
    return {p.name: p.read_text() for p in sorted(managed.root.iterdir())}


def moved(d: Path) -> list[str]:
    return sorted(p.name for p in d.iterdir())


# --- reconcile rules ---------------------------------------------------------

def test_missing_files_regenerated(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    store(repo, mk("p2", fc="genomics"))
    rep = ed.reconcile(apply=True)
    assert rep.status == "ok" and rep.restart_required
    files = disk(managed)
    assert files["p1.conf"] == render(mk("p1")).text
    assert files[INDEX_NAME] == render_index(["p1", "p2"])
    # idempotent: a second run changes nothing
    rep = ed.reconcile(apply=True)
    assert rep.actions == [] and not rep.restart_required


def test_report_only_writes_nothing(env):
    ed, repo, managed, _ = env
    ed.write_enabled = False
    store(repo, mk("p1"))
    (managed.root / "stray.conf").write_text("x")
    rep = ed.reconcile(apply=True)        # apply is ignored without write_enabled
    assert rep.mode == "report"
    assert {(a.kind, a.target) for a in rep.actions} == {
        ("write", "p1.conf"), ("write-index", INDEX_NAME), ("quarantine", "stray.conf")}
    assert not any(a.done for a in rep.actions)
    assert disk(managed) == {"stray.conf": "x"}


def test_diverged_file_moved_to_history_and_rewritten(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    ed.reconcile(apply=True)
    (managed.root / "p1.conf").write_text("# hand edited\n")
    rep = ed.reconcile(apply=True)
    assert [(a.kind, a.reason) for a in rep.actions] == [("replace", "diverged")]
    assert disk(managed)["p1.conf"] == render(mk("p1")).text
    (h,) = moved(managed.history)
    assert h.startswith("p1.conf.") and h.endswith(".diverged")
    assert (managed.history / h).read_text() == "# hand edited\n"


def test_orphan_quarantined_not_deleted(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    (managed.root / "orphan.conf").write_text("define_policy orphan {}\n")
    rep = ed.reconcile(apply=True)
    assert ("quarantine", "orphan.conf", "orphan") in {(a.kind, a.target, a.reason) for a in rep.actions}
    assert "orphan.conf" not in disk(managed)
    (q,) = moved(managed.quarantine)
    assert (managed.quarantine / q).read_text() == "define_policy orphan {}\n"


def test_unexpected_entries_quarantined(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    (managed.root / "Bad Name.txt").write_text("x")
    (managed.root / "subdir").mkdir()
    os.symlink("/etc/passwd", managed.root / "link.conf")
    rep = ed.reconcile(apply=True)
    q = {(a.target, a.reason) for a in rep.actions if a.kind == "quarantine"}
    assert q == {("Bad Name.txt", "unexpected"), ("subdir", "unexpected"), ("link.conf", "unexpected")}
    assert set(disk(managed)) == {"p1.conf", INDEX_NAME}
    assert Path("/etc/passwd").exists()


def test_invalid_stored_policy_not_written(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    store(repo, mk("p2", fc="genomics"))
    ed.reconcile(apply=True)
    # p2 now fails Tier 2 (e.g. a core upgrade, or a fileclass removed)
    bad = mk("p2", fc="no_such_class")
    repo.rows["p2"] = StoredPolicy("p2", ID.fs_name, ID.db_name, json.loads(canonical_json(bad)), 2, True, 0, "x")
    # p3 fails the schema outright
    repo.rows["p3"] = StoredPolicy("p3", ID.fs_name, ID.db_name, {"id": "p3", "type": "nope"}, 1, True, 0, "x")
    rep = ed.reconcile(apply=True)
    assert rep.status == "ok"
    assert set(rep.invalid) == {"p2", "p3"}
    assert "unknown fileclass" in rep.invalid["p2"][0]
    files = disk(managed)
    assert set(files) == {"p1.conf", INDEX_NAME}
    assert files[INDEX_NAME] == render_index(["p1"])
    assert [n.split(".")[0] for n in moved(managed.history)].count("p2") == 1


def test_disabled_policy_removed_to_history(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    ed.reconcile(apply=True)
    ed.save(mk("p1", enabled=False), 1, "bob")
    assert set(disk(managed)) == {INDEX_NAME}
    assert any(n.endswith(".disabled") for n in moved(managed.history))


def test_identity_mismatch_writes_nothing_until_confirmed(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"), Identity("lustre1", "robinhood_lustre1_restored"))
    rep = ed.reconcile(apply=True)
    assert rep.status == "identity-mismatch" and rep.actions == []
    assert disk(managed) == {}
    # a save is refused too: the row changes, the files do not
    r = ed.save(mk("p1", fc="genomics"), 1, "bob")
    assert r["saved"] and not r["files"]["written"]
    assert disk(managed) == {}
    assert ed.confirm_identity("admin") == 1
    rep = ed.reconcile(apply=True)
    assert rep.status == "ok" and "p1.conf" in disk(managed)


def test_first_run_adoption(env, tmp_path):
    ed, repo, managed, _ = env
    for d in (mk("p1"), mk("p2", fc="genomics")):
        managed.write(f"{d.id}.conf", render(d).text)
    managed.write(INDEX_NAME, render_index(["p1", "p2"]))
    rep = ed.reconcile(apply=True)
    assert rep.status == "adopt-pending" and rep.adoptable == ["p1", "p2"] and rep.actions == []
    rep = ed.reconcile(apply=True, adopt=True)
    assert rep.status == "ok"
    assert sorted(repo.rows) == ["p1", "p2"]
    assert {(a.kind, a.target) for a in rep.actions} == {("adopt", "p1.conf"), ("adopt", "p2.conf")}
    assert moved(managed.quarantine) == [] and moved(managed.history) == []


def test_edited_file_is_not_adoptable(env):
    ed, repo, managed, _ = env
    managed.write("p1.conf", render(mk("p1")).text.replace("size > 1GB", "size > 2GB"))
    rep = ed.reconcile(apply=True)
    assert rep.adoptable == [] and rep.status == "ok"
    assert [(a.kind, a.target) for a in rep.actions if a.kind == "quarantine"] == [("quarantine", "p1.conf")]


def test_lock_held_elsewhere(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    repo.locked = True
    rep = ed.reconcile(apply=True)
    assert rep.status == "locked" and disk(managed) == {}


def test_checker_unavailable_writes_nothing(env):
    ed, repo, managed, checker = env
    checker.available = False
    store(repo, mk("p1"))
    rep = ed.reconcile(apply=True)
    assert rep.status == "checker-unavailable" and disk(managed) == {}


def test_broken_site_config_writes_nothing(env):
    ed, repo, managed, checker = env
    store(repo, mk("p1"))
    ed.reconcile(apply=True)
    before = disk(managed)
    checker.site_broken = True
    store(repo, mk("p2", fc="genomics"))
    rep = ed.reconcile(apply=True)
    assert rep.status == "check-failed" and disk(managed) == before


def test_write_failure_leaves_index(env, monkeypatch):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    ed.reconcile(apply=True)
    store(repo, mk("p2", fc="genomics"))

    def boom(name, text):
        raise OSError("disk full")
    monkeypatch.setattr(managed, "write", boom)
    rep = ed.reconcile(apply=True)
    assert rep.status == "error"
    assert disk(managed)[INDEX_NAME] == render_index(["p1"])   # never names a missing file


# --- saving --------------------------------------------------------------------

def test_save_create_update_delete(env):
    ed, repo, managed, _ = env
    r = ed.save(mk("p1"), None, "alice")
    assert r["saved"] and r["revision"] == 1 and r["files"]["written"]
    assert disk(managed)["p1.conf"] == r["text"] == render(mk("p1")).text
    r = ed.save(mk("p1", fc="genomics"), 1, "bob")
    assert r["revision"] == 2 and "genomics" in disk(managed)["p1.conf"]
    assert {(a["target"], a["reason"]) for a in r["files"]["actions"]} == {("p1.conf", "updated")}
    assert all(n.endswith(".updated") for n in moved(managed.history))
    assert repo.history("p1")[-1]["text_before"] == render(mk("p1")).text
    with pytest.raises(Conflict):
        ed.save(mk("p1", fc="scratch"), 1, "carol")              # stale revision
    with pytest.raises(Conflict):
        ed.save(mk("p1"), None, "carol")                          # already exists
    ed.delete("p1", 2, "alice")
    assert set(disk(managed)) == {INDEX_NAME} and repo.get("p1") is None
    assert disk(managed)[INDEX_NAME] == render_index([])


def test_save_rejected_by_parser_changes_nothing(env):
    ed, repo, managed, _ = env
    ed.save(mk("p1"), None, "alice")
    before = disk(managed)
    r = ed.save(mk("p1", fc="no_such_class"), 1, "bob")
    assert not r["saved"]
    (e,) = r["check"]["errors"]
    assert e["line"] == 14 and e["field"] == render(mk("p1", fc="no_such_class")).field_at(14)
    assert repo.get("p1").revision == 1 and disk(managed) == before


def test_save_with_writes_disabled_updates_row_only(env):
    ed, repo, managed, _ = env
    ed.write_enabled = False
    r = ed.save(mk("p1"), None, "alice")
    assert r["saved"] and not r["files"]["written"]
    assert repo.get("p1") is not None and disk(managed) == {}


def test_preview_of_disabled_policy_is_still_checked(env):
    ed, _, _, _ = env
    p = ed.preview(mk("p1", fc="no_such_class", enabled=False))
    assert not p["check"]["ok"]


def test_one_broken_stored_policy_does_not_block_other_saves(env):
    ed, repo, managed, _ = env
    ed.save(mk("p1"), None, "alice")
    bad = mk("p2", fc="no_such_class")
    repo.rows["p2"] = StoredPolicy("p2", ID.fs_name, ID.db_name, json.loads(canonical_json(bad)), 1, True, 0, "x")
    r = ed.save(mk("p3", fc="genomics"), None, "bob")
    assert r["saved"] and r["files"]["written"], r
    assert set(disk(managed)) == {"p1.conf", "p3.conf", INDEX_NAME}


def test_file_failure_after_save_keeps_the_row(env, monkeypatch):
    ed, repo, managed, _ = env

    def boom(*a, **k):
        raise OSError("read-only filesystem")
    monkeypatch.setattr(managed, "listing", boom)
    r = ed.save(mk("p1"), None, "alice")
    assert r["saved"] and not r["files"]["written"] and "read-only" in r["files"]["reason"]
    assert repo.get("p1") is not None


# --- review fixes (2026-12-05 cloud review) -----------------------------------

def test_index_created_in_every_mode(env):
    ed, repo, managed, _ = env
    ed.write_enabled = False
    assert ed.ensure_index() is True
    assert disk(managed) == {INDEX_NAME: render_index([])}
    assert ed.ensure_index() is False


def test_adopt_pending_survives_a_save(env):
    """Editor files waiting for adoption are never quarantined by a save."""
    ed, repo, managed, _ = env
    old = render(mk("p1")).text
    managed.write("p1.conf", old)
    managed.write(INDEX_NAME, render_index(["p1"]))
    assert ed.reconcile(apply=True).status == "adopt-pending"
    r = ed.save(mk("p2", fc="genomics"), None, "bob")          # rows now exist
    assert r["saved"] and not r["files"]["written"] and "adopt" in r["files"]["reason"]
    assert disk(managed) == {"p1.conf": old, INDEX_NAME: render_index(["p1"])}
    assert moved(managed.quarantine) == []
    rep = ed.reconcile(apply=True, adopt=True)
    assert rep.status == "ok" and set(disk(managed)) == {"p1.conf", "p2.conf", INDEX_NAME}


def test_replace_never_leaves_a_gap(env, monkeypatch):
    """A failed write during a replace leaves the old file in place."""
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    ed.reconcile(apply=True)
    (managed.root / "p1.conf").write_text("# hand edited\n")

    def boom(name, text):
        raise OSError("No space left on device")
    monkeypatch.setattr(managed, "write", boom)
    rep = ed.reconcile(apply=True)
    assert rep.status == "error"
    assert disk(managed)["p1.conf"] == "# hand edited\n"         # still there for the index
    assert [(managed.history / n).read_text() for n in moved(managed.history)] == ["# hand edited\n"]


@pytest.mark.parametrize("kind", ["latin1", "symlink", "directory"])
def test_unreadable_wanted_file_is_replaced_not_lost(env, tmp_path, kind):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    ed.reconcile(apply=True)
    target = managed.root / "p1.conf"
    target.unlink()
    if kind == "latin1":
        target.write_bytes(b"# caf\xe9\n")
    elif kind == "symlink":
        (tmp_path / "elsewhere.conf").write_text("x")
        os.symlink(tmp_path / "elsewhere.conf", target)
    else:
        target.mkdir()
    rep = ed.reconcile(apply=True)
    assert rep.status == "ok", rep
    assert [(a.kind, a.reason) for a in rep.actions] == [("replace", "unreadable")]
    assert disk(managed)["p1.conf"] == render(mk("p1")).text   # present, correct, a plain file
    assert not os.path.islink(target)
    assert len(moved(managed.quarantine)) == 1
    if kind == "symlink":
        assert (tmp_path / "elsewhere.conf").read_text() == "x"   # never followed


def test_unreadable_index_is_replaced(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    ed.reconcile(apply=True)
    (managed.root / INDEX_NAME).write_bytes(b"\xff\xfe")
    rep = ed.reconcile(apply=True)
    assert rep.status == "ok"
    assert disk(managed)[INDEX_NAME] == render_index(["p1"])


def test_checker_timeout_blames_no_policy(env):
    """A per-policy check that cannot run must not remove that policy."""
    ed, repo, managed, checker = env
    store(repo, mk("p1"))
    ed.reconcile(apply=True)
    bad = mk("p2", fc="no_such_class")
    repo.rows["p2"] = StoredPolicy("p2", ID.fs_name, ID.db_name, json.loads(canonical_json(bad)), 1, True, 0, "x")
    real = checker.validate

    def flaky(files):
        if set(files) == {"p1.conf", INDEX_NAME}:          # p1 checked on its own: times out
            return CheckResult(False, (CheckError("took longer than 30s"),), available=False)
        return real(files)
    checker.validate = flaky
    before = disk(managed)
    rep = ed.reconcile(apply=True)
    assert rep.status == "checker-unavailable"
    assert disk(managed) == before and moved(managed.history) == []


def test_busy_lock_is_a_conflict(env):
    ed, repo, managed, _ = env
    repo.locked = True
    with pytest.raises(Conflict):
        ed.save(mk("p1"), None, "alice")


def test_save_clears_stale_problems(env):
    ed, repo, managed, _ = env
    ed.write_enabled = False
    bad = mk("p1", fc="no_such_class")
    repo.rows["p1"] = StoredPolicy("p1", ID.fs_name, ID.db_name, json.loads(canonical_json(bad)), 1, True, 0, "x")
    assert "p1" in ed.reconcile().invalid
    assert ed.save(mk("p1"), 1, "bob")["saved"]
    assert "p1" not in ed.last_report.invalid


# --- history retention ----------------------------------------------------------

def _old_copy(managed, name, days_ago, reason="updated", n=None):
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(time.time() - days_ago * 86400))
    p = managed.history / (f"{name}.{stamp}.{reason}" + (f".{n}" if n else ""))
    p.write_text(f"{days_ago}\n")
    return p.name


def test_history_retention_rules(env):
    ed, repo, managed, _ = env
    old = [_old_copy(managed, "p1.conf", d) for d in (200, 150, 120, 100, 95, 91)]
    newer = [_old_copy(managed, "p1.conf", d) for d in (10, 5)]
    _old_copy(managed, "p2.conf", 400)                       # p2's only copy: kept (keep_min)
    (managed.history / "notes.txt").write_text("not ours")   # never touched
    (managed.history / "p3.conf.2026bogus.updated").write_text("x")
    got = {p.name for p in managed.history_to_prune(keep_days=90, keep_min=5)}
    # p1: 8 copies; the newest 5 are kept whatever their age (10d, 5d, 91d, 95d, 100d)
    assert got == {old[0], old[1], old[2]}


def test_reconcile_reports_then_prunes(env):
    ed, repo, managed, _ = env
    store(repo, mk("p1"))
    ed.reconcile(apply=True)
    for d in (400, 300, 200, 100, 95, 92, 91):
        _old_copy(managed, "p1.conf", d)
    ed.history_keep_min = 3
    ed.write_enabled = False
    rep = ed.reconcile()
    assert len(rep.pruned) == 4 and len(moved(managed.history)) == 7     # report only
    ed.write_enabled = True
    rep = ed.reconcile(apply=True)
    assert len(rep.pruned) == 4 and len(moved(managed.history)) == 3
    assert not rep.restart_required                                     # pruning changes no policy file


def test_quarantine_is_never_pruned(env):
    ed, repo, managed, _ = env
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(time.time() - 1000 * 86400))
    (managed.quarantine / f"x.conf.{stamp}.orphan").write_text("x")
    store(repo, mk("p1"))
    ed.history_keep_min = 1
    ed.reconcile(apply=True)
    assert moved(managed.quarantine) == [f"x.conf.{stamp}.orphan"]


def test_prune_refuses_paths_outside_history(env, tmp_path):
    ed, repo, managed, _ = env
    from lamplighter_webui.policyeditor.managed import UnsafePath
    victim = tmp_path / "victim"
    victim.write_text("x")
    with pytest.raises(UnsafePath):
        managed.prune([victim])
    assert victim.exists()


# --- two-person rule (purge) -----------------------------------------------------

def purge(pid="old_scratch", days="30d", enabled=True) -> PolicyDoc:
    return PolicyDoc.model_validate({"id": pid, "type": "purge", "enabled": enabled, "rules": [
        {"name": "r", "fileclasses": ["scratch"], "condition": {"items": [
            {"attr": "last_access", "op": ">", "value": days}]}}]})


def test_purge_waits_for_a_second_person(env):
    ed, repo, managed, _ = env
    r = ed.save(purge(), None, "alice")
    assert r["saved"] and r["pending_approval"]
    assert disk(managed) == {INDEX_NAME: render_index([])}            # nothing deletes yet
    assert ed.reconcile(apply=True).pending == {"old_scratch": None}
    with pytest.raises(SelfApproval):
        ed.approve("old_scratch", 1, "alice")                         # not even an admin
    r = ed.approve("old_scratch", 1, "bob")
    assert r["approved"] and r["files"]["written"]
    assert disk(managed)["old_scratch.conf"] == render(purge()).text
    assert repo.history("old_scratch")[-1]["action"] == "approve"


def test_approved_revision_stays_until_the_draft_is_approved(env):
    ed, repo, managed, _ = env
    ed.save(purge(days="30d"), None, "alice")
    ed.approve("old_scratch", 1, "bob")
    ed.save(purge(days="7d"), 1, "alice")                               # a more aggressive draft
    assert "last_access > 30d" in disk(managed)["old_scratch.conf"]     # still the approved one
    with pytest.raises(Conflict):
        ed.approve("old_scratch", 1, "bob")                             # an old revision
    with pytest.raises(SelfApproval):
        ed.approve("old_scratch", 2, "alice")
    ed.approve("old_scratch", 2, "carol")
    assert "last_access > 7d" in disk(managed)["old_scratch.conf"]
    with pytest.raises(Conflict):
        ed.approve("old_scratch", 2, "dave")                            # already approved


def test_disabling_or_deleting_a_purge_needs_no_approval(env):
    ed, repo, managed, _ = env
    ed.save(purge(), None, "alice")
    ed.approve("old_scratch", 1, "bob")
    r = ed.save(purge(enabled=False), 1, "alice")
    assert not r["pending_approval"] and "old_scratch.conf" not in disk(managed)
    ed.save(purge(), 2, "alice")                                        # enabled again: a new draft
    assert "old_scratch.conf" not in disk(managed)
    ed.approve("old_scratch", 3, "bob")
    assert "old_scratch.conf" in disk(managed)
    ed.delete("old_scratch", 3, "alice")
    assert "old_scratch.conf" not in disk(managed)


def test_report_turned_purge_stops_until_approved(env):
    ed, repo, managed, _ = env
    ed.save(mk("p1"), None, "alice")
    assert "p1.conf" in disk(managed)
    doc = PolicyDoc.model_validate({**mk("p1").model_dump(mode="json"), "type": "purge"})
    ed.save(doc, 1, "alice")
    rep = ed.last_report
    assert ("remove", "p1.conf", "awaiting-approval") in {(a.kind, a.target, a.reason) for a in rep.actions}
    assert "p1.conf" not in disk(managed)


def test_report_needs_no_approval(env):
    ed, repo, managed, _ = env
    ed.save(mk("p1"), None, "alice")
    with pytest.raises(Conflict):
        ed.approve("p1", 1, "bob")


def test_adopted_purge_waits_for_confirmation(env):
    # changed 2026-12-06: finding a purge on disk proves nobody confirmed it under
    # today's rules (management confirms deletions of others' data)
    ed, repo, managed, _ = env
    managed.write("old_scratch.conf", render(purge()).text)
    managed.write(INDEX_NAME, render_index(["old_scratch"]))
    rep = ed.reconcile(apply=True, adopt=True)
    assert rep.status == "ok" and rep.pending == {"old_scratch": None}
    assert repo.get("old_scratch").approved_revision is None
    assert "old_scratch.conf" not in disk(managed)                   # out of force, kept in history
    assert any(a.kind == "remove" and a.reason == "awaiting-approval" for a in rep.actions)


# --- review findings (2026-12-05 /code-review high) ---------------------------------

def test_reenabling_a_disabled_purge_is_reviewed_whole(env):
    """A disabled save is not an approval: re-enabling shows the approver everything."""
    ed, repo, managed, _ = env
    ed.save(purge(enabled=False), None, "alice")
    assert repo.get("old_scratch").approved_revision is None
    r = ed.save(purge(), 1, "alice")
    assert r["pending_approval"] and r["approved_revision"] is None
    assert "old_scratch.conf" not in disk(managed)


def test_type_round_trip_never_revives_an_old_approval(env):
    ed, repo, managed, _ = env
    ed.save(purge(days="30d"), None, "alice")
    ed.approve("old_scratch", 1, "bob")
    assert "old_scratch.conf" in disk(managed)
    as_report = PolicyDoc.model_validate({**purge().model_dump(mode="json"), "type": "report"})
    ed.save(as_report, 1, "alice")                                   # out of force: approval cleared
    assert repo.get("old_scratch").approved_revision is None
    ed.save(purge(days="30d"), 2, "alice")                           # a purge again: a new draft
    assert "old_scratch.conf" not in disk(managed)                   # the old purge did NOT come back
    assert ed.reconcile(apply=True).pending == {"old_scratch": None}


def test_nobody_who_wrote_the_draft_approves_it(env):
    ed, repo, managed, _ = env
    ed.save(purge(days="30d"), None, "dave")
    ed.approve("old_scratch", 1, "carol")                            # revision 1 in force
    ed.save(purge(days="7d"), 1, "dave")                             # dave's aggressive draft
    ed.save(PolicyDoc.model_validate({**purge(days="7d").model_dump(mode="json"), "description": "typo"}),
            2, "erin")                                               # erin touches it up
    for who in ("dave", "erin"):
        with pytest.raises(SelfApproval):
            ed.approve("old_scratch", 3, who)
    assert ed.approve("old_scratch", 3, "carol")["approved"]         # carol wrote none of it


def test_approval_authors_stop_at_the_approved_revision(env):
    ed, repo, managed, _ = env
    ed.save(purge(days="30d"), None, "dave")
    ed.approve("old_scratch", 1, "carol")
    ed.save(purge(days="7d"), 1, "erin")
    assert ed.draft_authors(repo.get("old_scratch")) == {"erin"}      # dave's approved revision is not the draft
    assert ed.approve("old_scratch", 2, "dave")["approved"]


def test_approving_a_stored_revision_that_fails_the_schema(env):
    ed, repo, managed, _ = env
    raw = purge().model_dump(mode="json")
    raw["rules"][0]["condition"] = {"items": []}                     # now refused for a purge
    repo.rows["old_scratch"] = StoredPolicy("old_scratch", ID.fs_name, ID.db_name, raw, 1, True, 0, "dave")
    with pytest.raises(Conflict, match="no longer matches the schema"):
        ed.approve("old_scratch", 1, "carol")


def test_invalid_approved_revision_is_reported_as_invalid(env):
    ed, repo, managed, _ = env
    ed.save(purge(), None, "dave")
    ed.approve("old_scratch", 1, "carol")
    ed.save(purge(days="7d"), 1, "dave")                             # pending; revision 1 in force
    r = repo.rows["old_scratch"]
    bad = purge(days="30d").model_dump(mode="json")
    bad["rules"][0]["fileclasses"] = ["no_such_class"]
    repo.rows["old_scratch"] = StoredPolicy(r.id, r.fs_name, r.db_name, r.doc, r.revision, r.enabled,
                                            r.modified_at, r.modified_by, bad, 1, "carol", 0)
    rep = ed.reconcile(apply=True)
    assert ("remove", "old_scratch.conf", "invalid") in {(a.kind, a.target, a.reason) for a in rep.actions}


# --- cloud review findings (2026-12-05) ----------------------------------------------

def test_rules_written_while_disabled_still_count(env):
    """Dave writes broad rules in a disabled purge; erin only enables it."""
    ed, repo, managed, _ = env
    ed.save(purge(days="1d", enabled=False), None, "dave")
    ed.save(purge(days="1d"), 1, "erin")
    assert ed.draft_authors(repo.get("old_scratch")) == {"dave", "erin"}
    with pytest.raises(SelfApproval):
        ed.approve("old_scratch", 2, "dave")
    assert ed.approve("old_scratch", 2, "carol")["approved"]


def test_rules_written_as_another_type_still_count(env):
    ed, repo, managed, _ = env
    ed.save(PolicyDoc.model_validate({**purge(days="1d").model_dump(mode="json"), "type": "report"}), None, "dave")
    ed.save(purge(days="1d"), 1, "erin")                             # erin only makes it a purge
    with pytest.raises(SelfApproval):
        ed.approve("old_scratch", 2, "dave")


def test_authors_since_a_cleared_approval(env):
    ed, repo, managed, _ = env
    ed.save(purge(), None, "dave")
    ed.approve("old_scratch", 1, "carol")                            # dave's content reviewed
    ed.save(purge(enabled=False), 1, "erin")                         # disabled: approval cleared...
    ed.save(purge(), 2, "erin")                                      # ...and enabled again
    assert repo.get("old_scratch").approved_revision is None
    assert ed.draft_authors(repo.get("old_scratch")) == {"erin"}     # dave's part was reviewed
    assert ed.approve("old_scratch", 3, "dave")["approved"]


def test_long_drafts_are_read_to_their_start(env):
    ed, repo, managed, _ = env
    ed.save(purge(days="1d"), None, "dave")
    rev = 1
    for i in range(250):                                             # more than any page size
        ed.save(PolicyDoc.model_validate({**purge(days="1d").model_dump(mode="json"), "description": f"e{i}"}),
                rev, "erin")
        rev += 1
    with pytest.raises(SelfApproval):
        ed.approve("old_scratch", rev, "dave")


def test_unknown_authors_refuse_approval(env):
    ed, repo, managed, _ = env
    ed.save(purge(), None, "dave")
    repo.history_rows = [h for h in repo.history_rows if h["action"] != "create"]   # history lost
    with pytest.raises(Conflict, match="cannot be approved"):
        ed.approve("old_scratch", 1, "carol")


def test_clearing_the_approval_is_atomic_with_the_save(env, monkeypatch):
    ed, repo, managed, _ = env
    ed.save(purge(), None, "dave")
    ed.approve("old_scratch", 1, "carol")
    seen = {}
    real = repo.update

    def spy(*a, **k):
        seen.update(k)
        return real(*a, **k)
    monkeypatch.setattr(repo, "update", spy)
    ed.save(purge(enabled=False), 1, "dave")
    assert seen.get("clear_approval") is True


def test_changing_an_approved_purge_into_rmdir_stops_the_purge(env):
    ed, repo, managed, _ = env
    ed.save(purge(), None, "dave")
    ed.approve("old_scratch", 1, "carol")
    assert "common.unlink" in disk(managed)["old_scratch.conf"]
    as_rmdir = PolicyDoc.model_validate({**purge().model_dump(mode="json"), "type": "rmdir"})
    r = ed.save(as_rmdir, 1, "dave")
    assert r["pending_approval"] and r["approved_revision"] is None
    assert "old_scratch.conf" not in disk(managed)          # the purge no longer deletes files


def test_saving_a_policy_deleted_meanwhile_is_a_conflict(env):
    ed, repo, managed, _ = env
    ed.save(purge(), None, "dave")
    ed.delete("old_scratch", 1, "erin")                       # someone else deletes it
    with pytest.raises(Conflict, match="deleted"):
        ed.save(purge(days="7d"), 1, "dave")                  # dave saves his open copy


# --- schema-changing types (checksum) ------------------------------------------------

CK_COLUMNS = {"ck_status", "ck_lstchk", "ck_lstsuc", "ck_out"}


def ck(enabled=True, typ="checksum") -> PolicyDoc:
    return PolicyDoc.model_validate({"id": "ck", "type": typ, "enabled": enabled, "rules": [
        {"name": "default", "condition": {"match": "any", "items": [
            {"attr": "last_mod", "op": ">", "value": "1d"}]}}]})


@pytest.fixture()
def schema_env(env):
    ed, repo, managed, checker = env
    cols = set()
    ed.schema_probe = lambda: cols
    return ed, repo, managed, cols


def test_checksum_waits_for_staging_and_columns(schema_env):
    ed, repo, managed, cols = schema_env
    ed.save(ck(), None, "dave")
    assert "ck.conf" not in disk(managed)                     # would stop the daemon at its next start
    assert ed.last_report.schema == {"ck": "pending"}
    ed.stage_schema("ck", True, "dave")
    assert "ck.conf" in disk(managed) and ed.last_report.schema == {"ck": "staged"}
    cols |= CK_COLUMNS                                        # the operator ran --alter-db
    rep = ed.reconcile(apply=True)
    assert rep.schema == {"ck": "ready"} and rep.actions == []
    with pytest.raises(Conflict, match="exist already"):
        ed.stage_schema("ck", True, "dave")


def test_disabled_checksum_keeps_its_definition(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    ed.save(ck(), None, "dave")
    ed.save(ck(enabled=False), 1, "dave")
    text = disk(managed)["ck.conf"]
    assert "define_policy ck {" in text and "ck_rules" not in text and "ck_trigger" not in text
    assert '%include "ck.conf"' in disk(managed)[INDEX_NAME]


def test_dropping_columns_needs_a_confirmed_schema_change(schema_env):
    from lamplighter_webui.policyeditor.reconcile import SchemaChange
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    ed.save(ck(), None, "dave")
    with pytest.raises(SchemaChange):
        ed.delete("ck", 1, "dave")
    with pytest.raises(SchemaChange):
        ed.save(ck(typ="report"), 1, "dave")                  # another type: other columns
    assert "ck.conf" in disk(managed)
    ed.delete("ck", 1, "dave", confirm_schema_change=True)
    assert "ck.conf" not in disk(managed)


def test_pending_checksum_deletes_without_confirmation(schema_env):
    ed, repo, managed, cols = schema_env
    ed.save(ck(), None, "dave")                               # no columns: nothing to drop
    ed.delete("ck", 1, "dave")
    assert repo.get("ck") is None


def test_files_defining_existing_columns_are_never_moved_away(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    store(repo, mk("p1"))
    managed.write("ck.conf", render(ck()).text.replace("last_mod > 1d", "last_mod > 2d"))   # no row: orphan
    rep = ed.reconcile(apply=True)
    assert rep.protected == ["ck.conf"] and all(a.target != "ck.conf" for a in rep.actions)
    assert "ck.conf" in disk(managed) and moved(managed.quarantine) == []
    assert "schema change" in rep.message


def test_unreadable_schema_stops_the_reconcile(schema_env):
    ed, repo, managed, cols = schema_env
    ed.save(ck(), None, "dave")

    def broken():
        raise OSError("replica down")
    ed.schema_probe = broken
    before = disk(managed)
    rep = ed.reconcile(apply=True)
    assert rep.status == "schema-unknown" and disk(managed) == before


# --- review findings on checksum (2026-12-05 /code-review high) ---------------------

def test_protected_file_stays_in_the_index(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    store(repo, mk("p1"))
    managed.write("ck.conf", render(ck()).text.replace("last_mod > 1d", "last_mod > 2d"))   # an orphan
    managed.write(INDEX_NAME, render_index(["ck", "p1"]))
    rep = ed.reconcile(apply=True)
    assert '%include "ck.conf"' in disk(managed)[INDEX_NAME]        # the daemon still sees it
    assert "ck.conf" in disk(managed)


def test_staging_is_cleared_once_done_and_on_a_type_change(schema_env):
    ed, repo, managed, cols = schema_env
    ed.save(ck(), None, "dave")
    ed.stage_schema("ck", True, "dave")
    cols |= CK_COLUMNS
    ed.reconcile(apply=True)
    assert repo.get("ck").schema_staged is False                    # done: no stale staging
    cols.clear()
    repo.staged["ck"] = True                                        # suppose it was left staged
    ed.save(ck(typ="report"), 1, "dave", confirm_schema_change=True)
    assert repo.get("ck").schema_staged is False


def test_delete_of_an_unparseable_policy_checks_the_file_on_disk(schema_env):
    from lamplighter_webui.policyeditor.reconcile import SchemaChange
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    ed.save(ck(), None, "dave")
    repo.rows["ck"] = StoredPolicy("ck", ID.fs_name, ID.db_name, {"id": "ck", "type": "gone"}, 1, True, 0, "dave")
    with pytest.raises(SchemaChange):
        ed.delete("ck", 1, "dave")
    assert "ck.conf" in disk(managed)


def test_any_existing_column_makes_a_drop_a_schema_change(schema_env):
    from lamplighter_webui.policyeditor.reconcile import SchemaChange
    ed, repo, managed, cols = schema_env
    ed.save(ck(), None, "dave")
    ed.stage_schema("ck", True, "dave")
    cols.add("ck_status")                                           # an interrupted --alter-db
    with pytest.raises(SchemaChange):
        ed.delete("ck", 1, "dave")


def test_definition_only_files_are_checked_before_writing(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    ed.save(ck(), None, "dave")
    real = ed.checker.validate

    def picky(files):                                               # e.g. a duplicate definition
        if any("only the definition is kept" in t for t in files.values()):
            return CheckResult(False, (CheckError("Duplicate definition of policy 'ck'."),))
        return real(files)
    ed.checker.validate = picky
    before = disk(managed)
    r = ed.save(ck(enabled=False), 1, "dave")
    assert r["saved"] and not r["files"]["written"]
    assert disk(managed) == before                                  # nothing unchecked was written


def test_staging_an_unparseable_policy_is_a_conflict(schema_env):
    ed, repo, managed, cols = schema_env
    repo.rows["ck"] = StoredPolicy("ck", ID.fs_name, ID.db_name, {"id": "ck", "type": "gone"}, 1, True, 0, "dave")
    with pytest.raises(Conflict, match="no longer matches"):
        ed.stage_schema("ck", False, "dave")


def test_both_notes_are_kept(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    ed.save(ck(), None, "dave")
    bad = ck().model_dump(mode="json")
    bad["rules"][0]["fileclasses"] = ["no_such_class"]
    bad["rules"][0]["name"] = "r"
    repo.rows["ck"] = StoredPolicy("ck", ID.fs_name, ID.db_name, bad, 2, True, 0, "dave")
    rep = ed.reconcile(apply=True)
    assert "fail validation" in rep.message and "schema change" in rep.message


# --- second checksum review (2026-12-05 /code-review high) ---------------------------

def test_a_confirmed_drop_survives_writes_being_off(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    ed.save(ck(), None, "dave")
    assert "ck.conf" in disk(managed)
    ed.write_enabled = False
    disabled_report = PolicyDoc.model_validate({**ck(enabled=False).model_dump(mode="json"), "type": "report"})
    ed.save(disabled_report, 1, "dave", confirm_schema_change=True)   # its own sync cannot write
    assert "ck" in repo.schema_drops()
    ed.write_enabled = True
    rep = ed.reconcile(apply=True)
    assert rep.protected == [] and "ck.conf" not in disk(managed)    # the confirmation was honoured
    assert repo.schema_drops() == set()                               # and is used up


def test_a_confirmed_delete_survives_writes_being_off(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    ed.save(ck(), None, "dave")
    ed.write_enabled = False
    ed.delete("ck", 1, "dave", confirm_schema_change=True)
    ed.write_enabled = True
    ed.reconcile(apply=True)
    assert "ck.conf" not in disk(managed) and repo.schema_drops() == set()


def test_fixing_a_broken_checksum_of_the_same_type_needs_no_confirmation(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= CK_COLUMNS
    ed.save(ck(), None, "dave")
    broken = ck().model_dump(mode="json")
    broken["rules"][0]["condition"]["items"][0]["value"] = "1 day"      # no longer valid
    repo.rows["ck"] = StoredPolicy("ck", ID.fs_name, ID.db_name, broken, 1, True, 0, "dave")
    assert ed.save(ck(), 1, "erin")["saved"]                          # erin has no policy.reconcile


def test_unstaging_is_always_allowed(schema_env):
    ed, repo, managed, cols = schema_env
    ed.save(ck(), None, "dave")
    ed.stage_schema("ck", True, "dave")
    cols |= CK_COLUMNS
    repo.staged["ck"] = True
    assert ed.stage_schema("ck", False, "dave")["staged"] is False


def test_a_failed_removal_keeps_the_record(env, monkeypatch):
    ed, repo, managed, _ = env
    ed.save(mk("p1"), None, "dave")
    ed.write_enabled = False
    ed.delete("p1", 1, "dave")
    ed.write_enabled = True

    def boom(*a, **k):
        raise OSError("read-only")
    monkeypatch.setattr(managed, "move_aside", boom)
    ed.reconcile(apply=True)
    assert "p1" in repo.schema_drops() and "p1.conf" in disk(managed)     # not lost
    monkeypatch.undo()
    ed.reconcile(apply=True)
    assert "p1" not in repo.schema_drops() and "p1.conf" not in disk(managed)


# --- archive (Lustre HSM: a shared status manager) -----------------------------------

LHSM = {"lhsm_status", "lhsm_archid", "lhsm_norels", "lhsm_noarch", "lhsm_lstarc", "lhsm_lstrst"}


def arch(pid="arch") -> PolicyDoc:
    return PolicyDoc.model_validate({"id": pid, "type": "archive", "rules": [
        {"name": "default", "condition": {"items": [{"attr": "last_mod", "op": ">", "value": "1h"}]}}]})


def test_archive_is_ready_on_a_site_that_runs_hsm(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= LHSM                                         # the site's own HSM policies made them
    ed.save(arch(), None, "dave")
    assert ed.last_report.schema == {"arch": "ready"} and "arch.conf" in disk(managed)


def test_archive_delete_may_drop_shared_columns(schema_env):
    from lamplighter_webui.policyeditor.reconcile import SchemaChange
    ed, repo, managed, cols = schema_env
    cols |= LHSM
    ed.save(arch(), None, "dave")
    with pytest.raises(SchemaChange):
        ed.delete("arch", 1, "dave")
    ed.delete("arch", 1, "dave", confirm_schema_change=True)
    assert "arch.conf" not in disk(managed)


def test_an_orphan_hsm_file_is_protected(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= LHSM
    store(repo, mk("p1"))
    managed.write("old_arch.conf", render(arch("old_arch")).text.replace("1h", "2h"))   # edited: not adoptable
    rep = ed.reconcile(apply=True)
    assert rep.protected == ["old_arch.conf"] and "old_arch.conf" in disk(managed)
    assert '%include "old_arch.conf"' in disk(managed)[INDEX_NAME]


def test_deleting_one_of_several_hsm_policies_drops_nothing(schema_env):
    from lamplighter_webui.policyeditor.reconcile import SchemaChange
    ed, repo, managed, cols = schema_env
    cols |= LHSM
    ed.save(arch("arch_fast"), None, "dave")
    ed.save(arch("arch_slow"), None, "dave")
    ed.delete("arch_fast", 1, "dave")                    # arch_slow still needs the lhsm columns
    with pytest.raises(SchemaChange):
        ed.delete("arch_slow", 1, "dave")                # the last HSM policy: a schema drop


def test_the_sites_own_hsm_policies_keep_the_columns(schema_env):
    ed, repo, managed, cols = schema_env
    cols |= LHSM
    ed.save(arch(), None, "dave")
    ed.checker.site_uses_manager = lambda m: m == "lhsm"  # e.g. a hand-written lhsm_release
    ed.delete("arch", 1, "dave")
    assert repo.get("arch") is None


# --- who approves: management confirms deletions of others' data (approval.py) -------

def bigpurge(pid="big", **params) -> PolicyDoc:
    return PolicyDoc.model_validate({"id": pid, "type": "purge", "params": params, "rules": [
        {"name": "default", "condition": {"items": [{"attr": "last_access", "op": ">", "value": "90d"}]}}]})


def test_management_confirms_every_purge_by_default(env):
    from lamplighter_webui.policyeditor.reconcile import NeedsManagement
    ed, repo, managed, _ = env
    ed.save(bigpurge("small", max_action_count=10, max_action_volume="1GB"), None, "carol")
    with pytest.raises(NeedsManagement, match="data owned by others"):
        ed.approve("small", 1, "bob", may_approve_large=False)          # an approver, not management
    assert "small.conf" not in disk(managed)
    assert ed.approve("small", 1, "grace", may_approve_large=True)["approved"]


def test_peer_approval_below_the_thresholds(env):
    from lamplighter_webui.policyeditor.reconcile import NeedsManagement
    ed, repo, managed, _ = env
    ed.approval_rules = approval.Rules(peer_approval=True, peer_max_count_per_day=10**6,
                                       peer_max_volume_per_day=10 * 1024 ** 4)
    ed.save(bigpurge(), None, "carol")                                   # no per-run limit
    with pytest.raises(NeedsManagement, match="no per-run count limit"):
        ed.approve("big", 1, "bob", may_approve_large=False)
    ed.save(bigpurge("small", max_action_count=1000, max_action_volume="1TB"), None, "carol")
    assert ed.approve("small", 1, "bob", may_approve_large=False)["approved"]


def test_the_ceiling_refuses_saving_and_approving(env):
    from lamplighter_webui.policyeditor.reconcile import OverCeiling
    ed, repo, managed, _ = env
    ed.save(bigpurge(max_action_count=10**6), None, "carol")            # saved under the old rules
    ed.approval_rules = approval.Rules(max_count=500_000)
    with pytest.raises(OverCeiling, match="at most 500,000 files"):
        ed.approve("big", 1, "grace", may_approve_large=True)
    with pytest.raises(OverCeiling, match="set a per-run count limit"):
        ed.save(bigpurge("other"), None, "carol")
    ed.save(bigpurge("other").model_copy(update={"enabled": False}), None, "carol")   # disabled: fine


def test_classify():
    assert approval.classify(bigpurge(max_action_count=1, max_action_volume="1B"),
                             approval.Rules()).level == approval.MANAGEMENT          # the default
    r = approval.Rules(peer_approval=True, peer_max_count_per_day=100, peer_max_volume_per_day=10 * 1024 ** 4)
    lvl = lambda **p: approval.classify(bigpurge(**p), r)
    assert lvl().level == approval.MANAGEMENT
    assert lvl(max_action_count=100).level == approval.MANAGEMENT           # no volume limit
    assert lvl(max_action_count=100, max_action_volume="10TB").level == approval.PEER   # no trigger: one run
    assert lvl(max_action_count=101, max_action_volume="1TB").reasons == ["up to 101 files a day, above 100"]
    rmdir = PolicyDoc.model_validate({"id": "r", "type": "rmdir", "params": {"max_action_count": 50},
                                      "rules": [{"name": "default", "condition": {"items": [
                                          {"attr": "last_mod", "op": ">", "value": "30d"}]}}]})
    assert approval.classify(rmdir, r).level == approval.PEER               # no volume for directories
    rep = PolicyDoc.model_validate({"id": "x", "type": "report", "rules": [{"name": "default"}]})
    assert approval.classify(rep, r).level == approval.NONE


def test_peer_limits_count_every_run_a_day():
    r = approval.Rules(peer_approval=True)                                  # 100,000 and 10TB a day
    d = bigpurge(max_action_count=100_000, max_action_volume="10TB").model_copy(
        update={"triggers": [Trigger(kind="periodic", check_interval="1min")]})
    lvl = approval.classify(d, r)
    assert lvl.level == approval.MANAGEMENT and "1,440 runs a day" in lvl.reasons[0]
    d = bigpurge(max_action_count=1000, max_action_volume="100GB").model_copy(
        update={"triggers": [Trigger(kind="periodic", check_interval="1d")]})
    assert approval.classify(d, r).level == approval.PEER


def test_adopted_destructive_files_wait_for_confirmation(env):
    ed, repo, managed, _ = env
    d = bigpurge("lost", max_action_count=10, max_action_volume="1GB")
    managed.write("lost.conf", render(d).text)                        # e.g. after a restore of the table
    rep = ed.reconcile(apply=True, adopt=True)
    row = repo.get("lost")
    assert row is not None and row.approved_revision is None          # a draft, not approved by reconcile
    assert "lost.conf" not in disk(managed) and "lost" in rep.pending
    assert ed.approve("lost", 1, "grace")["approved"] and "lost.conf" in disk(managed)


def test_zero_limits_are_unlimited():
    # the engine reads 0 as "unlimited" (policy_run_cfg.c)
    r = approval.Rules(max_volume=100 * 1024 ** 4)
    lvl = approval.classify(bigpurge(max_action_count=1000, max_action_volume="0B"), r)
    assert lvl.level == approval.REFUSED and lvl.fields == ["params.max_action_volume"]
    lvl = approval.classify(bigpurge(max_action_count=1000, max_action_volume="0B"),
                            approval.Rules(peer_approval=True))
    assert lvl.level == approval.MANAGEMENT and "no per-run volume limit" in lvl.reasons
