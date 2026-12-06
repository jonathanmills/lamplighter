# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policy Editor, layer 2: generated config through the core's real parser.

Runs wherever a built ``lamplighter`` is available (the dev web UI
container mounts the workbench's build; set LAMPLIGHTER_CORE_BINARY and
LAMPLIGHTER_CORE_CONFIG elsewhere) and skips otherwise. The main config
must contain %include "/var/lib/lamplighter/policies.d/index.conf" and
define the fileclasses the golden files use (webui/devenv/engine/).

- every good_* golden file is accepted, alone and all together;
- every reject_* golden file is refused, with a message naming the problem;
- a few hundred random documents that pass the schema are all accepted
  (the property: schema-valid implies parser-valid).
"""

import json
import os
import random
from pathlib import Path

import pytest

from lamplighter_webui.policyeditor.checker import CoreSyntaxChecker
from lamplighter_webui.policyeditor.reconcile import Editor
from lamplighter_webui.policyeditor.schema import (ATTRIBUTES, DURATION_UNITS, ENTRY_TYPES, Kind,
                                                   PolicyDoc, SIZE_UNITS)

BINARY = os.environ.get("LAMPLIGHTER_CORE_BINARY", "/build/lamplighter/src/robinhood/lamplighter")
MAIN = os.environ.get("LAMPLIGHTER_CORE_CONFIG", "/devenv/engine/lamplighter-policies.conf")
LIBS = os.environ.get("LAMPLIGHTER_CORE_LIBS", "/build/lamplighter/src/modules/.libs")
GOLDEN = Path(__file__).parent.parent / "golden" / "policyeditor"
FILECLASSES = ["scratch", "genomics", "big_files", "small_files", "outsized"]   # devenv config

pytestmark = pytest.mark.skipif(not (os.access(BINARY, os.X_OK) and os.path.exists(MAIN)),
                                reason="no lamplighter build to check against")


@pytest.fixture(scope="module")
def checker():
    return CoreSyntaxChecker(binary=BINARY, main_config=MAIN, managed_dir="/var/lib/lamplighter/policies.d",
                             extra_env={"LD_LIBRARY_PATH": LIBS})


def golden(prefix: str, lustre: bool = False) -> list[PolicyDoc]:
    """Golden documents; those named *_lustre_* need a Lustre build of the core."""
    return [PolicyDoc.model_validate(json.loads(p.read_text())) for p in sorted(GOLDEN.glob(f"{prefix}*.json"))
            if ("_lustre_" in p.name) == lustre]


def test_good_golden_files_alone_and_together(checker):
    docs = golden("good_")
    assert docs
    for d in docs:
        r = checker.validate(Editor.files_for([d]))
        assert r.ok, (d.id, r.errors, r.output)
    r = checker.validate(Editor.files_for(docs))
    assert r.ok, r.output


def test_empty_index(checker):
    assert checker.validate(Editor.files_for([])).ok


EXPECT = {
    "unknown_class": "unknown fileclass 'no_such_class'",
    "lustre_only": "ost_pool",
    "alert": "Duplicate definition of policy 'alert'",
}


@pytest.mark.parametrize("doc", golden("reject_"), ids=lambda d: d.id)
def test_reject_golden_files(checker, doc):
    r = checker.validate(Editor.files_for([doc]))
    assert not r.ok and r.available
    assert any(EXPECT[doc.id] in e.message for e in r.errors), r.output


def test_scanner_level_errors_are_reported(checker):
    files = Editor.files_for(golden("good_minimal"))
    files["log_everything.conf"] += "this is { not config\n"
    r = checker.validate(files)
    assert not r.ok and r.errors


def test_unknown_parameter_warning_fails(checker):
    files = Editor.files_for(golden("good_minimal"))
    files["log_everything.conf"] = files["log_everything.conf"].replace(
        "    default_action = common.log;", "    default_action = common.log;\n    frobnicate = yes;")
    r = checker.validate(files)
    assert not r.ok
    assert any("frobnicate" in e.message for e in r.errors)


def _value(rng: random.Random, kind: Kind, name: str):
    if kind is Kind.DURATION:
        return f"{rng.randint(1, 500)}{rng.choice([u for u in DURATION_UNITS if u != 'y'])}"
    if kind is Kind.SIZE:
        return f"{rng.randint(0, 4096)}{rng.choice(list(SIZE_UNITS))}"
    if kind is Kind.INT:
        return rng.randint(0, 100000)
    if kind is Kind.TYPE:
        return rng.choice(ENTRY_TYPES)
    word = "".join(rng.choice("abcxyz019_-.") for _ in range(rng.randint(1, 8)))
    if name in ("tree", "path"):
        return "/data/" + word + rng.choice(["", "/*", "/**/x", "/[ab]?"])
    return word + rng.choice(["", "*", "?", "[0-9]", " x", "@y", "+z"])


def _group(rng, depth):
    items = []
    for _ in range(rng.randint(1, 4)):
        if depth < 3 and rng.random() < 0.25:
            items.append(_group(rng, depth + 1))
        else:
            # what the report type offers (not Lustre-only, not a status manager's)
            a = rng.choice([a for a in ATTRIBUTES.values() if not a.lustre and not a.status])
            items.append({"attr": a.name, "op": rng.choice(a.ops), "value": _value(rng, a.kind, a.name)})
    return {"match": rng.choice(["all", "any"]), "items": items}


def random_doc(rng: random.Random, n: int) -> PolicyDoc:
    classes = rng.sample(FILECLASSES, rng.randint(1, len(FILECLASSES)))
    rules = []
    for i, fc in enumerate(classes):
        rules.append({"name": f"r{i}", "fileclasses": [fc], "condition": _group(rng, 1)})
    if rng.random() < 0.3:
        rules.append({"name": "default", "condition": _group(rng, 1) if rng.random() < 0.5 else {"items": []}})
    triggers = []
    for _ in range(rng.randint(0, 2)):
        if rng.random() < 0.5:
            hi = rng.randint(10, 99)
            triggers.append({"kind": "global_usage", "check_interval": f"{rng.randint(1, 60)}min",
                             "high_pct": hi, "low_pct": rng.randint(0, hi - 1) + rng.choice([0, 0.5])})
        else:
            triggers.append({"kind": rng.choice(["periodic", "scheduled"]), "check_interval": f"{rng.randint(1, 48)}h"})
    params = {k: v for k, v in (("nb_threads", rng.choice([None, 1, 8])),
                                ("max_action_count", rng.choice([None, 100])),
                                ("max_action_volume", rng.choice([None, "1TB"])),
                                ("lru_sort_attr", rng.choice([None, "size", "last_mod"]))) if v is not None}
    return PolicyDoc.model_validate({"id": f"fuzz_{n}", "type": "report", "description": f"random {n}",
                                     "rules": rules, "triggers": triggers, "params": params})


def test_schema_valid_implies_parser_valid(checker):
    rng = random.Random(20261205)
    docs = [random_doc(rng, n) for n in range(200)]
    r = checker.validate(Editor.files_for(docs))
    if not r.ok:
        # find a culprit to report
        for d in docs:
            one = checker.validate(Editor.files_for([d]))
            assert one.ok, (d.model_dump(mode="json"), one.output)
    assert r.ok, r.output


def test_large_policy(checker):
    """32 rules of 64 conditions: a very long embedded-document line."""
    rng = random.Random(7)
    conds = [{"attr": "size", "op": ">", "value": f"{i}MB"} for i in range(64)]
    rules = [{"name": "default", "condition": {"match": "any", "items": conds}}]
    rules += [{"name": f"r{i}", "fileclasses": [fc], "condition": {"match": "any", "items": conds}}
              for i, fc in enumerate(FILECLASSES)]
    d = PolicyDoc.model_validate({"id": "big", "type": "report", "description": "x" * 200, "rules": rules})
    assert len(Editor.files_for([d])["big.conf"]) > 20000
    r = checker.validate(Editor.files_for([d]))
    assert r.ok, r.output
    del rng


def test_password_file_in_an_included_file(tmp_path):
    """The ListManager block lives in an included file, and its password file
    is out of reach (here: missing). The check must still pass: every
    password_file in the include tree is redirected to a dummy."""
    base = Path("/devenv/engine/lamplighter.conf").read_text()
    shared = tmp_path / "includes" / "site.inc"
    shared.parent.mkdir()
    shared.write_text(base.replace("password_file = /devenv/engine/db.password",
                                   "password_file = /etc/lamplighter.d/.no-such-password"))
    main = tmp_path / "lustre1.conf"
    main.write_text('%include "includes/site.inc"\n%include "/var/lib/lamplighter/policies.d/index.conf"\n')
    c = CoreSyntaxChecker(binary=BINARY, main_config=str(main), managed_dir="/var/lib/lamplighter/policies.d",
                          extra_env={"LD_LIBRARY_PATH": LIBS})
    r = c.validate(Editor.files_for(golden("good_minimal")))
    assert r.ok, r.output
    # and a real error in the included file names that file, not a scratch copy
    shared.write_text(shared.read_text() + "@\n")         # the lexer names the file and line
    r = c.validate(Editor.files_for([]))
    assert not r.ok and "lamplighter-pe-" not in r.output
    assert any(str(shared) in e.message or e.file == str(shared) for e in r.errors), r.output


# --- Lustre types (archive), with the Lustre build of the reference engine -------

LUSTRE_BINARY = os.environ.get("LAMPLIGHTER_CORE_LUSTRE_BINARY", "/build/reference/v1.0.0-lustre/src/robinhood/lamplighter")
LUSTRE_LIBS = os.environ.get("LAMPLIGHTER_CORE_LUSTRE_LIBS",
                             "/build/reference/v1.0.0-lustre/src/modules/.libs:/build/lustre/root/usr/lib64")


@pytest.fixture(scope="module")
def lustre_checker(tmp_path_factory):
    if not os.access(LUSTRE_BINARY, os.X_OK):
        pytest.skip("no Lustre build of the core to check against")
    d = tmp_path_factory.mktemp("lustre")
    main = d / "lustre1.conf"
    main.write_text(Path("/devenv/engine/lamplighter.conf").read_text().replace("fs_type = tmpfs;", "fs_type = lustre;")
                    + '\n%include "/var/lib/lamplighter/policies.d/index.conf"\n')
    return CoreSyntaxChecker(binary=LUSTRE_BINARY, main_config=str(main), managed_dir="/var/lib/lamplighter/policies.d",
                             extra_env={"LD_LIBRARY_PATH": LUSTRE_LIBS})


def test_lustre_golden_files(lustre_checker):
    docs = golden("good_", lustre=True)
    assert docs
    for d in docs:
        r = lustre_checker.validate(Editor.files_for([d]))
        assert r.ok, (d.id, r.output)
    r = lustre_checker.validate(Editor.files_for(docs + golden("good_")))     # alongside every other type
    assert r.ok, r.output


def test_archive_definition_only_and_hsm_attributes(lustre_checker):
    d = golden("good_", lustre=True)[0]
    r = lustre_checker.validate(Editor.files_for([d.model_copy(update={"enabled": False})], {d.id}))
    assert r.ok, r.output                                    # a disabled archive policy: definition only
    bad = Editor.files_for([d])
    bad[f"{d.id}.conf"] = bad[f"{d.id}.conf"].replace("lhsm.last_archive", f"{d.id}.last_archive")
    r = lustre_checker.validate(bad)
    assert not r.ok and any("last_archive" in e.message for e in r.errors)   # lhsm's, not the policy's
