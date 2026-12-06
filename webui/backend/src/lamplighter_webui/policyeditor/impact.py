# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Impact preview: what a policy would select, without scanning ENTRIES on
a request (doc/policy-editor.md, "Impact preview").

Tier 1: the collector keeps a histogram of ENTRIES (impact_hist: entries
and bytes per fileclass list, type, size band, access-age band and
modify-age band, newest run only). A policy is evaluated on every cell
with three-valued logic: a condition is true for the whole cell, false for
the whole cell, or unknown (the cell straddles its threshold, or the
attribute is not in the histogram). The answer is a range, exact when
nothing is unknown.

Tier 2: a bounded sample of ENTRIES (stratified by primary-key range),
on which the whole policy is evaluated, paths and owners included.

Bands: every edge is a band of its own (the values exactly equal to it),
and so is each open interval between edges, so ">" and ">=" are both
exact at an edge. Only non-empty cells are stored, so the extra bands cost
almost nothing.
"""

from __future__ import annotations

import logging
import math
import random
import re
import time
from dataclasses import dataclass, field
from fnmatch import fnmatchcase

from sqlalchemy import bindparam, text
from sqlalchemy.engine import Connection, Engine
from sqlalchemy.exc import OperationalError

from .schema import ATTRIBUTES, Condition, Group, Kind, PolicyDoc, duration_seconds, size_bytes

log = logging.getLogger("lamplighter_webui.policyeditor.impact")
KB, MB, GB, TB = 1 << 10, 1 << 20, 1 << 30, 1 << 40
DAY = 86400
SIZE_EDGES = [0, KB, 4 * KB, 32 * KB, 64 * KB, MB, 16 * MB, 100 * MB, 128 * MB, 512 * MB,
              GB, 4 * GB, 10 * GB, 16 * GB, 100 * GB, TB]
AGE_EDGES = [0, DAY, 7 * DAY, 14 * DAY, 30 * DAY, 60 * DAY, 90 * DAY, 182 * DAY,
             365 * DAY, 2 * 365 * DAY, 3 * 365 * DAY, 5 * 365 * DAY]
NO_VALUE = 255          # band of a NULL attribute (the core cannot match it)
DIRCOUNT_SECONDS = 10.0  # at most this long counting sampled directories' entries
NARROW = 255            # fileclass lists are grouped on their first 255 bytes

# The core's entry type names in config vs. in ENTRIES.type
CONFIG_TO_DB_TYPE = {"file": "file", "directory": "dir", "symlink": "symlink", "char": "chr",
                     "block": "blk", "fifo": "fifo", "socket": "sock"}
INF = math.inf

# --- bands ---------------------------------------------------------------------


def band_sql(expr: str, edges: list[int], prefix: str) -> tuple[str, dict]:
    """CASE expression mapping ``expr`` to its band, and its parameters.

    Band 0: below edges[0]; then for each edge k: band 2k+1 = exactly
    edges[k], band 2k+2 = between edges[k] and edges[k+1] (or above the
    last). NULL: NO_VALUE.
    """
    whens = [f"WHEN {expr} IS NULL THEN {NO_VALUE}", f"WHEN {expr} < :{prefix}0 THEN 0"]
    for k in range(len(edges)):
        whens.append(f"WHEN {expr} = :{prefix}{k} THEN {2 * k + 1}")
        if k + 1 < len(edges):
            whens.append(f"WHEN {expr} < :{prefix}{k + 1} THEN {2 * k + 2}")
    return f"CASE {' '.join(whens)} ELSE {2 * len(edges)} END", {f"{prefix}{k}": e for k, e in enumerate(edges)}


def band_bounds(band: int, edges: list[int]) -> tuple[float, float] | None:
    """The closed integer interval [lo, hi] of a band; None for NO_VALUE."""
    if band == NO_VALUE:
        return None
    if band == 0:
        return (-INF, edges[0] - 1)
    if band % 2 == 1:
        e = edges[(band - 1) // 2]
        return (e, e)
    k = (band - 2) // 2
    lo = edges[k] + 1
    hi = edges[k + 1] - 1 if k + 1 < len(edges) else INF
    return (lo, hi)


def compare(op: str, lo: float, hi: float, v: float) -> bool | None:
    """Does ``x op v`` hold for all (True), none (False) or some (None) x in [lo, hi]?"""
    if op == ">":
        return True if lo > v else False if hi <= v else None
    if op == ">=":
        return True if lo >= v else False if hi < v else None
    if op == "<":
        return True if hi < v else False if lo >= v else None
    if op == "<=":
        return True if hi <= v else False if lo > v else None
    if op == "==":
        return True if lo == hi == v else False if (v < lo or v > hi) else None
    if op == "!=":
        r = compare("==", lo, hi, v)
        return None if r is None else not r
    raise ValueError(op)


# --- three-valued evaluation -----------------------------------------------------

def k_and(values) -> bool | None:
    out: bool | None = True
    for v in values:
        if v is False:
            return False
        if v is None:
            out = None
    return out


def k_or(values) -> bool | None:
    out: bool | None = False
    for v in values:
        if v is True:
            return True
        if v is None:
            out = None
    return out


def eval_group(g: Group, atom) -> bool | None:
    if not g.items:
        return True
    vals = (eval_group(it, atom) if isinstance(it, Group) else atom(it) for it in g.items)
    return k_and(vals) if g.match == "all" else k_or(vals)


def classes_of(fileclass: str) -> set[str]:
    return {c for c in fileclass.split("+") if c}


def rule_for(doc: PolicyDoc, classes: set[str] | None):
    """The engine's choice (policy_case): the first rule targeting one of the
    entry's fileclasses, else the default rule, else none. ``classes`` None:
    unknown (a truncated list), returns the sentinel UNKNOWN_RULE."""
    if classes is None:
        return UNKNOWN_RULE
    default = None
    for r in doc.rules:
        if r.name == "default":
            default = r
            continue
        if classes & set(r.fileclasses):
            return r
    return default


UNKNOWN_RULE = object()


def scope_types(doc: PolicyDoc) -> set[str]:
    """ENTRIES.type values in the policy type's scope."""
    return {CONFIG_TO_DB_TYPE[t] for t in doc.policy_type.scope_types}


