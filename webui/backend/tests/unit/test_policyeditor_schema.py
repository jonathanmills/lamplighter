# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policy Editor: Tier 1 (the schema), including hostile input.

Anything the schema accepts is rendered into config text, so every way a
value could escape its place in the syntax must be refused here.
"""

import copy

import pytest
from pydantic import ValidationError

from lamplighter_webui.policyeditor.render import render
from lamplighter_webui.policyeditor.schema import PolicyDoc, catalog

BASE = {"id": "p1", "type": "report",
        "rules": [{"name": "r", "fileclasses": ["scratch"],
                   "condition": {"items": [{"attr": "owner", "op": "==", "value": "bob"}]}}]}


def doc(**over) -> dict:
    d = copy.deepcopy(BASE)
    d.update(over)
    return d


def with_cond(attr, op, value) -> dict:
    d = doc()
    d["rules"][0]["condition"]["items"] = [{"attr": attr, "op": op, "value": value}]
    return d


def bad(d: dict, fragment: str = ""):
    with pytest.raises(ValidationError) as e:
        PolicyDoc.model_validate(d)
    assert fragment in str(e.value), str(e.value)


def test_base_is_valid():
    PolicyDoc.model_validate(BASE)


@pytest.mark.parametrize("value", [
    'bob"; } define_policy evil { ', "bob\nrule x", "bob # comment", "bob // c", "$HOME", "bo\\b",
    "bob'", "bob\x00", "bob\r", " bob", "bob ", "a" * 256, "", "bob{", "bob}", "bob(", "bob<", "bob>",
])
def test_hostile_string_values(value):
    bad(with_cond("owner", "==", value))


@pytest.mark.parametrize("pid", [
    "../etc/passwd", "/abs", "a/b", "a.b", "A", "1abc", "_x", "a-b", "index", "a" * 41, "", "a b",
    "a\n", "a;b",
])
def test_hostile_ids(pid):
    bad(doc(id=pid))


@pytest.mark.parametrize("name", ["Rule", "r-1", "r r", "r;", "../r", ""])
def test_bad_rule_names(name):
    d = doc()
    d["rules"][0]["name"] = name
    bad(d)


@pytest.mark.parametrize("fc", ["sc ratch", "scratch;", "sc-ratch", "1x", "a" * 65, "$X"])
def test_bad_fileclass(fc):
    d = doc()
    d["rules"][0]["fileclasses"] = [fc]
    bad(d)


def test_unknown_fields_rejected_everywhere():
    bad(doc(action="cmd(\"rm -rf /\")"), "Extra inputs")
    d = doc()
    d["rules"][0]["action"] = "common.unlink"
    bad(d, "Extra inputs")
    d = doc()
    d["rules"][0]["condition"]["items"][0]["extra"] = 1
    bad(d)
    bad(doc(params={"pre_run_command": "/bin/sh"}), "Extra inputs")
    bad(doc(triggers=[{"kind": "periodic", "check_interval": "1h", "command": "x"}]), "Extra inputs")


def test_description():
    PolicyDoc.model_validate(doc(description="Old files — d'été, 100% safe #1"))
    bad(doc(description="two\nlines"))
    bad(doc(description="x" * 201))
    bad(doc(description=" padded"))
    # a description is only ever a comment: '#', quotes and braces are harmless there
    text = render(PolicyDoc.model_validate(doc(description='"} evil {'))).text
    assert '# Description: "} evil {' in text.splitlines()


@pytest.mark.parametrize("attr,op,value", [
    ("size", ">", "10"), ("size", ">", 10), ("size", ">", "10 GB"), ("size", ">", "10gb"),
    ("size", ">", "-1GB"), ("size", ">", "99999999999999999999PB"),
    ("last_access", ">", "30"), ("last_access", ">", "30days"), ("last_access", ">", "100y"),
    ("last_access", ">", 30), ("depth", ">", "3"), ("depth", ">", -1), ("depth", ">", True),
    ("type", "==", "dir"), ("type", "<", "file"), ("owner", ">", "bob"), ("name", "==", "a/b"),
    ("tree", "==", "relative/path"), ("path", "==", "/a/**/b*"), ("sizzle", ">", "1GB"),
    ("size", "=~", "1GB"), ("status", "==", "x"), ("fileclass", "==", "x"),
])
def test_bad_conditions(attr, op, value):
    bad(with_cond(attr, op, value))


def test_rule_rules():
    d = doc()
    d["rules"].append(copy.deepcopy(d["rules"][0]))
    bad(d, "same name")
    d["rules"][1]["name"] = "r2"
    bad(d, "already the target")
    d = doc()
    d["rules"][0]["fileclasses"] = []
    bad(d, "at least one fileclass")
    d = doc()
    d["rules"][0]["name"] = "default"
    bad(d, "takes no fileclass")
    d = doc()
    d["rules"][0]["fileclasses"] = ["scratch", "scratch"]
    bad(d, "listed twice")
    bad(doc(rules=[]))


def test_nesting_limits():
    g = {"attr": "size", "op": ">", "value": "1GB"}
    for _ in range(3):
        g = {"match": "any", "items": [g]}
    d = doc()
    d["rules"][0]["condition"] = {"items": [g]}
    bad(d, "nest")
    d["rules"][0]["condition"] = {"items": [{"match": "all", "items": []}]}
    bad(d, "empty condition group")


def test_triggers():
    PolicyDoc.model_validate(doc(triggers=[{"kind": "global_usage", "check_interval": "5min",
                                            "high_pct": 90, "low_pct": 80}]))
    bad(doc(triggers=[{"kind": "global_usage", "check_interval": "5min"}]), "high_pct")
    bad(doc(triggers=[{"kind": "global_usage", "check_interval": "5min", "high_pct": 80, "low_pct": 90}]))
    bad(doc(triggers=[{"kind": "periodic", "check_interval": "5min", "high_pct": 80, "low_pct": 70}]))
    bad(doc(triggers=[{"kind": "periodic", "check_interval": "30s"}]), "at least 1min")
    bad(doc(triggers=[{"kind": "user_usage", "check_interval": "1h"}]))
    bad(doc(triggers=[{"kind": "periodic", "check_interval": "1h"}] * 5))


def test_params():
    PolicyDoc.model_validate(doc(params={"nb_threads": 4, "max_action_volume": "1TB",
                                         "lru_sort_attr": "none"}))
    bad(doc(params={"nb_threads": 0}))
    bad(doc(params={"lru_sort_attr": "owner"}), "lru_sort_attr")
    bad(doc(params={"max_action_volume": "1 TB"}))


def test_unknown_type_and_version():
    bad(doc(type="backup"), "unknown policy type")
    bad(doc(schema_version=2))


def test_catalog_lists_only_declared_things():
    c = catalog(lustre=False)
    names = {a["name"] for a in c["attributes"]}
    assert "ost_pool" not in names and "size" in names
    assert "ost_pool" in {a["name"] for a in catalog(lustre=True)["attributes"]}
    assert [t["key"] for t in c["types"]] == ["report", "purge", "rmdir", "checksum"]          # lustre off
    assert [t["key"] for t in catalog(lustre=True)["types"]][-1] == "archive"


def test_editor_config_paths():
    from lamplighter_webui.config import PolicyEditorConfig
    ok = {"fs_name": "lustre1", "core_config": "/etc/lamplighter.d/lustre1.conf"}
    c = PolicyEditorConfig.model_validate(ok)
    assert not c.enabled and not c.write_enabled and c.managed_dir == "/var/lib/lamplighter/policies.d"
    with pytest.raises(ValidationError):
        PolicyEditorConfig.model_validate({**ok, "managed_dir": "relative/dir"})
    with pytest.raises(ValidationError):
        PolicyEditorConfig.model_validate({**ok, "managed_dir": "/var/lib/../etc"})
    with pytest.raises(ValidationError):
        PolicyEditorConfig.model_validate({**ok, "history_dir": "/var/lib/lamplighter/policies.d"})


def test_purge_rules_need_a_condition():
    base = {"id": "p", "type": "purge", "rules": [{"name": "r", "fileclasses": ["scratch"],
                                                    "condition": {"items": []}}]}
    bad(base, "needs at least one condition")
    bad({**base, "rules": [{"name": "default"}]}, "needs at least one condition")
    ok = {**base, "rules": [{"name": "r", "fileclasses": ["scratch"], "condition": {"items": [
        {"attr": "last_access", "op": ">", "value": "30d"}]}}]}
    d = PolicyDoc.model_validate(ok)
    assert d.policy_type.destructive and "default_action = common.unlink;" in render(d).text
    assert "scope { type != directory }" in render(d).text


def test_rmdir_type():
    d = PolicyDoc.model_validate({"id": "r", "type": "rmdir", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "last_mod", "op": ">", "value": "30d"}]}}]})
    text = render(d).text
    assert "scope { type == directory and dircount == 0 }" in text and "default_action = common.rmdir;" in text
    assert d.policy_type.destructive
    from lamplighter_webui.policyeditor.render import summary
    assert "REMOVES the empty directories that no other rule targets" in summary(d)
    for attr, value in (("size", "1GB"), ("type", "file")):   # meaningless for empty directories
        bad({"id": "r", "type": "rmdir", "rules": [{"name": "default", "condition": {
            "items": [{"attr": attr, "op": "==", "value": value}]}}]}, "not offered")


def test_rmdir_has_no_volume_limit_and_speaks_of_directories():
    base = {"id": "r", "type": "rmdir", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "last_mod", "op": ">", "value": "30d"}]}}]}
    bad({**base, "params": {"max_action_volume": "1GB"}}, "not offered for Remove empty directories")
    bad({**base, "rules": [{"name": "default"}]}, "all the directories it targets")
    PolicyDoc.model_validate({**base, "params": {"max_action_count": 100}})


def test_rmdir_offers_no_usage_trigger_and_no_dircount():
    base = {"id": "r", "type": "rmdir", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "last_mod", "op": ">", "value": "30d"}]}}]}
    bad({**base, "triggers": [{"kind": "global_usage", "check_interval": "5min", "high_pct": 90, "low_pct": 80}]},
        "not offered")
    PolicyDoc.model_validate({**base, "triggers": [{"kind": "periodic", "check_interval": "1d"}]})
    bad({**base, "rules": [{"name": "default", "condition": {"items": [
        {"attr": "dircount", "op": "<", "value": 1000000}]}}]}, "not offered")


def test_checksum_type():
    from lamplighter_webui.policyeditor.render import summary
    d = PolicyDoc.model_validate({"id": "ck", "type": "checksum", "rules": [{"name": "default", "condition": {
        "match": "any", "items": [{"attr": "last_check", "op": "==", "value": "0s"},
                                  {"attr": "last_check", "op": ">", "value": "7d"}]}}]})
    text = render(d).text
    assert "status_manager = checker;" in text
    assert "default_action = cmd(\"/usr/sbin/lamplighter-cksum.sh '{output}' '{path}'\");" in text
    assert "condition { ck.last_check == 0s or ck.last_check > 7d }" in text
    assert "never checked or last checked more than 7 days ago" in summary(d)
    assert d.policy_type.changes_schema and not d.policy_type.destructive
    # the checker's attributes belong to checksum only
    bad({"id": "r", "type": "report", "rules": [{"name": "default", "condition": {
        "items": [{"attr": "last_check", "op": ">", "value": "7d"}]}}]}, "not offered")
    bad({"id": "ck", "type": "checksum", "rules": [{"name": "default"}],
         "triggers": [{"kind": "global_usage", "check_interval": "5min", "high_pct": 90, "low_pct": 80}]}, "not offered")


def test_archive_type():
    from lamplighter_webui.policyeditor.render import summary
    d = PolicyDoc.model_validate({"id": "arch", "type": "archive", "params": {"archive_id": 3}, "rules": [
        {"name": "default", "condition": {"items": [{"attr": "last_archive", "op": "==", "value": "0s"}]}}]})
    text = render(d).text
    assert "status_manager = lhsm(archive);\n    status_current = archiving;" in text
    assert "condition { lhsm.last_archive == 0s }" in text           # the shared manager's name
    assert "action_params { archive_id = 3; }" in text
    assert "never archived" in summary(d) and "HSM backend 3" in summary(d)
    assert d.policy_type.changes_schema and d.policy_type.column_prefix("arch") == "lhsm"
    bad({"id": "p", "type": "report", "params": {"archive_id": 1}, "rules": [{"name": "default"}]}, "archive_id")
    assert "archive" not in [t["key"] for t in catalog(lustre=False)["types"]]
    assert "last_archive" not in {a["name"] for a in catalog(lustre=False)["attributes"]}


def test_archive_id_fits_the_cores_int():
    base = {"id": "a", "type": "archive", "rules": [{"name": "default"}]}
    PolicyDoc.model_validate({**base, "params": {"archive_id": 2**31 - 1}})
    bad({**base, "params": {"archive_id": 2**31}})
