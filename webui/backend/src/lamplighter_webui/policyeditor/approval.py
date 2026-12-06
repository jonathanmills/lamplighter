# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Who confirms a destructive policy (doc/policy-editor.md, "Who approves").

Users may always delete their own files: POSIX gives them that right, and
Lamplighter respects it (self-service, done as the user, is a separate
design). An editor policy runs as root and deletes data owned by others,
so it needs more gravitas: a data manager identifies what to delete, and
management (policy.approve_large) confirms it. A site may let an
ordinary approver (policy.approve) confirm policies whose per-run limits,
times the most runs their triggers allow a day, are below its thresholds
(``peer_approval``): judged by what a policy can do, never by the impact
estimate. Above an optional ceiling
nothing is accepted at all.
"""

from __future__ import annotations

from dataclasses import dataclass, field

import math

from .schema import PolicyDoc, duration_seconds, size_bytes

NONE = "none"              # needs no approval (not destructive, or disabled)
PEER = "peer"              # any approver (policy.approve): only with peer_approval, below the thresholds
MANAGEMENT = "management"  # management confirms (policy.approve_large): the default
REFUSED = "refused"        # above the site's ceiling: cannot be saved enabled, nor approved


@dataclass(frozen=True)
class Rules:
    peer_approval: bool = False
    peer_max_count_per_day: int = 100_000
    peer_max_volume_per_day: int = 10 * 1024 ** 4
    max_count: int | None = None
    max_volume: int | None = None

    @classmethod
    def from_config(cls, cfg) -> "Rules":
        return cls(peer_approval=cfg.peer_approval, peer_max_count_per_day=cfg.peer_max_count_per_day,
                   peer_max_volume_per_day=size_bytes(cfg.peer_max_volume_per_day),
                   max_count=cfg.max_count, max_volume=size_bytes(cfg.max_volume) if cfg.max_volume else None)

    def describe(self) -> dict:
        return {"peer_approval": self.peer_approval, "peer_max_count_per_day": self.peer_max_count_per_day,
                "peer_max_volume_per_day": self.peer_max_volume_per_day, "max_count": self.max_count,
                "max_volume": self.max_volume}


def runs_per_day(doc: PolicyDoc) -> int:
    """The most runs a day the policy's triggers allow: each trigger checks
    once per check_interval and may start a run each time. A policy with no
    trigger runs only when started by hand: counted as one."""
    return max(1, sum(math.ceil(86400 / duration_seconds(t.check_interval)) for t in doc.triggers))


@dataclass(frozen=True)
class Level:
    level: str
    reasons: list[str] = field(default_factory=list)
    fields: list[str] = field(default_factory=list)      # the form field of each reason

    def as_dict(self) -> dict:
        return {"level": self.level, "reasons": self.reasons}


def _size(n: int) -> str:
    for unit in ("PB", "TB", "GB", "MB", "KB"):
        f = 1024 ** ("KB MB GB TB PB".split().index(unit) + 1)
        if n >= f and n % f == 0:
            return f"{n // f}{unit}"
    return f"{n}B"


def classify(doc: PolicyDoc, rules: Rules) -> Level:
    """The approval this policy needs, and why."""
    t = doc.policy_type
    if not (t.destructive and doc.enabled):
        return Level(NONE)
    # 0 is "unlimited" to the engine (policy_run_cfg.c), the same as unset
    count = doc.params.max_action_count or None
    volume = (size_bytes(doc.params.max_action_volume) or None) if doc.params.max_action_volume else None
    over: list[str] = []
    fields: list[str] = []
    if rules.max_count is not None and (count is None or count > rules.max_count):
        over.append(f"the site allows at most {rules.max_count:,} {t.noun} per run"
                    + ("" if count is not None else ": set a per-run count limit"))
        fields.append("params.max_action_count")
    if t.volume_limit and rules.max_volume is not None and (volume is None or volume > rules.max_volume):
        over.append(f"the site allows at most {_size(rules.max_volume)} per run"
                    + ("" if volume is not None else ": set a per-run volume limit (0B is unlimited)"))
        fields.append("params.max_action_volume")
    if over:
        return Level(REFUSED, over, fields)
    if not rules.peer_approval:
        return Level(MANAGEMENT, ["it deletes data owned by others"])
    runs = runs_per_day(doc)
    per = f" ({runs:,} runs a day at most)" if runs > 1 else ""
    large: list[str] = []
    if count is None:
        large.append("no per-run count limit")
    elif count * runs > rules.peer_max_count_per_day:
        large.append(f"up to {count * runs:,} {t.noun} a day{per}, above {rules.peer_max_count_per_day:,}")
    if t.volume_limit:
        if volume is None:
            large.append("no per-run volume limit")
        elif volume * runs > rules.peer_max_volume_per_day:
            large.append(f"up to {_size(volume * runs)} a day{per}, above {_size(rules.peer_max_volume_per_day)}")
    return Level(MANAGEMENT, large) if large else Level(PEER)