def scope_conditions(doc: PolicyDoc) -> list[Condition]:
    """The rest of the type's scope (e.g. dircount == 0), as conditions."""
    return [Condition(attr=a, op=o, value=v) for a, o, v in doc.policy_type.scope_conditions]


def _scope_unknown(doc: PolicyDoc, unevaluated: set[str]) -> bool | None:
    """True, or None when part of the scope is beyond the preview (e.g. a
    file's HSM status): then the policy can only "possibly" select it."""
    label = doc.policy_type.scope_unknown
    if label:
        unevaluated.add(label)
        return None
    return True


# --- tier 1: the histogram --------------------------------------------------------

HIST_ATTRS = {"size", "last_access", "last_mod", "type"}


@dataclass
class Cell:
    fileclass: str
    cut: bool          # the list was longer than NARROW: classes unknown
    type: str
    size_band: int
    access_band: int
    modify_band: int
    entries: int
    bytes: int


def hist_atom(c: Condition, cell: Cell, unevaluated: set[str]) -> bool | None:
    a = ATTRIBUTES[c.attr]
    if c.attr == "type":
        return (cell.type == CONFIG_TO_DB_TYPE[c.value]) == (c.op == "==")
    if c.attr == "size":
        b = band_bounds(cell.size_band, SIZE_EDGES)
        return None if b is None else compare(c.op, b[0], b[1], size_bytes(c.value))
    if c.attr in ("last_access", "last_mod"):
        b = band_bounds(cell.access_band if c.attr == "last_access" else cell.modify_band, AGE_EDGES)
        return None if b is None else compare(c.op, b[0], b[1], duration_seconds(c.value))
    unevaluated.add(a.label)
    return None


