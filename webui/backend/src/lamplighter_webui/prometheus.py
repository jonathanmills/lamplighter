# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Jobstats from Prometheus, for sites that already scrape them.

The alternative to the spool directory (doc/webui-design.md section 5.4).
Each lamplighter-jobstats run asks Prometheus for the change of the configured
counters since the previous run, grouped by job, target and server, and
turns the answer into the same Interval records as the spool.

The change is exact, with the spool reader's rules (jobstats.py): the
counter's value at the end of the interval minus its value at the start;
a job new on a target counts from zero (its first value is activity, not
a baseline), and so does a counter that went down (Lustre recreated the
job's entry). A job's series is only "new" if its scrape target was up at
the start: after a failed scrape Prometheus marks the target's series
stale, and their return must not count every job's lifetime total, so
that interval is lost, as the spool reader loses a gap. Consecutive
intervals share their edge sample, so they add up to the counter's real
change. Not increase(): it takes a series' first sample as a baseline
(a short job between two scrapes vanishes) and extrapolates the window's
edges (fractional values, intervals that do not add up).

Exporters name metrics and labels differently, so both are mapped in
config.yaml (jobstats.prometheus).
"""

from __future__ import annotations

import logging
import math
import time
from pathlib import Path

import httpx

from .config import JobstatsPrometheus
from .jobstats import MAX_JOB_ID, Interval, SourceStatus, _job_id

log = logging.getLogger(__name__)


def exact_change(selector: str, span: int, group: list[str], up_selector: str, up_on: list[str]) -> str:
    """PromQL: the counters' change over the `span` seconds before the
    query time, summed by `group` (see the module's docstring). With X the
    selector and X0 its value `span` seconds earlier:

    - (X - X0) >= 0: the growth, exact;
    - X and (X - X0) < 0: the counter went down (a reset): from zero;
    - (X unless X0) and on (up_on) (up offset == 1): a series new since
      then, on a target that was scraped then: from zero.

    (Parenthesized throughout: in PromQL, `and` and `unless` bind tighter
    than `or`, comparisons more loosely than `-`.)
    """
    x, x0 = selector, f"{selector} offset {span}s"
    growth = f"(({x} - {x0}) >= 0)"
    reset = f"({x} and (({x} - {x0}) < 0))"
    new = f"(({x} unless {x0}) and on ({', '.join(up_on)}) ({up_selector} offset {span}s == 1))"
    return f"sum by ({', '.join(group)}) ({growth} or {reset} or {new})"


class PrometheusSource:
    STATE = "prometheus"        # jobstats_sources row holding the last query time

    def __init__(self, cfg: JobstatsPrometheus, transport: httpx.BaseTransport | None = None):
        self.cfg = cfg
        headers = {}
        if cfg.bearer_token_file:
            headers["Authorization"] = "Bearer " + Path(cfg.bearer_token_file).read_text().strip()
        self.http = httpx.Client(base_url=cfg.url.rstrip("/"), headers=headers, timeout=cfg.timeout_seconds,
                                 verify=cfg.ca_file or True, transport=transport)

    def _query(self, promql: str, at: int) -> list[dict]:
        r = self.http.get("/api/v1/query", params={"query": promql, "time": str(at)})
        if r.status_code == 400:
            # Prometheus explains a bad query (e.g. a wrong metric mapping) in the body.
            try:
                reason = r.json().get("error", "")
            except ValueError:
                reason = r.text[:200]
            raise ValueError(f"Prometheus rejected {promql!r}: {reason}")
        r.raise_for_status()
        body = r.json()
        if body.get("status") != "success" or body.get("data", {}).get("resultType") != "vector":
            raise ValueError(f"unexpected answer: {body.get('error') or body.get('status')}")
        return body["data"]["result"]

    def collect(self, last: int | None, now: int | None = None) -> tuple[list[Interval], list[SourceStatus]]:
        c = self.cfg
        t1 = (now or int(time.time())) // 60 * 60
        t0 = last if last is not None and t1 - c.max_interval_seconds <= last < t1 else t1 - 60
        state = SourceStatus(self.STATE)
        if t1 <= t0:
            return [], [state]
        span = t1 - t0
        by = [c.job_label, c.target_label, c.source_label]
        found: dict[tuple[str, str, str], Interval] = {}
        servers: dict[str, set[str]] = {}
        try:
            for field_name, selector in c.metrics.items():
                group = by + ([c.op_label] if field_name == "md_ops" and c.op_label else [])
                promql = exact_change(selector, span, group, c.up_selector, c.up_match_labels)
                for sample in self._query(promql, t1):
                    labels = sample.get("metric", {})
                    job = _job_id(str(labels.get(c.job_label, "")))[:MAX_JOB_ID]
                    target = str(labels.get(c.target_label, ""))[:64]
                    source = str(labels.get(c.source_label, "prometheus"))[:255]
                    try:
                        value = float(sample["value"][1])
                    except (KeyError, IndexError, TypeError, ValueError):
                        continue
                    if not job or not target or not math.isfinite(value) or value <= 0:
                        continue
                    n = int(round(value))          # whole numbers already: a guard
                    iv = found.setdefault((source, target, job), Interval(source, target, job, t0, t1))
                    setattr(iv, field_name, getattr(iv, field_name) + n)
                    if field_name == "md_ops" and c.op_label and labels.get(c.op_label):
                        op = str(labels[c.op_label])[:32]
                        iv.op_counts[op] = iv.op_counts.get(op, 0) + n
                    servers.setdefault(source, set()).add(target)
        except (httpx.HTTPError, ValueError) as exc:
            # Keep the previous query time, so the next run covers this gap.
            state.error = f"{type(exc).__name__}: {exc}"[:1000]
            log.warning("prometheus: %s", state.error)
            return [], [state]
        state.last_snapshot = t1
        statuses = [state] + [SourceStatus(s, last_snapshot=t1, targets=sorted(t),
                                           jobs=len({k[2] for k in found if k[0] == s}))
                              for s, t in sorted(servers.items())]
        return [iv for iv in found.values() if not iv.empty], statuses
