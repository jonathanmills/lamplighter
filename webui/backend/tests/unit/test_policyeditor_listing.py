# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policies from configuration files: their words, and how they are listed."""

import json
import os

import pytest

from lamplighter_webui.policyeditor.checker import CoreSyntaxChecker
from lamplighter_webui.policyeditor.listing import condition_words, describe, effect, mask_words, summary


def leaf(attr, op, value, *args):
    return {"attr": attr, "op": op, "value": value, "args": list(args)}


def fn(name):
    return {"kind": "function", "function": name, "command": None}


def rule(name="default", classes=(), condition=None, action=None):
    return {"name": name, "fileclasses": list(classes), "condition": condition, "action": action, "action_params": {}}


def policy(**kw):
    at = {"file": "/etc/lamplighter.d/fs.conf", "line": 3}
    return {"name": "p", "at": at, "status_manager": None, "implements": None, "scope": leaf("type", "==", "file"),
            "modeguard": None, "ignore": [], "ignore_fileclasses": [], "rules": [rule()], "sort_by": "none",
            "sort_descending": False, "action": fn("common.unlink"), "action_params": {}, "triggers": [],
            "max_action_count": 0, "max_action_volume": 0, "schedulers": [], "pre_run_command": None,
            "post_run_command": None, "blocks": [{"at": at, "text": "define_policy p {\n}\n"}], **kw}


HOURLY = {"on": "scheduled", "only": [], "high": None, "low": None, "check_interval": 3600,
          "max_action_count": 0, "max_action_volume": 0}


def test_a_modeguard_on_files():
    guard = {"set_mask": "2000", "clear_mask": "0002", "set_directories_only": True}
    p = policy(action=fn("modeguard.enforce_mode"), modeguard=guard, triggers=[HOURLY],
               rules=[rule(condition=leaf("modeguard.status", "!=", "ok"))])
    assert summary(p) == ("Considers only files. Rule default: corrects the permissions of files, if modeguard status is "
                          "not ok. The correction removes write access for others. Runs every 1 hour.")
    assert effect(p) == "acts"
    # every type: the default setgid is said to be for directories
    assert "adds setgid (directories only)" in summary({**p, "scope": None})
    # a set_mask in the configuration applies to files too
    assert "and adds setgid." in summary({**p, "modeguard": {**guard, "set_directories_only": False}})


def test_a_purge():
    usage = {**HOURLY, "on": "global_usage", "high": {"unit": "percent", "value": 80},
             "low": {"unit": "percent", "value": 75.5}, "check_interval": 300}
    p = policy(triggers=[usage], max_action_count=1000, max_action_volume=1 << 40, ignore_fileclasses=["keep"],
               ignore=[leaf("owner", "==", "root")],
               rules=[rule("old", ["scratch", "tmp"], leaf("last_access", ">", "30d")), rule(action={
                   "kind": "none", "function": None, "command": None})])
    s = summary(p)
    assert "Leaves alone files if owner is root; or if in fileclass keep." in s
    assert "Rule old: DELETES files in fileclasses scratch or tmp, if last accessed more than 30 days ago." in s
    assert "Rule default: does nothing to files that no other rule targets." in s
    assert "when the filesystem uses more than 80%, until down to 75.5% (checked every 5 minutes)" in s
    assert "Each run stops after 1000 files or 1 TB." in s
    assert effect(p) == "deletes"


def test_commands_are_shown_and_marked():
    p = policy(action={"kind": "command", "function": None, "command": ["/opt/x.sh", "{path}"]},
               pre_run_command=["/opt/pre"])
    assert 'runs the command "/opt/x.sh {path}" on files' in summary(p)
    assert 'Before each run, it runs the command "/opt/pre".' in summary(p)
    assert "runs only when started by hand" in summary(p)
    assert effect(p) == "command"


def test_no_rules():
    p = policy(rules=[])
    assert summary(p) == "It has no rules, so it acts on nothing." and effect(p) == "idle"


