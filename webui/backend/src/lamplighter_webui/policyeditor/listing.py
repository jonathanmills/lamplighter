# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""The policies defined in the site's own configuration files, read-only
(doc/BACKLOG.md, 14a): what each does, in plain English, with its text.

The engine lists them (``lamplighter --list-policies``, checker.py); this
module never reads the configuration. Unlike the editor's own policies
(render.summary), they can hold anything the syntax allows, so whatever has
no words here is shown as it is written.
"""

from __future__ import annotations

from .render import _CMP_WORDS, _join_or, human_duration, human_size
from .schema import ATTRIBUTES, DURATION_RE, SIZE_RE, Kind

# What the engine's actions do to an entry: (verb, deletes data)
_ACTIONS = {
    "common.unlink": ("DELETES", True),
    "common.rmdir": ("REMOVES the empty", True),
    "common.log": ("logs (and changes nothing)", False),
    "common.copy": ("copies", False),
    "common.sendfile": ("copies", False),
    "common.gzip": ("makes compressed copies of", False),
    "common.move": ("moves", False),
    "alerter.alert": ("marks (as an alert, for reports and monitoring)", False),
    "modeguard.enforce_mode": ("corrects the permissions of", False),
    "lhsm.archive": ("archives", False),
    "lhsm.release": ("releases from Lustre (the archive keeps the data)", False),
    "lhsm.hsm_remove": ("REMOVES the archived copy of", True),
    "lhsm.remove": ("REMOVES the archived copy of", True),
}
_NOUNS = {"file": "files", "directory": "directories", "symlink": "symbolic links"}


def _seconds(n: int) -> str:
    for unit, size in (("day", 86400), ("hour", 3600), ("minute", 60)):
        if n and n % size == 0:
            return f"{n // size} {unit}" + ("" if n == size else "s")
    return f"{n} second" + ("" if n == 1 else "s")


def _bytes(n: int) -> str:
    for unit, size in (("PB", 1 << 50), ("TB", 1 << 40), ("GB", 1 << 30), ("MB", 1 << 20), ("KB", 1 << 10)):
        if n and n % size == 0:
            return f"{n // size} {unit}"
    return f"{n} bytes"


def _leaf(c: dict) -> str:
    if "fileclass" in c:
        return f"in fileclass {c['fileclass']}"
    attr, op, value = c["attr"].lower(), c["op"], c["value"]
    a = ATTRIBUTES.get(attr)
    if attr == "status" or attr.endswith(".status"):
        which = attr.removesuffix("status").rstrip(".")
        if op in ("==", "!="):
            return f"{which + ' ' if which else ''}status is {'' if op == '==' else 'not '}{value or 'empty'}"
    elif a is not None and a.status:
        a = None                        # "0" means never, for some: shown as written
    if a is not None and op in ("==", "!=", "<", "<=", ">", ">=") and not c.get("args"):
        if a.kind is Kind.DURATION and DURATION_RE.match(value):
            return f"{a.phrase} {_CMP_WORDS['duration'][op]} {human_duration(value)} ago"
        if a.kind is Kind.SIZE and (value == "0" or SIZE_RE.match(value)):
            return f"{a.phrase} {_CMP_WORDS['size'][op]} {human_size(value) if value != '0' else '0 bytes'}"
        if a.kind is Kind.INT and value.isdigit():
            return f"{a.phrase} {_CMP_WORDS['int'][op]} {value}"
        if op in ("==", "!=") and a.kind not in (Kind.DURATION, Kind.SIZE, Kind.INT):
            if attr == "tree":
                return ("" if op == "==" else "not ") + f"under {value}"
            wild = a.kind is not Kind.TYPE and any(ch in value for ch in "*?[")
            verb = ("matches" if op == "==" else "does not match") if wild else ("is" if op == "==" else "is not")
            return f"{a.phrase} {verb} {value}"
    args = f" ({', '.join(c['args'])})" if c.get("args") else ""
    return (f"{c['attr']}({value})" if op == "()" else f"{c['attr']} {op} {value}") + args


def condition_words(e: dict) -> str:
    """An expression of the listing: {"and"|"or": [..]}, {"not": ..} or a leaf."""
    if "not" in e:
        return f"not ({condition_words(e['not'])})"
    for key in ("and", "or"):
        if key in e:
            return f" {key} ".join(f"({condition_words(x)})" if "and" in x or "or" in x else condition_words(x)
                                   for x in e[key])
    return _leaf(e)


def _scope_noun(scope: dict | None) -> tuple[str, str]:
    """(what the policy acts on, the rest of the scope in words)"""
    if scope is None:
        return "entries", ""
    parts = scope["and"] if "and" in scope else [scope]
    for i, x in enumerate(parts):
        if x.get("attr", "").lower() == "type" and x["op"] == "==" and x["value"].lower() in _NOUNS:
            rest = parts[:i] + parts[i + 1:]
            words = condition_words({"and": rest} if len(rest) > 1 else rest[0]) if rest else ""
            return _NOUNS[x["value"].lower()], words
    return "entries", condition_words(scope)


def mask_words(mask: int) -> str:
    """The permissions in a mode mask: "write access for others"."""
    out = [name for bit, name in ((0o4000, "setuid"), (0o2000, "setgid"), (0o1000, "the sticky bit")) if mask & bit]
    by_access: dict[str, list[str]] = {}
    for shift, who in ((6, "the owner"), (3, "the group"), (0, "others")):
        bits = mask >> shift & 7
        if bits:
            names = [n for b, n in ((4, "read"), (2, "write"), (1, "execute")) if bits & b]
            by_access.setdefault(_and(names), []).append(who)
    out += [f"{access} access for {_and(who)}" for access, who in by_access.items()]
    return _and(out)


def _and(names: list[str]) -> str:
    return names[0] if len(names) == 1 else ", ".join(names[:-1]) + " and " + names[-1] if names else ""


def _modeguard_words(m: dict, noun: str) -> str:
    set_mask, clear = int(m["set_mask"], 8), int(m["clear_mask"], 8)
    if m["set_directories_only"] and noun in ("files", "symbolic links"):
        set_mask = 0                    # the default one does not apply to them
    does = []
    if clear:
        does.append(f"removes {mask_words(clear)}")
    if set_mask:
        does.append(f"adds {mask_words(set_mask)}"
                    + (" (directories only)" if m["set_directories_only"] and noun != "directories" else ""))
    return "The correction " + (" and ".join(does) if does else "changes nothing: both masks are empty") + "."


def _verb(action: dict | None) -> str:
    if action is None or action["kind"] == "none":
        return "does nothing to"
    if action["kind"] == "command":
        return f"runs the command \"{' '.join(action['command'])}\" on"
    return _ACTIONS.get(action["function"].lower(), (f"runs {action['function']} on", False))[0]


def effect(policy: dict) -> str:
    """"deletes", "command" (it may do anything), "acts" or "idle"."""
    actions = [r["action"] or policy["action"] for r in policy["rules"]]
    kinds = {("command" if a["kind"] == "command" else
              "deletes" if _ACTIONS.get(a["function"].lower(), ("", False))[1] else "acts")
             for a in actions if a and a["kind"] != "none"}
    return next((k for k in ("deletes", "command", "acts") if k in kinds), "idle")


def _trigger_words(t: dict) -> str:
    every = _seconds(t["check_interval"])
    if t["on"] == "scheduled":
        return f"every {every}"
    what = {"global_usage": "the filesystem", "ost_usage": "an OST", "pool_usage": "a pool",
            "user_usage": "a user", "group_usage": "a group"}.get(t["on"], t["on"])
    if t["only"]:
        what = f"{what.split()[-1]} {_join_or(t['only'])}"

    def level(x: dict) -> str:
        unit, v = x["unit"], x["value"]
        return (f"{v:g}%" if unit == "percent" else f"{v:g}% of the inodes" if unit == "percent_of_inodes"
                else _bytes(v) if unit == "bytes" else f"{v} entries")
    return f"when {what} uses more than {level(t['high'])}, until down to {level(t['low'])} (checked every {every})"


def _limits(count: int, volume: int, noun: str) -> str:
    return " or ".join(([f"{count} {noun}"] if count else []) + ([_bytes(volume)] if volume else []))


def summary(p: dict) -> str:
    """What a listed policy does, in plain English: fixed templates only."""
    noun, where = _scope_noun(p["scope"])
    if not p["rules"]:
        return "It has no rules, so it acts on nothing."
    out = [f"Considers only {noun}{f' where {where}' if where else ''}."] if where or noun != "entries" else []
    if p["ignore"] or p["ignore_fileclasses"]:
        skip = [f"in fileclass {_join_or(p['ignore_fileclasses'])}"] if p["ignore_fileclasses"] else []
        out.append(f"Leaves alone {noun} if " + "; or if ".join([condition_words(i) for i in p["ignore"] if i] + skip) + ".")
    for r in p["rules"]:
        classes = r["fileclasses"]
        which = (f"{noun} in fileclass{'es' if len(classes) > 1 else ''} {_join_or(classes)}" if classes
                 else f"{noun} that no other rule targets" if len(p["rules"]) > 1 else noun)
        cond = f", if {condition_words(r['condition'])}" if r["condition"] else ""
        out.append(f"Rule {r['name']}: {_verb(r['action'] or p['action'])} {which}{cond}.")
    if p["modeguard"] and any((r["action"] or p["action"] or {}).get("function") == "modeguard.enforce_mode"
                              for r in p["rules"]):
        out.append(_modeguard_words(p["modeguard"], noun))
    if p["triggers"]:
        out.append("Runs " + "; and ".join(_trigger_words(t) for t in p["triggers"]) + ".")
    else:
        out.append("No trigger: it runs only when started by hand (lamplighter --run).")
    if limits := _limits(p["max_action_count"], p["max_action_volume"], noun):
        out.append(f"Each run stops after {limits}.")
    for key, when in (("pre_run_command", "Before"), ("post_run_command", "After")):
        if p[key]:
            out.append(f"{when} each run, it runs the command \"{' '.join(p[key])}\".")
    return " ".join(out)


def _classes_in(e: dict | None) -> set[str]:
    if not e:
        return set()
    if "fileclass" in e:
        return {e["fileclass"]}
    kids = e.get("and") or e.get("or") or ([e["not"]] if "not" in e else [])
    return set().union(*(_classes_in(k) for k in kids))


def describe(listing: dict) -> list[dict]:
    """The listed policies for the page: name, place, summary, effect, and
    the text of their blocks and of the fileclasses they use."""
    classes = {c["name"].lower(): c for c in listing["fileclasses"]}

    def used(p: dict) -> list[dict]:
        todo = [n for r in p["rules"] for n in r["fileclasses"]] + p["ignore_fileclasses"]
        seen: dict[str, dict] = {}
        while todo:
            c = classes.get(todo.pop(0).lower())
            if c and c["name"].lower() not in seen:
                seen[c["name"].lower()] = c
                todo += sorted(_classes_in(c["definition"]))
        return [c["block"] for c in seen.values()]

    return [{"name": p["name"], "at": p["at"], "summary": summary(p), "effect": effect(p),
             "blocks": p["blocks"] + used(p)} for p in listing["policies"]]
