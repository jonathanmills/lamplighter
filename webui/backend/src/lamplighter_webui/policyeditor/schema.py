# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""The one schema for editor-managed policies.

Everything a policy document may contain is declared here: the policy
types, the condition attributes with their value kinds and operators, the
trigger kinds and the run parameters. The document models validate input
against it (Tier 1), the API serves it to the front end so the form is
built from the same source, and render.py only ever sees documents that
passed it. Anything not declared is rejected (extra="forbid").

Value formats follow the core's parser (src/common/rbh_misc.c:
str2duration, str2size; src/cfg_parsing/rbh_boolexpr.c: criteria) but are
deliberately narrower: one canonical spelling per unit, and string values
limited to a character set that can never end a quoted string, start a
comment or expand an environment variable in the config syntax.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from enum import Enum
from typing import Annotated, Literal, Union

from pydantic import (AfterValidator, BaseModel, ConfigDict, Discriminator, Field, StrictInt,
                      StrictStr, Tag, field_validator, model_validator)

SCHEMA_VERSION = 1

# --- identifiers and values -------------------------------------------------

# Policy ids are also the policy name in the config, the file name
# (<id>.conf) and the prefix of its blocks (<id>_rules, <id>_trigger...).
ID_RE = re.compile(r"^[a-z][a-z0-9_]{0,39}$")
RESERVED_IDS = frozenset({"index"})        # index.conf is the include list
RULE_RE = re.compile(r"^[a-z][a-z0-9_]{0,39}$")
FILECLASS_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]{0,63}$")
# Strings inside double quotes: no quote, backslash, '#', '$', control
# character or newline can get in, so a value can never close its string.
STRING_RE = re.compile(r"^[A-Za-z0-9_.,:;@%+=~^/*?!\[\] -]{1,255}$")
DESCRIPTION_RE = re.compile(r"^[^\x00-\x1f\x7f]{0,200}$")

DURATION_UNITS = {"s": 1, "min": 60, "h": 3600, "d": 86400, "w": 7 * 86400, "y": 365 * 86400}
DURATION_RE = re.compile(r"^([0-9]{1,10})(s|min|h|d|w|y)$")
DURATION_MAX = 2**31 - 1                   # str2duration() reads an int
SIZE_UNITS = {"B": 1, "KB": 1 << 10, "MB": 1 << 20, "GB": 1 << 30, "TB": 1 << 40, "PB": 1 << 50}
SIZE_RE = re.compile(r"^([0-9]{1,19})(B|KB|MB|GB|TB|PB)$")
SIZE_MAX = 2**64 - 1


def duration_seconds(v: str) -> int:
    m = DURATION_RE.fullmatch(v)
    if not m:
        raise ValueError(f"not a duration: {v!r} (e.g. 30d; units {', '.join(DURATION_UNITS)})")
    n = int(m.group(1)) * DURATION_UNITS[m.group(2)]
    if n > DURATION_MAX:
        raise ValueError(f"duration too long: {v!r}")
    return n


def size_bytes(v: str) -> int:
    m = SIZE_RE.fullmatch(v)
    if not m:
        raise ValueError(f"not a size: {v!r} (e.g. 10GB; units {', '.join(SIZE_UNITS)})")
    n = int(m.group(1)) * SIZE_UNITS[m.group(2)]
    if n > SIZE_MAX:
        raise ValueError(f"size too large: {v!r}")
    return n


def _check(regex: re.Pattern, what: str):
    def f(v: str) -> str:
        if not isinstance(v, str) or not regex.fullmatch(v):
            raise ValueError(f"invalid {what}: {v!r}")
        return v
    return f


def _policy_id(v: str) -> str:
    _check(ID_RE, "policy id (a-z, 0-9, _; starts with a letter; at most 40)")(v)
    if v in RESERVED_IDS:
        raise ValueError(f"policy id {v!r} is reserved")
    return v