@dataclass
class Estimate:
    low_entries: int = 0
    high_entries: int = 0
    low_bytes: int = 0
    high_bytes: int = 0
    scope_entries: int = 0      # entries of the policy's types that may be in its scope
    scope_bytes: int = 0
    scope_exact: bool = True    # False: part of the scope (e.g. dircount == 0) is unknown here
    rules: dict[str, list[int]] = field(default_factory=dict)   # name -> [low_n, high_n, low_b, high_b]
    unevaluated: list[str] = field(default_factory=list)
    truncated_lists: int = 0    # entries whose fileclass list was too long to read

    @property
    def exact(self) -> bool:
        return self.low_entries == self.high_entries and self.low_bytes == self.high_bytes

    def as_dict(self) -> dict:
        return {"low": {"entries": self.low_entries, "bytes": self.low_bytes},
                "high": {"entries": self.high_entries, "bytes": self.high_bytes},
                "exact": self.exact, "scope": {"entries": self.scope_entries, "bytes": self.scope_bytes,
                                               "exact": self.scope_exact},
                "rules": [{"rule": k, "low": {"entries": v[0], "bytes": v[2]},
                           "high": {"entries": v[1], "bytes": v[3]}} for k, v in self.rules.items()],
                "unevaluated": self.unevaluated, "truncated_lists": self.truncated_lists}


def estimate(doc: PolicyDoc, cells: list[Cell]) -> Estimate:
    """Tier 1: the policy on every histogram cell."""
    est = Estimate(rules={r.name: [0, 0, 0, 0] for r in doc.rules})
    types = scope_types(doc)
    scope = scope_conditions(doc)
    unevaluated: set[str] = set()
    for cell in cells:
        if cell.type not in types:
            continue
        in_scope = k_and([_scope_unknown(doc, unevaluated)] + [hist_atom(c, cell, unevaluated) for c in scope])
        if in_scope is False:
            continue
        if in_scope is None:
            est.scope_exact = False
        est.scope_entries += cell.entries
        est.scope_bytes += cell.bytes
        rule = rule_for(doc, None if cell.cut else classes_of(cell.fileclass))
        if rule is None:
            continue
        if rule is UNKNOWN_RULE:
            est.truncated_lists += cell.entries
            est.high_entries += cell.entries
            est.high_bytes += cell.bytes
            continue
        v = k_and([in_scope, eval_group(rule.condition, lambda c: hist_atom(c, cell, unevaluated))])
        tally = est.rules[rule.name]
        if v is True:
            est.low_entries += cell.entries
            est.low_bytes += cell.bytes
            tally[0] += cell.entries
            tally[2] += cell.bytes
        if v is not False:
            est.high_entries += cell.entries
            est.high_bytes += cell.bytes
            tally[1] += cell.entries
            tally[3] += cell.bytes
    est.unevaluated = sorted(unevaluated)
    return est


def histogram_query(now: int) -> tuple[str, dict]:
    """The collector's per-range GROUP BY (``{range}`` to fill in)."""
    size_case, sp = band_sql("size", SIZE_EDGES, "s")
    acc_case, ap = band_sql(f"(:now - CAST(last_access AS SIGNED))", AGE_EDGES, "a")
    mod_case, mp = band_sql(f"(:now - CAST(last_mod AS SIGNED))", AGE_EDGES, "m")
    q = (f"SELECT LEFT(COALESCE(fileclass, ''), {NARROW}) AS fc, LENGTH(fileclass) > {NARROW} AS cut, "
         f"type, {size_case} AS sb, {acc_case} AS ab, {mod_case} AS mb, "
         "COUNT(*) AS n, COALESCE(SUM(size), 0) AS b FROM ENTRIES WHERE {range} GROUP BY 1, 2, 3, 4, 5, 6")
    return q, {**sp, **ap, **mp, "now": now}


