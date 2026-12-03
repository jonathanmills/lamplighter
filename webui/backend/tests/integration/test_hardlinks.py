# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Hard links and stale NAMES rows in the collector's directory rollup
(GitHub issue #1: the collector aborted on any filesystem with a hard link).

NAMES has one row per name. The rule (rollup.py): each file is counted
once, under the smallest parent id among its names whose parent is a known
directory (or the root); a directory's extra rows (stale) follow the same
rule. The expected totals are computed here, in Python, from NAMES and
ENTRIES, and every path of the rollup must give them: TEMPORARY tables,
a covering index, and the parallel scratch-schema pass with and without
one. Then a whole collector run must complete and store them.

Uses the dev environment's MariaDB root account (test-only credentials)
to create small scratch databases.
"""

import hashlib
import os
from collections import defaultdict

import pytest
from sqlalchemy import create_engine, text

from lamplighter_webui import rollup
from lamplighter_webui.scale import generate

pytestmark = pytest.mark.integration
ROOT = os.environ.get("LAMPLIGHTER_TEST_ROOT_URL", "mysql+pymysql://root:devroot@mariadb")
DB = "robinhood_hardlink_test"
STORE = "lamplighter_hardlink_store"
NOW = 1_795_000_000
DEPTH = 4
ROOT_ID = b"5CA1E:1"


def _pkn(parent: bytes, name: bytes) -> bytes:
    return hashlib.sha1(parent + b"/" + name).hexdigest().encode()


def _add_name(c, entry: bytes, parent: bytes, name: bytes) -> None:
    c.execute(text("INSERT INTO NAMES (id, pkn, parent_id, name, path_update) VALUES (:i, :k, :p, :n, :t)"),
              {"i": entry, "k": _pkn(parent, name), "p": parent, "n": name, "t": NOW})


@pytest.fixture(scope="module")
def db():
    generate(ROOT + "/", "robinhood_dev", DB, 3_000, files_per_dir=40, users=10, groups=3, now=NOW)
    engine = create_engine(f"{ROOT}/{DB}")
    with engine.begin() as c:
        names = c.execute(text("SELECT id, parent_id, name FROM NAMES")).all()
        types = dict(c.execute(text("SELECT id, type FROM ENTRIES")).all())
        parent = {i: p for i, p, _ in names}

        def top(i):                     # the top-level directory an entry is under
            while parent.get(i) not in (ROOT_ID, None):
                i = parent[i]
            return i

        files = sorted(i for i, t in types.items() if t == b"file" or t == "file")
        dirs = sorted(i for i, t in types.items() if t == b"dir" or t == "dir")
        a, b = files[10], files[20]
        # 1. a file with two links in the same directory
        _add_name(c, a, parent[a], b"same-dir-hardlink")
        # 2. a file with two links in two directories, under different
        # top-level directories
        other = next(d for d in dirs if top(d) != top(b) and d != parent[b])
        _add_name(c, b, other, b"other-dir-hardlink")
        c.execute(text("UPDATE ENTRIES SET nlink = 2 WHERE id IN (:a, :b)"), {"a": a, "b": b})
        # 3. stale rows (a migration's alias, before 1.1.1) whose parent
        # sorts before every real directory and is no directory at all: a
        # directory's, and a file's
        deep_dir = next(d for d in dirs if parent.get(d) != ROOT_ID)
        _add_name(c, deep_dir, b"0BAD:1", b"stale-dir-alias")
        _add_name(c, files[30], b"0BAD:2", b"stale-file-alias")
    yield engine
    engine.dispose()
    with create_engine(ROOT + "/", isolation_level="AUTOCOMMIT").connect() as c:
        c.execute(text(f"DROP DATABASE IF EXISTS `{DB}`"))
        c.execute(text(f"DROP DATABASE IF EXISTS `{STORE}`"))


def expected(engine) -> dict[bytes, dict]:
    """Per tracked directory (depth <= DEPTH): files, bytes and per-owner
    (files, bytes) of its subtree, by the rule, computed independently."""
    with engine.connect() as c:
        names = c.execute(text("SELECT id, parent_id FROM NAMES")).all()
        entries = {i: (t, int(s or 0), u) for i, t, s, u in
                   c.execute(text("SELECT id, type, size, uid FROM ENTRIES")).all()}
    is_dir = {i for i, (t, _, _) in entries.items() if t in (b"dir", "dir")} | {ROOT_ID}
    parents = defaultdict(list)
    for i, p in names:
        parents[i].append(p)
    chosen = {i: min(p for p in ps if p in is_dir) for i, ps in parents.items() if any(p in is_dir for p in ps)}
    depth = {ROOT_ID: 0}

    def depth_of(d):
        if d not in depth:
            depth[d] = depth_of(chosen[d]) + 1
        return depth[d]

    out = {d: {"files": 0, "bytes": 0, "owners": defaultdict(lambda: [0, 0])}
           for d in is_dir if (d == ROOT_ID or d in chosen) and depth_of(d) <= DEPTH}
    for i, (t, size, uid) in entries.items():
        if t not in (b"file", "file") or i not in chosen:
            continue
        d = chosen[i]
        while True:
            if d in out:
                out[d]["files"] += 1
                out[d]["bytes"] += size
                o = out[d]["owners"][uid.decode() if isinstance(uid, bytes) else uid]
                o[0] += 1
                o[1] += size
            if d == ROOT_ID:
                break
            d = chosen[d]
    return out


def as_found(rows: list[dict]) -> dict[bytes, dict]:
    return {r["dir_id"]: {"files": r["files"], "bytes": r["bytes"],
                          "owners": {o["owner"]: [o["files"], o["bytes"]] for o in r["owners"]}} for r in rows}


def run(engine, **kw) -> list[dict]:
    with engine.connect() as c:
        return rollup.compute(c, NOW, DEPTH, "/fs", **kw)


def _same(found: dict, want: dict) -> None:
    assert set(found) == set(want)
    for d, w in want.items():
        f = found[d]
        assert (f["files"], f["bytes"]) == (w["files"], w["bytes"]), d
        assert f["owners"] == {u: v for u, v in w["owners"].items()}, d


def test_rule_holds_on_every_rollup_path(db):
    want = expected(db)
    # each inode once: the root holds every file exactly once
    with db.connect() as c:
        n, size = c.execute(text("SELECT COUNT(*), SUM(size) FROM ENTRIES WHERE type = 'file'")).one()
    assert (want[ROOT_ID]["files"], want[ROOT_ID]["bytes"]) == (n, int(size))
    _same(as_found(run(db)), want)
    _same(as_found(run(db, scratch="lamplighter_scratch", source=db, workers=4)), want)
    with db.connect() as c:
        c.execute(text("ALTER TABLE NAMES ADD INDEX names_by_id (id, parent_id)"))
    try:
        _same(as_found(run(db)), want)
        _same(as_found(run(db, scratch="lamplighter_scratch", source=db, workers=4)), want)
    finally:
        with db.connect() as c:
            c.execute(text("ALTER TABLE NAMES DROP INDEX names_by_id"))


def test_whole_collector_run_completes(settings, db):
    from lamplighter_webui.collector import run_once
    with create_engine(ROOT + "/", isolation_level="AUTOCOMMIT").connect() as c:
        c.execute(text(f"DROP DATABASE IF EXISTS `{STORE}`"))
        c.execute(text(f"CREATE DATABASE `{STORE}`"))
    store = create_engine(f"{ROOT}/{STORE}")
    s = settings.model_copy(deep=True)
    s.collector.rollup_depth = DEPTH
    run_id = run_once(s, db, store)
    want = expected(db)
    with store.connect() as c:
        status = c.execute(text("SELECT status FROM collector_runs WHERE id = :r"), {"r": run_id}).scalar()
        dirs = c.execute(text("SELECT dir_id, files, bytes FROM dir_rollup WHERE run_id = :r"), {"r": run_id}).all()
        owners = c.execute(text("SELECT COUNT(*) FROM dir_rollup_owner WHERE run_id = :r"), {"r": run_id}).scalar()
    store.dispose()
    assert status == "ok"
    assert {d: (f, b) for d, f, b in dirs} == {d: (w["files"], w["bytes"]) for d, w in want.items()}
    assert owners == sum(len(w["owners"]) for w in want.values())