PolicyId = Annotated[str, AfterValidator(_policy_id)]
RuleName = Annotated[str, AfterValidator(_check(RULE_RE, "rule name"))]
FileclassName = Annotated[str, AfterValidator(_check(FILECLASS_RE, "fileclass name"))]
Duration = Annotated[str, AfterValidator(lambda v: (duration_seconds(v), v)[1])]
Size = Annotated[str, AfterValidator(lambda v: (size_bytes(v), v)[1])]

# --- condition attributes ---------------------------------------------------


class Kind(str, Enum):
    SIZE = "size"            # 10GB
    DURATION = "duration"    # 30d: "older than" for > and >=
    INT = "int"
    PATTERN = "pattern"      # quoted string, shell wildcards allowed
    NAME = "name"            # a pattern without '/'
    TYPE = "type"            # one of ENTRY_TYPES


COMPARE_OPS = ("==", "!=", "<", "<=", ">", ">=")
MATCH_OPS = ("==", "!=")
# The names the parser accepts (type_cfg_name[] in rbh_boolexpr.h); its
# error message wrongly lists "chr, blk ... sock".
ENTRY_TYPES = ("file", "directory", "symlink", "char", "block", "fifo", "socket")


@dataclass(frozen=True)
class Attribute:
    name: str
    kind: Kind
    label: str               # for the form
    phrase: str              # for the summary: "<phrase> <op words> <value>"
    lustre: bool = False     # only in Lustre builds of the core
    advanced: bool = False   # shown under "Advanced" in the form
    # a status manager's own information: written <policy>.<name>, and
    # offered only by the types whose status manager provides it
    status: bool = False

    @property
    def ops(self) -> tuple[str, ...]:
        return COMPARE_OPS if self.kind in (Kind.SIZE, Kind.DURATION, Kind.INT) else MATCH_OPS


ATTRIBUTES: dict[str, Attribute] = {a.name: a for a in (
    Attribute("last_access", Kind.DURATION, "Last access", "last accessed"),
    Attribute("last_mod", Kind.DURATION, "Last modification", "last modified"),
    Attribute("size", Kind.SIZE, "Size", "size"),
    Attribute("owner", Kind.PATTERN, "Owner", "owner"),
    Attribute("group", Kind.PATTERN, "Group", "group"),
    Attribute("type", Kind.TYPE, "Entry type", "type"),
    Attribute("tree", Kind.PATTERN, "Under directory", "under"),
    Attribute("path", Kind.PATTERN, "Path", "path"),
    Attribute("name", Kind.NAME, "Name", "name"),
    Attribute("iname", Kind.NAME, "Name (any case)", "name (any case)", advanced=True),
    Attribute("last_mdchange", Kind.DURATION, "Last metadata change", "metadata last changed", advanced=True),
    Attribute("creation", Kind.DURATION, "Creation", "created", advanced=True),
    Attribute("depth", Kind.INT, "Depth", "depth", advanced=True),
    Attribute("nlink", Kind.INT, "Hard links", "hard link count", advanced=True),
    Attribute("dircount", Kind.INT, "Directory entries", "directory entry count", advanced=True),
    Attribute("projid", Kind.INT, "Project ID", "project ID", lustre=True, advanced=True),
    Attribute("ost_pool", Kind.PATTERN, "OST pool", "OST pool", lustre=True, advanced=True),
    Attribute("ost_index", Kind.INT, "OST index", "OST index", lustre=True, advanced=True),
    # the checker status manager (src/modules/checker.c). "== 0s" means never.
    Attribute("last_check", Kind.DURATION, "Last check", "last checked", status=True),
    Attribute("last_success", Kind.DURATION, "Last successful check", "last checked successfully", status=True),
    # the lhsm status manager (src/modules/lhsm.c), Lustre HSM
    Attribute("last_archive", Kind.DURATION, "Last archived", "last archived", lustre=True, status=True),
    Attribute("last_restore", Kind.DURATION, "Last restored", "last restored", lustre=True, status=True),
)}