def collect(source: Engine, now: int, workers: int, setup) -> list[dict]:
    """One parallel scan of ENTRIES into histogram cells (the collector)."""
    from ..parallel import map_ranges, where
    query, params = histogram_query(now)
    tmp = "lamplighter_impact_acc"

    def start(c):
        if setup:
            setup(c)
        c.execute(text(f"DROP TEMPORARY TABLE IF EXISTS {tmp}"))
        c.execute(text(f"CREATE TEMPORARY TABLE {tmp} (fc VARBINARY({NARROW}), cut TINYINT, type VARCHAR(8), "
                       "sb TINYINT UNSIGNED, ab TINYINT UNSIGNED, mb TINYINT UNSIGNED, "
                       "n BIGINT UNSIGNED, b BIGINT UNSIGNED, UNIQUE KEY (fc, cut, type, sb, ab, mb)) "
                       "ENGINE=MEMORY"))

    def scan(c, r):
        cond, rp = where(r)
        c.execute(text(f"INSERT INTO {tmp} (fc, cut, type, sb, ab, mb, n, b) " + query.replace("{range}", cond)
                       + " ON DUPLICATE KEY UPDATE n = n + VALUES(n), b = b + VALUES(b)"), {**params, **rp})

    def finish(c):
        rows = c.execute(text(f"SELECT fc, cut, type, sb, ab, mb, n, b FROM {tmp}")).all()
        c.execute(text(f"DROP TEMPORARY TABLE IF EXISTS {tmp}"))
        return rows

    acc: dict[tuple, list[int]] = {}
    for part in map_ranges(source, workers, scan, start, finish):
        for fc, cut, typ, sb, ab, mb, n, b in part:
            key = (_s(fc), int(cut or 0), _s(typ), int(sb), int(ab), int(mb))
            cell = acc.setdefault(key, [0, 0])
            cell[0] += int(n)
            cell[1] += int(b)
    return [{"fileclass": k[0], "cut": k[1], "type": k[2], "sb": k[3], "ab": k[4], "mb": k[5],
             "entries": v[0], "bytes": v[1]} for k, v in acc.items()]


def _s(v) -> str:
    return v.decode("utf-8", "replace") if isinstance(v, (bytes, bytearray)) else ("" if v is None else str(v))


_CACHE: dict[int, tuple[int, list[Cell]]] = {}


def load_cells(store: Engine) -> tuple[int, int, list[Cell]] | None:
    """(run id, as of, cells) of the newest run with a histogram; cached per run."""
    with store.connect() as c:
        row = c.execute(text("SELECT r.id, UNIX_TIMESTAMP(r.finished_at) FROM collector_runs r "
                             "WHERE r.status = 'ok' AND EXISTS (SELECT 1 FROM impact_hist h WHERE h.run_id = r.id) "
                             "ORDER BY r.id DESC LIMIT 1")).first()
        if row is None:
            return None
        run_id, as_of = int(row[0]), int(row[1])
        if run_id not in _CACHE:
            rows = c.execute(text("SELECT fileclass, cut, type, size_band, access_band, modify_band, entries, bytes "
                                  "FROM impact_hist WHERE run_id = :r"), {"r": run_id}).all()
            _CACHE.clear()
            _CACHE[run_id] = (as_of, [Cell(_s(r[0]), bool(r[1]), _s(r[2]), int(r[3]), int(r[4]), int(r[5]),
                                           int(r[6]), int(r[7])) for r in rows])
    as_of, cells = _CACHE[run_id]
    return run_id, as_of, cells


# --- tier 2: sampling ---------------------------------------------------------------

PATH_ATTRS = {"path", "tree", "name", "iname"}
# Not read by the sample: depth and the Lustre attributes, and a status
# manager's own information (its columns exist only once the policy is ready)
SAMPLE_UNSUPPORTED = {"depth", "ost_pool", "ost_index", "last_check", "last_success"}
_COLUMNS = {"owner": "uid", "group": "gid", "nlink": "nlink", "projid": "projid", "dircount": "dircount"}
_TIME_COLUMNS = {"last_access": "last_access", "last_mod": "last_mod", "creation": "creation_time",
                 "last_mdchange": "last_mdchange"}


