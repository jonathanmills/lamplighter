# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""The Prometheus jobstats source against the dev Prometheus.

Needs the optional services ("devenv.sh prometheus"): a real Prometheus
scraping the simulated exporter (devenv/tools/fake_jobstats_exporter.py).
Skipped when they are not running. The checks that need a given event in
Prometheus' history (cp.20007's appearances: every 5 minutes; the
exporter's outage: every 15; rsync.20006's reset: every 20) are skipped
until the services have run that long.
"""

import time

import httpx
import pytest

from lamplighter_webui.config import JobstatsPrometheus
from lamplighter_webui.prometheus import PrometheusSource

pytestmark = pytest.mark.integration
URL = "http://prometheus:9090"
MiB = 1 << 20
METRICS = {"md_ops": "lustre_job_stats_total",
           "read_bytes": "lustre_job_read_bytes_total",
           "write_bytes": "lustre_job_write_bytes_total"}


@pytest.fixture(scope="module")
def prom():
    try:
        ready = httpx.get(URL + "/-/ready", timeout=2).status_code == 200
        series = httpx.get(URL + "/api/v1/query", params={"query": "count(lustre_job_stats_total)"},
                           timeout=2).json()["data"]["result"]
    except (httpx.HTTPError, KeyError, ValueError):
        ready, series = False, []
    if not (ready and series):
        pytest.skip("dev Prometheus is not running (devenv.sh prometheus)")
    return PrometheusSource(JobstatsPrometheus(url=URL, source_label="server", op_label="operation",
                                               metrics=METRICS))


def minute() -> int:
    """The last minute boundary with a scrape after it in Prometheus."""
    return (int(time.time()) - 20) // 60 * 60


def values(prom, selector: str, at: int) -> dict[frozenset, float]:
    """The instant vector at `at`: labels (without the name) -> value."""
    return {frozenset((k, v) for k, v in s["metric"].items() if k != "__name__"): float(s["value"][1])
            for s in prom._query(selector, at)}


def up(prom, at: int) -> bool:
    return any(v == 1 for v in values(prom, "up", at).values())


def history(prom) -> int:
    """Whole minutes of history in Prometheus (up to 30)."""
    t = minute()
    n = 0
    while n < 30 and values(prom, "up", t - 60 * (n + 1)):
        n += 1
    return n


def reference(prom, t0: int, t1: int) -> dict[tuple, dict[str, int]]:
    """What the spool reader's rules give for (t0, t1], from Prometheus'
    instant values at both edges: the difference; a counter that went
    down counts from zero; a series new since t0 counts from zero if its
    target was up at t0, else not at all. By (server, target, job)."""
    out: dict[tuple, dict[str, int]] = {}
    target_up = up(prom, t0)
    for field, sel in METRICS.items():
        before, after = values(prom, sel, t0), values(prom, sel, t1)
        for labels, x1 in after.items():
            if labels in before:
                d = x1 - before[labels] if x1 >= before[labels] else x1
            else:
                d = x1 if target_up else 0
            if d > 0:
                lab = dict(labels)
                key = (lab["server"], lab["target"], lab["jobid"])
                out.setdefault(key, {}).setdefault(field, 0)
                out[key][field] += int(d)
    return out


def collected(prom, t0: int, t1: int) -> dict[tuple, dict[str, int]]:
    ivs, statuses = prom.collect(last=t0, now=t1 + 5)
    assert statuses[0].error is None
    return {(i.source, i.target, i.job_id): {f: getattr(i, f) for f in METRICS if getattr(i, f)} for i in ivs}


@pytest.fixture(scope="module")
def windows(prom):
    """The last minutes, one collect() each (as lamplighter-jobstats runs
    every minute), with their reference"""
    n = history(prom)
    if n < 3:
        pytest.skip("the dev Prometheus has less than 3 minutes of history")
    t = minute()
    edges = [t - 60 * k for k in range(n - 1, -1, -1)]
    return [(t0, t1, collected(prom, t0, t1), reference(prom, t0, t1)) for t0, t1 in zip(edges, edges[1:])]


def test_live_intervals(prom):
    # a window starting where the exporter answered (not in its outage)
    t1 = minute()
    t0 = next((t for t in range(t1 - 180, t1 - 1200, -60) if up(prom, t)), None)
    if t0 is None:
        pytest.skip("the dev Prometheus has less than 3 minutes of history")
    ivs, statuses = prom.collect(last=t0, now=t1 + 5)
    assert statuses[0].source == "prometheus" and statuses[0].error is None
    by = {(i.source, i.target, i.job_id): i for i in ivs}
    rsync = by[("mds1", "lustre-MDT0000", "rsync.20006")]
    assert rsync.md_ops > 0 and {"getattr", "open"} <= set(rsync.op_counts)
    dd = [i for k, i in by.items() if k[2] == "dd.20005" and "-OST" in k[1]]
    assert len(dd) == 4 and all(i.write_bytes > 0 for i in dd)
    assert {s.source for s in statuses} >= {"prometheus", "mds1", "oss1", "oss2"}


def test_each_window_follows_the_spool_rules(windows):
    for t0, t1, got, want in windows:
        assert got == want, f"window ({t0}, {t1}]"


def test_values_are_whole_and_positive(windows):
    for _, _, got, _ in windows:
        assert all(isinstance(v, int) and v > 0 for f in got.values() for v in f.values())


def test_consecutive_windows_add_up_to_the_counter_change(prom, windows):
    # dd.20005 writes steadily: over windows whose edges were all scraped
    # and whose counters never went down (the exporter restarted), the
    # stored sum per target is the counter's change, exactly
    def steady(t0, t1):
        x0, x1 = values(prom, METRICS["write_bytes"], t0), values(prom, METRICS["write_bytes"], t1)
        return all(x1[k] >= v for k, v in x0.items() if k in x1 and dict(k)["jobid"] == "dd.20005")

    run = []
    for t0, t1, got, _ in windows:
        if up(prom, t0) and up(prom, t1) and steady(t0, t1):
            run.append((t0, t1, got))
        elif len(run) >= 2:
            break
        else:
            run = []
    if len(run) < 2:
        pytest.skip("no two consecutive scraped windows yet")
    t_start, t_end = run[0][0], run[-1][1]
    before = values(prom, METRICS["write_bytes"], t_start)
    after = values(prom, METRICS["write_bytes"], t_end)
    for labels, x1 in after.items():
        lab = dict(labels)
        if lab["jobid"] != "dd.20005":
            continue
        stored = sum(g.get((lab["server"], lab["target"], "dd.20005"), {}).get("write_bytes", 0) for _, _, g in run)
        assert stored == x1 - before[labels]


def test_a_job_first_seen_with_its_whole_activity_counts(prom, windows):
    # cp.20007 appears with its 10 MiB already written: increase() counted
    # nothing; now each appearance counts in full, once
    if len(windows) < 10:
        pytest.skip("less than 10 minutes of history (cp.20007 appears every 5)")
    stored = {}
    for _, _, got, _ in windows:
        for (server, target, job), f in got.items():
            if job == "cp.20007" and "-OST" in target:
                stored[target] = stored.get(target, 0) + f["write_bytes"]
    assert len(stored) == 4
    assert all(v > 0 and v % (MiB * 10 // 4) == 0 for v in stored.values())


def test_a_counter_reset_loses_nothing(prom, windows):
    # rsync.20006's entry is recreated every 20 minutes: the window with
    # the reset counts the new counter from zero, never a negative figure
    t1s = [t1 for t0, t1, _, _ in windows
           if any(dict(k)["jobid"] == "rsync.20006" and v < values(prom, "lustre_job_stats_total", t0).get(k, 0)
                  for k, v in values(prom, "lustre_job_stats_total", t1).items())]
    if not t1s:
        pytest.skip("no rsync.20006 reset in the history yet (every 20 minutes)")
    for t0, t1, got, want in windows:
        if t1 in t1s:
            key = ("mds1", "lustre-MDT0000", "rsync.20006")
            assert got[key]["md_ops"] == want[key]["md_ops"] > 0


def test_a_failed_scrape_never_counts_lifetime_totals(prom, windows):
    # the exporter fails for 90 s every 15 minutes: its series go stale and
    # come back; the window starting in the outage is lost (as a gap in the
    # spool), and no window ever holds more than its own minute's writes
    down = [(t0, t1, got) for t0, t1, got, _ in windows if not up(prom, t0)]
    if not down:
        pytest.skip("no exporter outage in the history yet (every 15 minutes)")
    for _, _, got in down:
        assert not any(k[2] == "dd.20005" for k in got)
    per_ost_minute = 16 * MiB / 4 * 60
    for _, _, got, _ in windows:
        for (server, target, job), f in got.items():
            if job == "dd.20005" and "-OST" in target:
                assert f["write_bytes"] <= per_ost_minute * 1.5