def check_value(attr: Attribute, value: str | int) -> str | int:
    """The canonical value for ``attr``, or ValueError."""
    k = attr.kind
    if k is Kind.DURATION:
        if not isinstance(value, str):
            raise ValueError(f"{attr.name}: a duration like 30d is expected")
        duration_seconds(value)
    elif k is Kind.SIZE:
        if not isinstance(value, str):
            raise ValueError(f"{attr.name}: a size like 10GB is expected")
        size_bytes(value)
    elif k is Kind.INT:
        if isinstance(value, bool) or not isinstance(value, int) or not 0 <= value <= 2**31 - 1:
            raise ValueError(f"{attr.name}: a whole number from 0 to {2**31 - 1} is expected")
    elif k is Kind.TYPE:
        if value not in ENTRY_TYPES:
            raise ValueError(f"{attr.name}: one of {', '.join(ENTRY_TYPES)} is expected")
    else:
        if (not isinstance(value, str) or not STRING_RE.fullmatch(value) or value != value.strip()
                or "//" in value):
            raise ValueError(f"{attr.name}: letters, digits, spaces (not at either end) and "
                             "_ . , : ; @ % + = ~ ^ / * ? ! [ ] - only (no //), at most 255")
        if k is Kind.NAME and "/" in value:
            raise ValueError(f"{attr.name}: no '/' in a name")
        if attr.name in ("tree", "path") and not (value.startswith("/") or value.startswith("*")):
            raise ValueError(f"{attr.name}: an absolute path is expected")
        # rbh_boolexpr.c: '*' and '**' cannot be mixed in one path pattern
        if (attr.name in ("tree", "path") and "**" in value
                and re.search(r"(?<!\*)\*(?!\*)", value)):
            raise ValueError(f"{attr.name}: '*' and '**' cannot be used in the same pattern")
    return value


# --- the document -----------------------------------------------------------

_STRICT = ConfigDict(extra="forbid", frozen=True)
MAX_DEPTH = 3
MAX_CONDITIONS = 64


class Condition(BaseModel):
    model_config = _STRICT
    attr: str
    op: str
    value: Union[StrictInt, StrictStr]

    @model_validator(mode="after")
    def _valid(self) -> "Condition":
        a = ATTRIBUTES.get(self.attr)
        if a is None:
            raise ValueError(f"unknown attribute {self.attr!r}")
        if self.op not in a.ops:
            raise ValueError(f"{self.attr}: operator {self.op!r} not allowed ({' '.join(a.ops)})")
        check_value(a, self.value)
        return self


def _item_kind(v) -> str:
    """A group has "items" or "match"; anything else is a condition. (A
    tagged union: errors name the field, not every union member.)"""
    if isinstance(v, dict):
        return "group" if ("items" in v or "match" in v) else "cond"
    return "group" if isinstance(v, Group) else "cond"


Item = Annotated[Union[Annotated[Condition, Tag("cond")], Annotated["Group", Tag("group")]],
                 Discriminator(_item_kind)]


class Group(BaseModel):
    """Conditions joined by AND ("all") or OR ("any"); groups nest."""
    model_config = _STRICT
    match: Literal["all", "any"] = "all"
    items: list[Item] = Field(default_factory=list, max_length=MAX_CONDITIONS)


Group.model_rebuild()


def _walk(g: Group, depth: int = 1) -> tuple[int, int]:
    """(conditions, max depth) of a group tree."""
    n, d = 0, depth
    for it in g.items:
        if isinstance(it, Group):
            if not it.items:
                raise ValueError("empty condition group")
            cn, cd = _walk(it, depth + 1)
            n, d = n + cn, max(d, cd)
        else:
            n += 1
    return n, d


class Rule(BaseModel):
    model_config = _STRICT
    name: RuleName
    # Empty: the policy's default rule (every entry no other rule targets).
    fileclasses: list[FileclassName] = Field(default_factory=list, max_length=32)
    condition: Group = Group()

    @model_validator(mode="after")
    def _valid(self) -> "Rule":
        n, d = _walk(self.condition)
        if d > MAX_DEPTH:
            raise ValueError(f"rule {self.name}: conditions nest at most {MAX_DEPTH} deep")
        if n > MAX_CONDITIONS:
            raise ValueError(f"rule {self.name}: at most {MAX_CONDITIONS} conditions")
        if len(set(self.fileclasses)) != len(self.fileclasses):
            raise ValueError(f"rule {self.name}: a fileclass is listed twice")
        if not self.fileclasses and self.name != "default":
            raise ValueError(f"rule {self.name}: choose at least one fileclass "
                             "(only the rule named 'default' applies to all entries)")
        if self.fileclasses and self.name == "default":
            raise ValueError("the 'default' rule applies to all entries: it takes no fileclass")
        return self


