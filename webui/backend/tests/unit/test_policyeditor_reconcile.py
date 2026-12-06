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
from lamplighter_webui.policyeditor.reconcile import Editor, Identity
from lamplighter_webui.policyeditor.render import INDEX_NAME, canonical_json, render, render_index
from lamplighter_webui.policyeditor.schema import PolicyDoc
from lamplighter_webui.policyeditor.state import Conflict, StoredPolicy

ID = Identity("lustre1", "robinhood_lustre1")


class MemoryRepo:
    def __init__(self):
        self.rows: dict[str, StoredPolicy] = {}
        self.history_rows: list[dict] = []
        self.locked = False

    def all(self):
        return [self.rows[k] for k in sorted(self.rows)]

    def get(self, pid):
        return self.rows.get(pid)

    def _put(self, pid, doc, fs, db, rev, user):
        self.rows[pid] = StoredPolicy(pid, fs, db, json.loads(doc), rev, json.loads(doc).get("enabled", True),
                                      int(time.time()), user)
        return self.rows[pid]

    def create(self, pid, doc, fs, db, user, text_after, action="create"):
        if pid in self.rows:
            raise Conflict("exists")
        self.history_rows.append({"id": pid, "action": action, "text_after": text_after})
        return self._put(pid, doc, fs, db, 1, user)

    def update(self, pid, revision, doc, user, text_before, text_after):
        old = self.rows.get(pid)
        if old is None or old.revision != revision:
            raise Conflict("changed")
        self.history_rows.append({"id": pid, "action": "update", "text_before": text_before,
                                  "text_after": text_after})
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
