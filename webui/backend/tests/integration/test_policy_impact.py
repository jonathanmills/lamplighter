# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policy Editor impact preview, live: the collector's histogram, tier 1
and tier 2 against counts taken straight from Robinhood's dev database."""

import random

import pytest
from sqlalchemy import text

from conftest import oidc_login
from lamplighter_webui.collector import run_once
from lamplighter_webui.db import make_engine
from lamplighter_webui.policyeditor import impact as I
from lamplighter_webui.policyeditor.schema import PolicyDoc

pytestmark = pytest.mark.integration
API = "/api/v1/policy-editor"


def send(client, method, path, json=None):
    return client.request(method, path, json=json, headers={"Origin": str(client.base_url).rstrip("/")})


@pytest.fixture(scope="module")
def run(settings):
    run_once(settings, make_engine(settings.database), make_engine(settings.store))
    return I.load_cells(make_engine(settings.store))


def truth(settings, as_of, where):
    with make_engine(settings.database).connect() as c:
        n, b = c.execute(text(f"SELECT COUNT(*), COALESCE(SUM(size), 0) FROM ENTRIES WHERE type = 'file' AND {where}"),
                         {"now": as_of}).one()
    return int(n), int(b)


ALIGNED = {"id": "it_impact", "type": "report", "rules": [
    {"name": "r", "fileclasses": ["genomics"], "condition": {"items": [
        {"attr": "last_access", "op": ">", "value": "90d"}, {"attr": "size", "op": ">=", "value": "1GB"}]}}]}
ALIGNED_SQL = "fileclass LIKE '%+genomics+%' AND :now - last_access > 90*86400 AND size >= 1073741824"
OWNER = {"id": "it_impact", "type": "report", "rules": [
    {"name": "r", "fileclasses": ["genomics"], "condition": {"items": [{"attr": "owner", "op": "==", "value": "frank"}]}}]}
OWNER_SQL = "fileclass LIKE '%+genomics+%' AND uid = 'frank'"


def test_histogram_adds_up(settings, run):
    _, _, cells = run
    with make_engine(settings.database).connect() as c:
        n, b = c.execute(text("SELECT COUNT(*), SUM(size) FROM ENTRIES")).one()
    assert sum(x.entries for x in cells) == n and sum(x.bytes for x in cells) == b


def test_tier1_exact_on_band_edges(settings, run):
    _, as_of, cells = run
    e = I.estimate(PolicyDoc.model_validate(ALIGNED), cells)
    assert e.exact
    assert (e.low_entries, e.low_bytes) == truth(settings, as_of, ALIGNED_SQL)


def test_tier1_range_brackets_owner(settings, run):
    _, as_of, cells = run
    e = I.estimate(PolicyDoc.model_validate(OWNER), cells)
    n, _ = truth(settings, as_of, OWNER_SQL)
    assert not e.exact and e.low_entries <= n <= e.high_entries and e.unevaluated == ["Owner"]


def test_tier2_reads_a_small_table_whole(settings, run):
    _, as_of, cells = run
    total = sum(x.entries for x in cells)
    s = I.sample(make_engine(settings.database), PolicyDoc.model_validate(OWNER), total, budget=total + 10, now=as_of)
    assert s.exact and (int(s.high[0]), int(s.high[1])) == truth(settings, as_of, OWNER_SQL)


def test_tier2_sample_brackets_the_truth(settings, run):
    _, as_of, cells = run
    total = sum(x.entries for x in cells)
    n, _ = truth(settings, as_of, OWNER_SQL)
    s = I.sample(make_engine(settings.database), PolicyDoc.model_validate(OWNER), total, budget=5000,
                 now=as_of, rng=random.Random(1))
    assert not s.exact and s.rows <= 5000 * 1.1
    assert abs(s.high[0] - n) <= max(s.margin[0], 0.05 * n)


def test_tier2_paths(settings, run):
    _, as_of, cells = run
    total = sum(x.entries for x in cells)
    d = PolicyDoc.model_validate({"id": "it_impact", "type": "report", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "tree", "op": "==", "value": "/data/scratch"}, {"attr": "name", "op": "==", "value": "*.dat"}]}}]})
    s = I.sample(make_engine(settings.database), d, total, budget=total + 10, now=as_of)
    with make_engine(settings.database).connect() as c:
        n = c.execute(text("SELECT COUNT(DISTINCT e.id) FROM ENTRIES e JOIN NAMES n ON n.id = e.id "
                           "WHERE e.type = 'file' AND n.name LIKE '%.dat' "
                           "AND this_path(n.parent_id, n.name) LIKE '%/scratch/%'")).scalar()
    assert s.exact and int(s.high[0]) == n


def test_api(client, run, settings):
    oidc_login(client, "dave", "password")
    r = send(client, "POST", f"{API}/impact", {"doc": ALIGNED}).json()
    assert r["available"] and r["exact"] and r["low"]["entries"] > 0
    r = send(client, "POST", f"{API}/impact", {"doc": {**ALIGNED, "id": "../x"}})
    assert r.status_code == 422
    r = send(client, "POST", f"{API}/impact/sample", {"doc": OWNER}).json()
    assert r["rows"] > 0 and r["high"]["entries"] > 0
    client.cookies.clear()
    oidc_login(client, "grace", "password")                 # manager: view only
    assert send(client, "POST", f"{API}/impact", {"doc": ALIGNED}).status_code == 403
    assert send(client, "POST", f"{API}/impact/sample", {"doc": ALIGNED}).status_code == 403


def test_sample_counts_only_directories_a_rule_can_select(settings, run, monkeypatch):
    """Entries are counted only for targeted directories not already ruled out."""
    _, as_of, cells = run
    total = sum(x.entries for x in cells)
    seen: list = []
    real = I._dircounts

    def spy(c, ids, cap, deadline):
        seen.extend(ids)
        assert cap == 1
        return real(c, ids, cap, deadline)
    monkeypatch.setattr(I, "_dircounts", spy)
    d = PolicyDoc.model_validate({"id": "it_impact", "type": "rmdir", "rules": [
        {"name": "r", "fileclasses": ["genomics"], "condition": {"items": [
            {"attr": "last_mod", "op": ">", "value": "1d"}]}}]})
    s = I.sample(make_engine(settings.database), d, total, budget=total + 10, now=as_of)
    assert s.exact and s.unevaluated == []
    with make_engine(settings.database).connect() as c:
        bad = [i for i in seen if not c.execute(text(
            "SELECT 1 FROM ENTRIES WHERE id = :i AND type = 'dir' AND fileclass LIKE '%+genomics+%'"),
            {"i": i}).first()]
        dirs = c.execute(text("SELECT COUNT(*) FROM ENTRIES WHERE type = 'dir'")).scalar()
    assert bad == [] and len(seen) < dirs                     # never a directory no rule targets


def test_sample_of_a_checksum_policy(settings, run):
    _, as_of, cells = run
    total = sum(x.entries for x in cells)
    d = PolicyDoc.model_validate({"id": "it_ck", "type": "checksum", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "last_mod", "op": ">", "value": "1d"},
                  {"attr": "last_success", "op": "==", "value": "0s"}]}}]})
    s = I.sample(make_engine(settings.database), d, total, budget=total + 10, now=as_of)
    assert "Last successful check" in s.unevaluated and s.high[0] > 0     # a range, not a failure