TRIGGER_KINDS = ("periodic", "scheduled", "global_usage")


class Trigger(BaseModel):
    model_config = _STRICT
    kind: Literal["periodic", "scheduled", "global_usage"]
    check_interval: Duration
    # global_usage only: start above high_pct, stop at low_pct (percent used)
    high_pct: float | None = Field(None, ge=0, le=100)
    low_pct: float | None = Field(None, ge=0, le=100)

    @model_validator(mode="after")
    def _valid(self) -> "Trigger":
        usage = self.kind == "global_usage"
        if usage and (self.high_pct is None or self.low_pct is None):
            raise ValueError("a usage trigger needs high_pct and low_pct")
        if not usage and (self.high_pct is not None or self.low_pct is not None):
            raise ValueError(f"a {self.kind} trigger takes no thresholds")
        if usage and self.low_pct >= self.high_pct:
            raise ValueError("low_pct must be below high_pct")
        if duration_seconds(self.check_interval) < 60:
            raise ValueError("check_interval: at least 1min")
        return self


class RunParams(BaseModel):
    model_config = _STRICT
    # HSM backend (archive type only); the core reads it as a signed int (str2int)
    archive_id: int | None = Field(None, ge=0, le=2**31 - 1)
    nb_threads: int | None = Field(None, ge=1, le=256)
    max_action_count: int | None = Field(None, ge=1, le=2**31 - 1)
    max_action_volume: Size | None = None
    lru_sort_attr: str | None = None   # checked against the policy type


@dataclass(frozen=True)
class PolicyType:
    key: str
    title: str
    description: str
    destructive: bool
    action: str                  # module.action, fixed by the type
    scope: str                   # the define_policy scope expression
    status_manager: str
    sort_attrs: tuple[str, ...]  # allowed lru_sort_attr values, first = default
    attributes: tuple[str, ...]  # condition attributes offered
    triggers: tuple[str, ...]
    scope_types: tuple[str, ...] = ("file",)   # entry types in scope (config names), for the impact preview
    # the rest of the scope, as conditions (attr, op, value), so the impact
    # preview evaluates it like a rule's own conditions
    scope_conditions: tuple[tuple[str, str, object], ...] = ()
    noun: str = "files"                         # what the policy acts on, for summaries and the preview
    volume_limit: bool = True                   # offers max_action_volume (not for empty directories)
    # Columns the status manager adds to ENTRIES, as <policy>_<suffix>. Not
    # empty: the type changes Robinhood's schema, so the daemon will not
    # start until "lamplighter --alter-db" has added (or dropped) them.
    schema_columns: tuple[str, ...] = ()
    # Whose name prefixes those columns and the manager's attributes: None,
    # the policy's own (a manager per policy, e.g. checker); otherwise a
    # shared manager's (e.g. "lhsm" for all HSM policies).
    schema_prefix: str | None = None
    # More lines for define_policy, fixed by the type (e.g. status_current)
    extra_definition: tuple[str, ...] = ()
    lustre: bool = False                        # needs a Lustre build of the core
    archive_id: bool = False                    # offers params.archive_id (HSM backends)
    # A scope the impact preview cannot evaluate (e.g. HSM status), named for the user
    scope_unknown: str | None = None

    @property
    def changes_schema(self) -> bool:
        return bool(self.schema_columns)

    def column_prefix(self, policy_id: str) -> str:
        return self.schema_prefix or policy_id


_COMMON_ATTRS = tuple(a for a, d in ATTRIBUTES.items() if not d.status)

