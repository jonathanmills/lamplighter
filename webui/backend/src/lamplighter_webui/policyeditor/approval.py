# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Who approves a destructive policy (doc/policy-editor.md, "Who approves").

"Large" is judged by what a policy can do in one run, which is fixed by
its parameters, not by the impact estimate (a guess, and a policy keeps
running): a destructive policy with no per-run limit, or a limit above
the site's threshold, is large. Large ones need management's approval
(policy.approve_large) unless the site turns that off; above an optional
ceiling nothing is accepted at all.
"""

from __future__ import annotations

from dataclasses import dataclass, field

from .schema import PolicyDoc, size_bytes

NONE = "none"              # needs no approval (not destructive, or disabled)
PEER = "peer"              # any approver (policy.approve)
MANAGEMENT = "management"  # policy.approve_large too
REFUSED = "refused"        # above the site's ceiling: cannot be saved enabled, nor approved


@dataclass(frozen=True)
class Rules:
    management_for_large: bool = True
    large_count: int = 100_000
    large_volume: int = 10 * 1024 ** 4
    max_count: int | None = None
    max_volume: int | None = None

    @classmethod
    def from_config(cls, cfg) -> "Rules":
        return cls(management_for_large=cfg.management_for_large, large_count=cfg.large_count,
                   large_volume=size_bytes(cfg.large_volume), max_count=cfg.max_count,
                   max_volume=size_bytes(cfg.max_volume) if cfg.max_volume else None)

    def describe(self) -> dict:
        return {"management_for_large": self.management_for_large, "large_count": self.large_count,
                "large_volume": self.large_volume, "max_count": self.max_count, "max_volume": self.max_volume}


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
    large: list[str] = []
    if count is None:
        large.append("no per-run count limit")
    elif count > rules.large_count:
        large.append(f"more than {rules.large_count:,} {t.noun} per run")
    if t.volume_limit:
        if volume is None:
            large.append("no per-run volume limit")
        elif volume > rules.large_volume:
            large.append(f"more than {_size(rules.large_volume)} per run")
    if large and rules.management_for_large:
        return Level(MANAGEMENT, large)
    return Level(PEER, large)
