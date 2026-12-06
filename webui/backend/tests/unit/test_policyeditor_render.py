# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policy Editor: documents -> config text (golden files), summary, line map.

The golden files in tests/golden/policyeditor are also run through the
core's real parser (test_policyeditor_realparser.py). To regenerate them
after an intended change in the output: UPDATE_GOLDEN=1 pytest ...
"""

import json
import os
from pathlib import Path

import pytest

from lamplighter_webui.policyeditor.render import (HEADER, canonical_json, embedded_doc, render,
                                                   render_index, summary)
from lamplighter_webui.policyeditor.schema import PolicyDoc

GOLDEN = Path(__file__).parent.parent / "golden" / "policyeditor"
CASES = sorted(p.stem for p in GOLDEN.glob("*.json"))


def load(name: str) -> PolicyDoc:
    return PolicyDoc.model_validate(json.loads((GOLDEN / f"{name}.json").read_text()))


@pytest.mark.parametrize("case", CASES)
def test_golden(case):
    text = render(load(case)).text
    conf = GOLDEN / f"{case}.conf"
    if os.environ.get("UPDATE_GOLDEN"):
        conf.write_text(text)
    assert text == conf.read_text(), f"{case}: rendering changed (UPDATE_GOLDEN=1 if intended)"


@pytest.mark.parametrize("case", CASES)
def test_deterministic_and_round_trips(case):
    doc = load(case)
    a, b = render(doc).text, render(PolicyDoc.model_validate(json.loads(canonical_json(doc)))).text
    assert a == b
    dumped = doc.model_dump(mode="json")
    if dumped["params"].get("archive_id") is None:
        dumped["params"].pop("archive_id", None)          # left out while unset (see canonical_json)
    assert embedded_doc(a) == dumped
    assert a.startswith(HEADER)


def test_line_map_points_at_fields():
    r = render(load("good_full"))
    lines = r.text.splitlines()
    for i, line in enumerate(lines, 1):
        if "target_fileclass = genomics" in line:
            assert r.field_at(i) == "rules[0].fileclasses[1]"
        if "high_threshold_pct" in line:
            assert r.field_at(i) == "triggers[1].high_pct"
        if line.strip().startswith("condition {"):
            assert r.field_at(i) in ("rules[0].condition", "rules[1].condition")
    assert r.field_at(0) is None and r.field_at(len(lines) + 1) is None


def test_summary():
    s = summary(load("good_full"))
    assert s == ("Report policy stale_scratch: Old scratch files, for the data managers. "
                 "Rule stale: Logs (and changes nothing) files in fileclasses scratch or genomics, "
                 "if last accessed more than 30 days ago and (owner is bob or size at least 1 GB). "
                 "Rule default: Logs (and changes nothing) files that no other rule targets, if type is file. "
                 "Runs every 1 hour; and when the filesystem is more than 90% full, until it is down to "
                 "82.5% (checked every 5 minutes). Each run stops after 1000 files or 10 TB.")
    assert "No trigger: it runs only when started by hand" in summary(load("good_minimal"))
    s = summary(load("good_all_attributes"))
    assert "path matches /data/**/tmp" in s and "not under /data/scratch/keep" in s
    assert "name (any case) does not match core.[0-9]*" in s


def test_disabled_summary():
    doc = load("good_minimal").model_copy(update={"enabled": False})
    assert "Disabled" in summary(doc)


def test_index():
    text = render_index(["zeta", "alpha"])
    assert text.startswith(HEADER)
    assert text.endswith('%include "alpha.conf"\n%include "zeta.conf"\n')
    assert render_index([]).count("%include") == 0


def test_embedded_doc_garbage():
    assert embedded_doc("# lamplighter-policy-doc: !!!notbase64\n") is None
    assert embedded_doc("define_policy x {}\n") is None