POLICY_TYPES: dict[str, PolicyType] = {t.key: t for t in (
    PolicyType(
        key="report", title="Report",
        description="Log the files that match, and change nothing. Use it to see what a rule selects.",
        destructive=False, action="common.log", scope="type == file", status_manager="none",
        sort_attrs=("last_access", "last_mod", "size", "creation", "none"),
        attributes=_COMMON_ATTRS, triggers=TRIGGER_KINDS),
    # Robinhood's "cleanup" template (doc/templates/includes/tmpfs.inc).
    PolicyType(
        key="purge", title="Purge",
        description="Delete the files that match (common.unlink). Changes take effect only after a second "
                    "person approves them.",
        destructive=True, action="common.unlink", scope="type != directory", status_manager="none",
        sort_attrs=("last_access", "last_mod", "size", "creation", "none"),
        attributes=_COMMON_ATTRS, triggers=TRIGGER_KINDS,
        scope_types=("file", "symlink", "char", "block", "fifo", "socket")),
    # Robinhood's "rmdir_empty" (doc/templates/includes/rmdir_old.inc).
    # rmdir(2) removes only empty directories; the recursive variant runs
    # "rm -rf" through cmd(), which the editor never writes.
    PolicyType(
        key="rmdir", title="Remove empty directories",
        description="Remove empty directories that match (common.rmdir). Changes take effect only after a "
                    "second person approves them.",
        destructive=True, action="common.rmdir", scope="type == directory and dircount == 0",
        status_manager="none", sort_attrs=("last_mod", "last_access", "creation", "none"),
        # size, type and dircount mean nothing for an empty directory, and a
        # usage trigger could never be met by removing them (they free no
        # space): periodic and scheduled only.
        attributes=tuple(a for a in _COMMON_ATTRS if a not in ("size", "type", "dircount", "ost_pool", "ost_index")),
        triggers=("periodic", "scheduled"), scope_types=("directory",), scope_conditions=(("dircount", "==", 0),),
        noun="directories", volume_limit=False),
    # Robinhood's "checksum" template (doc/templates/includes/check.inc): the
    # checker status manager runs the shipped helper on each file. The command
    # is fixed here; no user text ever reaches it.
    PolicyType(
        key="checksum", title="Checksum",
        description="Compute and verify file checksums with lamplighter-cksum.sh. Adds columns to "
                    "Robinhood's database: it takes effect after a maintenance step (--alter-db).",
        destructive=False, action="cmd(\"/usr/sbin/lamplighter-cksum.sh '{output}' '{path}'\")",
        scope="type == file", status_manager="checker",
        sort_attrs=("last_check", "last_mod", "size", "none"),
        attributes=_COMMON_ATTRS + ("last_check", "last_success"), triggers=("periodic", "scheduled"),
        schema_columns=("status", "lstchk", "lstsuc", "out")),
    # Robinhood's "lhsm_archive" (doc/templates/includes/lhsm.inc): Lustre HSM.
    # The lhsm status manager is shared by every HSM policy: its columns are
    # lhsm_*, and exist already on a site that runs any HSM policy.
    PolicyType(
        key="archive", title="Archive (Lustre HSM)",
        description="Copy new and modified files to the HSM archive (lhsm.archive). Needs Lustre HSM, and "
                    "Robinhood's HSM columns (added by a maintenance step if no HSM policy exists yet).",
        destructive=False, action="lhsm.archive",
        scope="type == file and no_archive != 1 and (status == new or status == modified)",
        status_manager="lhsm(archive)", extra_definition=("status_current = archiving;",),
        sort_attrs=("last_mod", "last_access", "size", "creation", "none"),
        attributes=_COMMON_ATTRS + ("last_archive", "last_restore"), triggers=("periodic", "scheduled"),
        schema_columns=("status", "archid", "norels", "noarch", "lstarc", "lstrst"), schema_prefix="lhsm",
        lustre=True, archive_id=True, scope_unknown="HSM status (new or modified, not no_archive)"),
)}


