# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policy Editor impact preview, tier 1 logic (no database): bands,
three-valued conditions, the engine's rule choice, and path patterns."""

import pytest

from lamplighter_webui.policyeditor.impact import (AGE_EDGES, DAY, GB, NO_VALUE, SIZE_EDGES, Cell, band_bounds,
                                                   compare, estimate, glob_regex, k_and, k_or, rule_for)
from lamplighter_webui.policyeditor.schema import PolicyDoc


def band_of(x, edges):
    """The band a value falls in (what the collector's CASE computes)."""
    if x < edges[0]:
        return 0
    for k, e in enumerate(edges):
        if x == e:
            return 2 * k + 1
        if k + 1 < len(edges) and x < edges[k + 1]:
            return 2 * k + 2
    return 2 * len(edges)


@pytest.mark.parametrize("edges", [SIZE_EDGES, AGE_EDGES])
def test_bands_partition_the_line(edges):
    for x in [-5, 0, 1, edges[3] - 1, edges[3], edges[3] + 1, edges[-1], edges[-1] + 1, 10 ** 15]:
        lo, hi = band_bounds(band_of(x, edges), edges)
        assert lo <= x <= hi, (x, lo, hi)
    assert band_bounds(NO_VALUE, edges) is None


@pytest.mark.parametrize("op,v,expected", [
    (">", 10, True), (">", 20, False), (">", 15, None),
    (">=", 11, True), (">=", 21, False), ("<", 21, True), ("<", 11, False),
    ("<=", 20, True), ("<=", 10, False), ("==", 15, None), ("==", 5, False), ("!=", 5, True), ("!=", 15, None),
])
def test_compare_on_interval(op, v, expected):
    assert compare(op, 11, 20, v) is expected


def test_point_bands_make_edges_exact():
    gb = band_of(GB, SIZE_EDGES)                       # exactly 1 GB
    above = band_of(GB + 1, SIZE_EDGES)
    lo, hi = band_bounds(gb, SIZE_EDGES)
    assert compare(">", lo, hi, GB) is False and compare(">=", lo, hi, GB) is True
    lo, hi = band_bounds(above, SIZE_EDGES)
    assert compare(">", lo, hi, GB) is True


def test_kleene():
    assert k_and([True, None]) is None and k_and([None, False]) is False and k_and([]) is True
    assert k_or([False, None]) is None and k_or([None, True]) is True and k_or([]) is False


def doc(rules) -> PolicyDoc:
    return PolicyDoc.model_validate({"id": "p", "type": "report", "rules": rules})


def test_rule_choice_is_the_engines():
    d = doc([{"name": "a", "fileclasses": ["x"]}, {"name": "b", "fileclasses": ["y"]}, {"name": "default"}])
    assert rule_for(d, {"y", "x"}).name == "a"          # first rule in order
    assert rule_for(d, {"y"}).name == "b"
    assert rule_for(d, {"z"}).name == "default"
    assert rule_for(doc([{"name": "a", "fileclasses": ["x"]}]), {"z"}) is None


def cell(fc="+genomics+", typ="file", size=2 * GB, access_days=100, modify_days=200, n=10, b=100, cut=False):
    return Cell(fc, cut, typ, band_of(size, SIZE_EDGES), band_of(access_days * DAY, AGE_EDGES),
                band_of(modify_days * DAY, AGE_EDGES), n, b)


def test_estimate_exact_and_ranges():
    cells = [cell(), cell(size=100, n=5, b=5), cell(access_days=45, n=7, b=7), cell(typ="dir", n=99),
             cell(fc="+scratch+", n=1000)]
    aligned = doc([{"name": "r", "fileclasses": ["genomics"], "condition": {"items": [
        {"attr": "last_access", "op": ">", "value": "90d"}, {"attr": "size", "op": ">=", "value": "1GB"}]}}])
    e = estimate(aligned, cells)
    assert e.exact and e.low_entries == 10 and e.low_bytes == 100
    assert e.scope_entries == 10 + 5 + 7 + 1000             # files only: report's scope
    straddle = doc([{"name": "r", "fileclasses": ["genomics"], "condition": {"items": [
        {"attr": "last_access", "op": ">", "value": "100d"}]}}])
    e = estimate(straddle, cells)
    assert (e.low_entries, e.high_entries) == (0, 15)       # 100 days sits inside the 90d-6m band
    owner = doc([{"name": "r", "fileclasses": ["genomics"], "condition": {"items": [
        {"attr": "owner", "op": "==", "value": "bob"}]}}])
    e = estimate(owner, cells)
    assert (e.low_entries, e.high_entries) == (0, 22) and e.unevaluated == ["Owner"]
    either = doc([{"name": "r", "fileclasses": ["genomics"], "condition": {"match": "any", "items": [
        {"attr": "owner", "op": "==", "value": "bob"}, {"attr": "size", "op": ">", "value": "1GB"}]}}])
    e = estimate(either, cells)
    assert (e.low_entries, e.high_entries) == (17, 22)      # size alone settles 17 of them
    assert [r["rule"] for r in e.as_dict()["rules"]] == ["r"]


def test_truncated_class_lists_only_widen_the_range():
    d = doc([{"name": "default"}])
    e = estimate(d, [cell(cut=True, n=3, b=3), cell(n=2, b=2)])
    assert (e.low_entries, e.high_entries, e.truncated_lists) == (2, 5, 3)