def glob_regex(pattern: str, whole_tree: bool = False) -> re.Pattern:
    """The core's path patterns: '*' and '?' stay within one component, '**'
    crosses them (rbh_boolexpr.c). ``whole_tree``: also match below."""
    out, i = [], 0
    while i < len(pattern):
        ch = pattern[i]
        if pattern.startswith("**", i):
            out.append(".*")
            i += 2
            continue
        if ch == "*":
            out.append("[^/]*")
        elif ch == "?":
            out.append("[^/]")
        elif ch == "[":
            j = pattern.find("]", i + 1)
            if j < 0:
                out.append(re.escape(ch))
            else:
                body = pattern[i + 1:j].replace("\\", "\\\\")
                out.append("[" + ("^" + body[1:] if body.startswith("!") else body) + "]")
                i = j
        else:
            out.append(re.escape(ch))
        i += 1
    return re.compile("".join(out) + ("(/.*)?" if whole_tree else "") + r"\Z")


@dataclass
class Row:
    fileclass: str
    type: str
    size: int | None
    values: dict           # column -> value
    name: str | None = None
    path: str | None = None


def row_atom(c: Condition, row: Row, now: int, unevaluated: set[str]) -> bool | None:
    a = ATTRIBUTES[c.attr]
    if (c.attr in SAMPLE_UNSUPPORTED or a.status or (c.attr == "dircount" and "dircount" not in row.values)
            or (a.kind is Kind.DURATION and c.attr not in _TIME_COLUMNS)
            or (a.kind is Kind.INT and c.attr not in _COLUMNS)):
        unevaluated.add(a.label)              # never a KeyError: unknown here means unevaluated
        return None
    if c.attr == "type":
        return (row.type == CONFIG_TO_DB_TYPE[c.value]) == (c.op == "==")
    if a.kind in (Kind.PATTERN, Kind.NAME):
        if c.attr in ("name", "iname"):
            v = row.name
        elif c.attr in ("path", "tree"):
            v = row.path
        else:
            v = row.values.get(_COLUMNS[c.attr])
        if v is None:
            return False                       # the core cannot match a missing attribute
        if c.attr == "iname":
            hit = fnmatchcase(v.lower(), str(c.value).lower())
        elif c.attr in ("path", "tree"):
            hit = bool(glob_regex(str(c.value), whole_tree=c.attr == "tree").match(v))
        else:
            hit = fnmatchcase(v, str(c.value))
        return hit == (c.op == "==")
    if c.attr == "size":
        x, v = row.size, size_bytes(c.value)
    elif a.kind is Kind.DURATION:
        t = row.values.get(_TIME_COLUMNS[c.attr])
        if t is None:
            return False
        x, v = now - int(t), duration_seconds(c.value)
    else:
        x, v = row.values.get(_COLUMNS[c.attr]), int(c.value)
    if x is None:
        return False
    return compare(c.op, x, x, v)


def needs_dircount(doc: PolicyDoc) -> bool:
    from .schema import _conditions
    return (any(a == "dircount" for a, _, _ in doc.policy_type.scope_conditions)
            or any(c.attr == "dircount" for r in doc.rules for c in _conditions(r.condition)))


def _row_of(r, named: tuple[str | None, str | None]) -> "Row":
    row = Row(_s(r[1]), _s(r[2]), None if r[3] is None else int(r[3]),
              {"uid": _s(r[4]), "gid": _s(r[5]), "last_access": r[6], "last_mod": r[7],
               "creation_time": r[8], "last_mdchange": r[9], "nlink": r[10], "projid": r[11]})
    row.name, row.path = named
    return row


def _dircounts(c: Connection, dir_ids: list, cap: int, deadline: float) -> dict:
    """Entries per sampled directory, counted up to ``cap`` at most: one
    indexed range read of NAMES (parent_id) with a LIMIT per directory, so a
    directory with millions of children costs no more than a small one.
    cap 1 answers "empty?"; otherwise cap is one more than the largest number
    a rule compares dircount with, which keeps every comparison exact.
    Directories not done by ``deadline``, or whose statement hits its time
    cap, are left out (unevaluated); the others keep their result.
    """
    out: dict = {}
    q = text(f"SELECT COUNT(*) FROM (SELECT 1 FROM NAMES WHERE parent_id = :p LIMIT {int(cap)}) t")
    for d in dir_ids:
        if time.monotonic() > deadline:
            log.warning("impact sample: %d directories left uncounted (time budget)", len(dir_ids) - len(out))
            break
        try:
            out[d] = int(c.execute(q, {"p": d}).scalar())
        except OperationalError as e:
            if not _statement_timeout(e):
                raise
            log.warning("impact sample: counting a directory's entries timed out")
    return out