@pytest.mark.parametrize("expr, words", [
    ({"and": [leaf("size", ">", "1GB"), {"or": [leaf("name", "==", "*.o"), leaf("tree", "!=", "/a")]}]},
     "size larger than 1 GB and (name matches *.o or not under /a)"),
    ({"not": leaf("TYPE", "==", "symlink")}, "not (type is symlink)"),
    (leaf("size", "==", "0"), "size exactly 0 bytes"),
    # the syntax allows what the editor does not: as written
    (leaf("last_access", ">", "2weeks"), "last_access > 2weeks"),
    (leaf("xattr.user.tag", "==", "x"), "xattr.user.tag == x"),
    (leaf("last_archive", "==", "0"), "last_archive == 0"),
    (leaf("status", "==", ""), "status is empty"),
    (leaf("foo", "()", "bar"), "foo(bar)"),
])
def test_condition_words(expr, words):
    assert condition_words(expr) == words


@pytest.mark.parametrize("mask, words", [
    (0o2, "write access for others"), (0o22, "write access for the group and others"),
    (0o2000, "setgid"), (0o6007, "setuid, setgid and read, write and execute access for others"),
])
def test_mask_words(mask, words):
    assert mask_words(mask) == words


def test_fileclasses_come_with_the_policy():
    def cls(name, definition):
        return {"name": name, "definition": definition, "block": {"at": {"file": "f", "line": 1}, "text": name}}
    listing = {"policies": [policy(rules=[rule("r", ["Both"])])], "fileclasses": [
        cls("a", leaf("size", ">", "1GB")), cls("unused", leaf("size", ">", "2GB")),
        cls("both", {"or": [{"fileclass": "a"}, {"not": {"fileclass": "b"}}]}), cls("b", leaf("name", "==", "x"))]}
    (p,) = describe(listing)
    assert [b["text"] for b in p["blocks"]][1:] == ["both", "a", "b"]


# --- the engine's run (a stand-in for it) -----------------------------------------

MANAGED = "/var/lib/lamplighter/policies.d"


def engine(tmp_path, script: str) -> CoreSyntaxChecker:
    exe = tmp_path / "lamplighter"
    exe.write_text("#!/bin/sh\n" + script)
    exe.chmod(0o755)
    (tmp_path / "p.inc").write_text("# policies\n")
    main = tmp_path / "main.conf"
    main.write_text(f'%include "p.inc"\npassword_file = /root/secret;\n%include "{MANAGED}/index.conf"\n')
    return CoreSyntaxChecker(str(exe), str(main), MANAGED)


def test_listing_names_the_sites_files(tmp_path):
    body = json.dumps({"format": 1, "policies": [{"at": {"file": "$PWD/site/1-p.inc", "line": 4}, "blocks": [
        {"at": {"file": "$PWD/main.conf", "line": 2}}]}]}).replace('"', '\\"')
    c = engine(tmp_path, f'[ "$3" = --list-policies ] && [ ! -s policies.d/index.conf ] || exit 9\n'
                         'grep -q /root/secret main.conf && exit 8\n'
                         "echo \"2026/12/06 00:39:23 [7802/1] Config Check | WARNING: unknown parameter 'x' line 2\" >&2\n"
                         f'echo "{body}"\n')
    r = c.list_policies()
    assert not r.errors, r.errors
    (p,) = r.listing["policies"]
    assert p["at"] == {"file": str(tmp_path / "p.inc"), "line": 4}
    assert p["blocks"][0]["at"]["file"] == str(tmp_path / "main.conf")
    assert [w.message for w in r.warnings] == ["unknown parameter 'x' line 2"]


@pytest.mark.parametrize("script, message", [
    ("echo \"lamplighter: unrecognized option '--list-policies'\" >&2; exit 22\n", "unrecognized option"),
    ("echo not json\n", "unexpected output"),
    ("exit 127\n", "cannot run"),
])
def test_no_listing_says_why(tmp_path, script, message):
    r = engine(tmp_path, script).list_policies()
    assert r.listing is None and message in r.errors[0].message


@pytest.mark.skipif(os.geteuid() == 0, reason="root reads everything")
def test_an_unreadable_configuration(tmp_path):
    c = engine(tmp_path, "exit 0\n")
    os.chmod(c.main_config, 0)
    assert "cannot read" in c.list_policies().errors[0].message