def test_missing_times_are_unknown():
    c = cell()
    c.access_band = NO_VALUE
    d = doc([{"name": "default", "condition": {"items": [{"attr": "last_access", "op": ">", "value": "1d"}]}}])
    e = estimate(d, [c])
    assert (e.low_entries, e.high_entries) == (0, 10)


@pytest.mark.parametrize("pattern,path,tree,expected", [
    ("/data/*/x", "/data/a/x", False, True), ("/data/*/x", "/data/a/b/x", False, False),
    ("/data/**/x", "/data/a/b/x", False, True), ("/data/?", "/data/a", False, True),
    ("/data/[ab]", "/data/c", False, False), ("/data/[!ab]", "/data/c", False, True),
    ("/data/scratch", "/data/scratch/u/f", True, True), ("/data/scratch", "/data/scratchy", True, False),
    ("/data/scratch", "/data/scratch", True, True),
])
def test_core_path_patterns(pattern, path, tree, expected):
    assert bool(glob_regex(pattern, whole_tree=tree).match(path)) is expected


def test_rmdir_scope_is_unknown_in_the_histogram():
    """dircount == 0 is not in the histogram: every directory is only 'possibly'."""
    d = PolicyDoc.model_validate({"id": "r", "type": "rmdir", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "last_mod", "op": ">", "value": "30d"}]}}]})
    cells = [cell(typ="dir", modify_days=100, n=7, b=0), cell(typ="dir", modify_days=3, n=2, b=0), cell(n=50)]
    e = estimate(d, cells)
    assert (e.low_entries, e.high_entries, e.scope_entries) == (0, 7, 9)   # files are out of scope
    assert "Directory entries" in e.unevaluated


def test_scope_exactness_is_reported():
    rmdir = PolicyDoc.model_validate({"id": "r", "type": "rmdir", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "last_mod", "op": ">", "value": "30d"}]}}]})
    report = doc([{"name": "default"}])
    cells = [cell(typ="dir", n=3), cell(n=5)]
    assert estimate(rmdir, cells).scope_exact is False
    assert estimate(report, cells).scope_exact is True


def test_dircount_cap():
    from lamplighter_webui.policyeditor.impact import _dircount_cap
    rmdir = lambda items: PolicyDoc.model_validate({"id": "r", "type": "rmdir", "rules": [
        {"name": "default", "condition": {"items": items}}]})
    assert _dircount_cap(rmdir([{"attr": "last_mod", "op": ">", "value": "1d"}])) == 1     # "empty?"
    assert _dircount_cap(doc([{"name": "default", "condition": {"items": [
        {"attr": "dircount", "op": ">=", "value": 10000}]}}])) == 10001


class _FakeConn:
    """Counts per directory; 'slow' times out like max_statement_time, 'boom' is a real error."""
    def __init__(self, counts):
        self.counts = counts

    def execute(self, q, params):
        from sqlalchemy.exc import OperationalError
        d = params["p"]
        if d == "slow":
            raise OperationalError("SELECT", {}, Exception(1969, "Query execution was interrupted"))
        if d == "boom":
            raise OperationalError("SELECT", {}, Exception(1142, "SELECT command denied"))

        class R:
            def scalar(_):
                return min(self.counts[d], int(str(q).split("LIMIT ")[1].split(")")[0]))
        return R()


def test_dircounts_bounded_and_partial():
    import time as _t
    from lamplighter_webui.policyeditor.impact import _dircounts
    c = _FakeConn({"a": 0, "b": 5_000_000, "c": 2})
    out = _dircounts(c, ["a", "slow", "b", "c"], cap=1, deadline=_t.monotonic() + 5)
    assert out == {"a": 0, "b": 1, "c": 1}                    # the timeout loses only its own directory
    with pytest.raises(Exception):
        _dircounts(_FakeConn({}), ["boom"], cap=1, deadline=_t.monotonic() + 5)   # real errors surface
    assert _dircounts(c, ["a", "b"], cap=1, deadline=_t.monotonic() - 1) == {}    # out of time: unevaluated


def test_empty_scope_reads_one_entry():
    from lamplighter_webui.policyeditor.impact import _dircount_cap
    rmdir = PolicyDoc.model_validate({"id": "r", "type": "rmdir", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "last_mod", "op": ">", "value": "1d"}]}}]})
    assert _dircount_cap(rmdir) == 1


def test_sample_never_fails_on_a_status_attribute():
    from lamplighter_webui.policyeditor.impact import Row, row_atom
    from lamplighter_webui.policyeditor.schema import Condition
    row = Row("+genomics+", "file", 10, {"last_mod": 0})
    seen: set = set()
    for attr in ("last_check", "last_success"):
        assert row_atom(Condition(attr=attr, op="==", value="0s"), row, 1000, seen) is None
    assert seen == {"Last check", "Last successful check"}


def test_archive_scope_is_a_range():
    d = PolicyDoc.model_validate({"id": "a", "type": "archive", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "last_mod", "op": ">", "value": "1d"}]}}]})
    e = estimate(d, [cell(n=10, modify_days=100), cell(n=4, modify_days=0)])
    assert (e.low_entries, e.high_entries) == (0, 10)          # HSM status is unknown to the histogram
    assert "HSM status (new or modified, not no_archive)" in e.unevaluated and not e.scope_exact