def _statement_timeout(e: OperationalError) -> bool:
    """MariaDB's max_statement_time (error 1969)."""
    return bool(getattr(e, "orig", None) and getattr(e.orig, "args", (None,))[0] == 1969)


def _dircount_cap(doc: PolicyDoc) -> int:
    """How many entries to read per directory at most: 1 when the scope
    requires an empty directory (one entry decides; rules then only ever see
    0), else one more than the largest number a rule compares dircount with."""
    from .schema import _conditions
    if any(a == "dircount" and o == "==" and int(v) == 0 for a, o, v in doc.policy_type.scope_conditions):
        return 1
    values = [int(v) for a, _, v in doc.policy_type.scope_conditions if a == "dircount"]
    values += [int(c.value) for r in doc.rules for c in _conditions(r.condition) if c.attr == "dircount"]
    return max(values, default=0) + 1


def needs_paths(doc: PolicyDoc) -> bool:
    from .schema import _conditions
    return any(c.attr in PATH_ATTRS for r in doc.rules for c in _conditions(r.condition))


@dataclass
class Sample:
    rows: int = 0
    strata: int = 0
    exact: bool = False          # the whole table was read
    seconds: float = 0.0
    low: list[float] = field(default_factory=lambda: [0.0, 0.0])    # [entries, bytes] estimates
    high: list[float] = field(default_factory=lambda: [0.0, 0.0])
    margin: list[float] = field(default_factory=lambda: [0.0, 0.0])  # 95 % half-width (on high)
    unevaluated: list[str] = field(default_factory=list)
    total_entries: int = 0

    def as_dict(self) -> dict:
        r = lambda x: int(round(x))
        return {"rows": self.rows, "strata": self.strata, "exact": self.exact, "seconds": round(self.seconds, 2),
                "low": {"entries": r(self.low[0]), "bytes": r(self.low[1])},
                "high": {"entries": r(self.high[0]), "bytes": r(self.high[1])},
                "margin": {"entries": r(self.margin[0]), "bytes": r(self.margin[1])},
                "unevaluated": self.unevaluated, "total_entries": self.total_entries}


_SELECT = ("SELECT id, fileclass, type, size, uid, gid, last_access, last_mod, creation_time, last_mdchange, "
           "nlink, projid FROM ENTRIES")


def _rows(c: Connection, where: str, params: dict, limit: int) -> list:
    return c.execute(text(f"{_SELECT} WHERE {where} ORDER BY id LIMIT {int(limit)}"), params).all()


def _attach_paths(c: Connection, rows: list, fs_root: str) -> dict[bytes, tuple[str, str]]:
    """name and absolute path per id (one of its names, for hard links).

    Walks NAMES upward level by level, in batched lookups by id (indexed),
    sharing ancestors between rows: no stored function, and the cost grows
    with the sample and the tree depth, not with the filesystem.
    """
    q = text("SELECT id, parent_id, name FROM NAMES WHERE id IN :ids").bindparams(bindparam("ids", expanding=True))
    link: dict[bytes, tuple[bytes | None, str]] = {}       # id -> (parent id, name)

    def fetch(ids) -> None:
        ids = [i for i in dict.fromkeys(ids) if i is not None and i not in link]
        for k in range(0, len(ids), 500):
            for id_, parent, name in c.execute(q, {"ids": ids[k:k + 500]}).all():
                link.setdefault(id_, (parent, _s(name)))

    level = [r[0] for r in rows]
    fetch(level)
    for _ in range(256):                       # the tree's depth bounds this
        parents = [link[i][0] for i in level if i in link]
        missing = [p for p in parents if p is not None and p not in link]
        if not missing:
            break
        fetch(missing)
        level = missing
    out: dict[bytes, tuple[str, str]] = {}
    root = fs_root.rstrip("/")
    for r in rows:
        if r[0] not in link:
            continue
        parts, cur, seen = [], r[0], 0
        while cur in link and seen < 256:      # up to the root, which has no NAMES row
            parent, name = link[cur]
            parts.append(name)
            cur, seen = parent, seen + 1
        out[r[0]] = (link[r[0]][1], root + "/" + "/".join(reversed(parts)))
    return out