class PolicyDoc(BaseModel):
    """One editor-managed policy: what is stored, rendered and validated."""
    model_config = _STRICT
    schema_version: Literal[1] = SCHEMA_VERSION
    id: PolicyId
    type: str
    description: str = ""
    enabled: bool = True
    rules: list[Rule] = Field(min_length=1, max_length=32)
    triggers: list[Trigger] = Field(default_factory=list, max_length=4)
    params: RunParams = RunParams()

    @field_validator("description")
    @classmethod
    def _desc(cls, v: str) -> str:
        if not DESCRIPTION_RE.fullmatch(v) or v != v.strip():
            raise ValueError("description: one line of at most 200 characters, no control characters")
        return v

    @model_validator(mode="after")
    def _valid(self) -> "PolicyDoc":
        t = POLICY_TYPES.get(self.type)
        if t is None:
            raise ValueError(f"unknown policy type {self.type!r}")
        names = [r.name for r in self.rules]
        if len(set(names)) != len(names):
            raise ValueError("two rules have the same name")
        seen: dict[str, str] = {}
        for r in self.rules:
            for fc in r.fileclasses:
                # The core: a fileclass is the target of one rule per policy.
                if fc in seen:
                    raise ValueError(f"fileclass {fc} is already the target of rule {seen[fc]}")
                seen[fc] = r.name
            for c in _conditions(r.condition):
                if c.attr not in t.attributes:
                    raise ValueError(f"rule {r.name}: attribute {c.attr} is not offered for {t.title}")
        for tr in self.triggers:
            if tr.kind not in t.triggers:
                raise ValueError(f"trigger {tr.kind} is not offered for {t.title}")
        if self.params.lru_sort_attr is not None and self.params.lru_sort_attr not in t.sort_attrs:
            raise ValueError(f"lru_sort_attr: one of {', '.join(t.sort_attrs)}")
        if t.destructive:
            # A rule with no condition would act on every entry it targets.
            for r in self.rules:
                if not r.condition.items:
                    raise ValueError(f"rule {r.name}: a {t.title.lower()} rule needs at least one condition "
                                     f"(it would otherwise act on all the {t.noun} it targets)")
        if not t.archive_id and self.params.archive_id is not None:
            raise ValueError(f"archive_id: not offered for {t.title}")
        if not t.volume_limit and self.params.max_action_volume is not None:
            raise ValueError(f"max_action_volume: not offered for {t.title} (a volume means nothing for {t.noun})")
        return self

    @property
    def policy_type(self) -> PolicyType:
        return POLICY_TYPES[self.type]


def _conditions(g: Group):
    for it in g.items:
        if isinstance(it, Group):
            yield from _conditions(it)
        else:
            yield it


def catalog(lustre: bool = True) -> dict:
    """The schema as JSON for the front end (form and realtime checks)."""
    return {
        "schema_version": SCHEMA_VERSION,
        "types": [{"key": t.key, "title": t.title, "description": t.description,
                   "destructive": t.destructive, "action": t.action, "noun": t.noun,
                   "volume_limit": t.volume_limit, "changes_schema": t.changes_schema,
                   "lustre": t.lustre, "archive_id": t.archive_id, "scope_unknown": t.scope_unknown,
                   "sort_attrs": list(t.sort_attrs), "triggers": list(t.triggers),
                   "attributes": [a for a in t.attributes if lustre or not ATTRIBUTES[a].lustre]}
                  for t in POLICY_TYPES.values() if lustre or not t.lustre],
        "attributes": [{"name": a.name, "kind": a.kind.value, "label": a.label, "ops": list(a.ops),
                        "lustre": a.lustre, "advanced": a.advanced, "status": a.status}
                       for a in ATTRIBUTES.values() if lustre or not a.lustre],
        "entry_types": list(ENTRY_TYPES),
        "duration_units": list(DURATION_UNITS),
        "size_units": list(SIZE_UNITS),
        "patterns": {"policy_id": ID_RE.pattern, "rule": RULE_RE.pattern,
                     "fileclass": FILECLASS_RE.pattern, "string": STRING_RE.pattern},
        "limits": {"rules": 32, "triggers": 4, "conditions": MAX_CONDITIONS, "depth": MAX_DEPTH},
    }
