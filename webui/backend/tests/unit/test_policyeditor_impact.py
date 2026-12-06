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