def sample(source: Engine, doc: PolicyDoc, total_entries: int, budget: int = 20_000, strata: int = 100,
           statement_seconds: float = 2.0, now: int | None = None, rng: random.Random | None = None) -> Sample:
    """Tier 2: evaluate the whole policy on a bounded, stratified sample."""
    from ..parallel import split
    t0 = time.monotonic()
    now = now or int(time.time())
    rng = rng or random.Random()
    out = Sample(total_entries=total_entries)
    types = scope_types(doc)
    scope = scope_conditions(doc)
    paths = needs_paths(doc)
    counts = needs_dircount(doc)
    unevaluated: set[str] = set()
    with source.connect() as c:
        c.execute(text(f"SET SESSION max_statement_time = {float(statement_seconds)}"))
        fs_root = _s(c.execute(text("SELECT value FROM VARS WHERE varname = 'FS_Path'")).scalar()) or "/"
        if total_entries <= budget:
            groups = [_rows(c, "TRUE", {}, budget + 1)]
            out.exact = len(groups[0]) <= budget
            if not out.exact:
                groups[0] = groups[0][:budget]
        else:
            ranges = split(c, strata)
            per = max(1, budget // len(ranges))
            groups = []
            weights = []
            for lo, hi in ranges:
                # a short run of consecutive rows, from a start chosen at
                # random by rank (not by key: text ids leave gaps)
                a, b, est = _random_run(c, lo, hi, per, rng)
                weights.append(_range_rows(c, lo, hi))
                conds, params = [], {}
                if a is not None:
                    conds.append("id >= :a")
                    params["a"] = a
                if b is not None:
                    conds.append("id < :b")
                    params["b"] = b
                groups.append(_rows(c, " AND ".join(conds) or "TRUE", params, per))
        named = _attach_paths(c, [r for g in groups for r in g], fs_root) if paths else {}
        rows = [[_row_of(r, named.get(r[0], (None, None)) if paths else (None, None)) for r in g] for g in groups]
        if counts:
            # Count entries only where it can change the answer: directories a
            # rule targets whose other conditions do not already rule them out.
            todo = []
            for g, rs in zip(groups, rows):
                for r, row in zip(g, rs):
                    if row.type != "dir" or row.type not in types:
                        continue
                    rule = rule_for(doc, classes_of(row.fileclass))
                    if rule is None:
                        continue
                    scratch: set[str] = set()
                    pre = k_and([k_and(row_atom(x, row, now, scratch) for x in scope),
                                 eval_group(rule.condition, lambda x: row_atom(x, row, now, scratch))])
                    if pre is not False:
                        todo.append((r[0], row))
            counted = _dircounts(c, [i for i, _ in todo], _dircount_cap(doc), time.monotonic() + DIRCOUNT_SECONDS)
            for i, row in todo:
                if i in counted:
                    row.values["dircount"] = counted[i]          # absent: unevaluated

    per_stratum = []
    for g, rs in zip(groups, rows):
        acc = [len(g), 0, 0, 0, 0, 0]     # rows, low n, high n, low bytes, high bytes, high bytes^2
        for row in rs:
            if row.type not in types:
                continue
            # the rule first: the scope is looked at only where it can matter,
            # so an uncounted directory no rule selects is not "unevaluated"
            rule = rule_for(doc, classes_of(row.fileclass))
            if rule is None:
                continue
            rv = eval_group(rule.condition, lambda cnd: row_atom(cnd, row, now, unevaluated))
            if rv is False:
                continue
            v = k_and([_scope_unknown(doc, unevaluated), k_and(row_atom(cnd, row, now, unevaluated) for cnd in scope), rv])
            size = row.size or 0
            if v is True:
                acc[1] += 1
                acc[3] += size
            if v is not False:
                acc[2] += 1
                acc[4] += size
                acc[5] += size * size
        per_stratum.append(acc)

    out.rows = sum(s[0] for s in per_stratum)
    out.strata = len(per_stratum)
    out.unevaluated = sorted(unevaluated)
    out.seconds = time.monotonic() - t0
    if out.exact or not out.rows:
        out.low = [sum(s[1] for s in per_stratum), sum(s[3] for s in per_stratum)]
        out.high = [sum(s[2] for s in per_stratum), sum(s[4] for s in per_stratum)]
        return out
    # Each stratum's rate, weighted by its share of the table (InnoDB's
    # estimate of its rows), scaled to the collector's entry count.
    w_total = sum(weights) or 1
    w = [x / w_total for x in weights]
    rates = [[s[k] / s[0] if s[0] else 0.0 for k in (1, 2, 3, 4)] for s in per_stratum]
    means = [sum(wi * r[k] for wi, r in zip(w, rates)) for k in range(4)]
    out.low = [means[0] * total_entries, means[2] * total_entries]
    out.high = [means[1] * total_entries, means[3] * total_entries]
    # 95 % margin: each stratum is one cluster of consecutive (correlated)
    # rows, so the variance comes from differences between neighbouring
    # strata (collapsed strata; conservative).
    for j, k in ((0, 1), (1, 3)):
        var = 0.0
        for i in range(0, len(rates) - 1, 2):
            wa, wb = w[i], w[i + 1]
            var += (wa + wb) ** 2 * (rates[i][k] - rates[i + 1][k]) ** 2 / 4
        out.margin[j] = 1.96 * math.sqrt(var) * total_entries
    return out


def _range_rows(c: Connection, lo: bytes | None, hi: bytes | None) -> int:
    """InnoDB's estimate of the rows in [lo, hi) (a few index dives)."""
    import json
    conds, params = [], {}
    if lo is not None:
        conds.append("id >= :lo")
        params["lo"] = lo
    if hi is not None:
        conds.append("id < :hi")
        params["hi"] = hi
    plan = c.execute(text("EXPLAIN FORMAT=JSON SELECT 1 FROM ENTRIES WHERE " + (" AND ".join(conds) or "TRUE")),
                     params).scalar()
    return max(1, int(json.loads(plan)["query_block"]["table"].get("rows", 1)))


def _random_run(c: Connection, lo: bytes | None, hi: bytes | None, per: int,
                rng: random.Random) -> tuple[bytes | None, bytes | None, int]:
    """A small key range [a, b) inside [lo, hi), holding about ``per`` rows,
    chosen at random in proportion to rows: halve the key range, pick a half
    with probability proportional to InnoDB's row estimate, repeat."""
    lo_k = lo if lo is not None else c.execute(text("SELECT id FROM ENTRIES ORDER BY id LIMIT 1")).scalar()
    hi_k = hi if hi is not None else c.execute(text("SELECT id FROM ENTRIES ORDER BY id DESC LIMIT 1")).scalar()
    if lo_k is None or hi_k is None:
        return lo, hi, 0
    width = max(len(lo_k), len(hi_k)) + 1
    num = lambda k: int.from_bytes(k.ljust(width, b"\0"), "big")
    key = lambda n: n.to_bytes(width, "big").rstrip(b"\0") or b"\0"
    x, y = num(lo_k), num(hi_k) + (1 if hi is None else 0)
    est = _range_rows(c, key(x), key(y))
    for _ in range(80):
        if est <= 2 * per or y - x < 2:
            break
        m = (x + y) // 2
        left, right = _range_rows(c, key(x), key(m)), _range_rows(c, key(m), key(y))
        if left <= 1 and right <= 1:
            break
        if left <= 1:
            x, est = m, right
        elif right <= 1:
            y, est = m, left
        elif rng.random() < left / (left + right):
            y, est = m, left
        else:
            x, est = m, right
    a = None if (lo is None and x == num(lo_k)) else key(x)
    b = None if (hi is None and y >= num(hi_k)) else key(y)
    return a, b, est
