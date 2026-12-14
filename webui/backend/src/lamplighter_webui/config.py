# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Configuration, loaded from one YAML file.

The file is named by the LAMPLIGHTER_WEBUI_CONFIG environment variable
(default /etc/lamplighter.d/webui/config.yaml). Secrets never appear in it:
each one is read from its own file (``*_file`` settings), which
should be readable only by the service account.
"""

from __future__ import annotations

import os
from enum import Enum
from pathlib import Path
from typing import Literal

import yaml
from pydantic import BaseModel, ConfigDict, Field, model_validator


def read_secret(path: str) -> str:
    return Path(path).read_text(encoding="utf-8").strip()


class ServerConfig(BaseModel):
    base_url: str = Field(description="Public URL of the UI, e.g. https://lamplighter.example.org")
    session_secret_file: str
    session_ttl_seconds: int = 8 * 3600
    # Lax (not Strict): the OIDC callback is a cross-site top-level
    # navigation from the identity provider, and must carry the cookie.
    cookie_samesite: Literal["lax", "strict"] = "lax"
    # Directory holding the built front end (index.html, assets/).
    frontend_dir: str | None = None


class OIDCConfig(BaseModel):
    enabled: bool = True
    issuer: str
    client_id: str
    client_secret_file: str
    ca_file: str | None = None
    scope: str = "openid profile email"
    username_claim: str = "preferred_username"


class DirectoryType(str, Enum):
    rfc2307bis = "rfc2307bis"
    rfc2307 = "rfc2307"
    active_directory = "active_directory"


class LDAPUsers(BaseModel):
    base_dn: str
    scope: Literal["sub", "one"] = "sub"
    filter: str | None = None          # {username} is substituted (escaped)
    login_attr: str | None = None
    name_attr: str = "cn"
    mail_attr: str = "mail"
    uidnumber_attr: str = "uidNumber"
    gidnumber_attr: str = "gidNumber"


class LDAPGroups(BaseModel):
    base_dn: str
    scope: Literal["sub", "one"] = "sub"
    filter: str | None = None
    # "memberof": read the user's memberOf attribute (RFC 2307bis, AD).
    # "member_search": search groups whose member (or memberUid) names the user.
    membership: Literal["memberof", "member_search"] | None = None
    nested: bool = False


class LDAPConfig(BaseModel):
    servers: list[str]
    starttls: bool = False             # for ldap:// URLs; ldaps:// is always TLS
    ca_file: str | None = None
    allow_insecure: bool = False       # permit plain ldap:// (tests only)
    bind_dn: str
    bind_password_file: str
    directory_type: DirectoryType = DirectoryType.rfc2307bis
    timeout_seconds: float = 5.0
    cache_ttl_seconds: int = 300
    users: LDAPUsers
    groups: LDAPGroups

    @model_validator(mode="after")
    def _defaults_for_type(self) -> "LDAPConfig":
        t = self.directory_type
        u, g = self.users, self.groups
        if u.login_attr is None:
            u.login_attr = "sAMAccountName" if t is DirectoryType.active_directory else "uid"
        if u.filter is None:
            u.filter = (f"(&(objectClass=user)({u.login_attr}={{username}}))"
                        if t is DirectoryType.active_directory
                        else f"(&(objectClass=posixAccount)({u.login_attr}={{username}}))")
        if g.filter is None:
            g.filter = {"rfc2307bis": "(objectClass=groupOfNames)",
                        "rfc2307": "(objectClass=posixGroup)",
                        "active_directory": "(objectClass=group)"}[t.value]
        if g.membership is None:
            g.membership = "member_search" if t is DirectoryType.rfc2307 else "memberof"
        for url in self.servers:
            if url.startswith("ldap://") and not (self.starttls or self.allow_insecure):
                raise ValueError(f"{url}: plain LDAP refused; use ldaps:// or starttls: true")
        return self


class LoginConfig(BaseModel):
    ldap_bind_enabled: bool = False    # direct LDAP password login (form)


class RoleMapping(BaseModel):
    group: str                         # LDAP group DN
    roles: list[str]


class AccessConfig(BaseModel):
    # Bootstrap: members of these groups are admins regardless of the
    # role mappings below, so the first login can set up the rest.
    bootstrap_admin_groups: list[str] = []
    role_mappings: list[RoleMapping] = []


class DatabaseConfig(BaseModel):
    host: str
    port: int = 3306
    name: str
    user: str
    password_file: str


class CollectorConfig(BaseModel):
    keep_runs: int = 90                # older runs (and their rows) are deleted
    # Abort the scan if it runs longer than this (MariaDB max_statement_time).
    max_scan_seconds: int = 6 * 3600
    # Per-directory subtree totals are kept down to this depth below the
    # filesystem root (Browse, coldest directories). Deeper levels roll up
    # into their ancestor at this depth.
    rollup_depth: int = 4
    # Memory per collector query for in-memory grouping and temporary
    # tables (MariaDB session tmp_table_size / max_heap_table_size; the
    # server's 16 MB default makes large GROUP BYs spill to disk).
    work_mem: int = 2 * 1024**3
    # Parallel connections for the plain scans of ENTRIES (age histogram,
    # fileclass and status counts), each scanning a range of the primary
    # key. Use about as many as the database server has cores to spare.
    workers: int = 4
    # Optional writable schema on the same server as `database` (single
    # MariaDB instance, or a dedicated replica), for the directory rollup's
    # shared work tables, so its file pass runs on `workers` connections.
    # The collector's user needs ALL on it (and only SELECT on Robinhood's
    # database). Unset: the rollup runs on one connection with TEMPORARY tables.
    scratch_schema: str | None = None

    @model_validator(mode="after")
    def _check_scratch(self) -> "CollectorConfig":
        import re
        if self.scratch_schema is not None and not re.fullmatch(r"[A-Za-z0-9_]{1,64}", self.scratch_schema):
            raise ValueError("collector.scratch_schema: letters, digits and _ only")
        return self
    # Audit events older than this are deleted from the database copy
    # (journald keeps its own retention).
    audit_retention_days: int = 400
    # Entries and bytes per Robinhood fileclass and policy status: one more
    # GROUP BY pass over ENTRIES per run (Policies page, Checkmk services).
    policy_counts: bool = True
    # The Policy Editor's impact preview: one more GROUP BY pass per run into
    # a histogram by fileclass list, type, size and age bands (impact_hist,
    # newest run only; doc/policy-editor.md "Impact preview").
    impact_hist: bool = True


class JobstatsSpool(BaseModel):
    # Each Lustre server drops <host>.<unix time>.jobstats files here
    # (written as .tmp, then renamed). The service account owns it.
    directory: str = "/var/spool/lamplighter-jobstats"
    max_file_bytes: int = 64 * 1024 * 1024
    # Snapshots further apart than this are not differenced (a gap would
    # smear hours of activity into one interval): the newer one becomes
    # the next baseline.
    max_interval_seconds: int = 900


class JobstatsPrometheus(BaseModel):
    url: str                            # e.g. https://prometheus.example.org:9090
    ca_file: str | None = None
    bearer_token_file: str | None = None
    timeout_seconds: float = 10.0
    # Metric and label names differ between exporters, so they are mapped
    # here. Each metric is a counter; lamplighter-jobstats asks for its exact
    # change since its previous run, as the spool reader computes it (a job
    # new on a target counts from zero, a reset counts from zero).
    job_label: str = "jobid"
    target_label: str = "target"
    source_label: str = "instance"
    # Optional: the label naming the operation (open, getattr...) on the
    # md_ops counter, to show which requests dominate.
    op_label: str | None = None
    # Each value is a counter selector, e.g. lustre_job_stats_total{target=~".*MDT.*"}.
    # At least md_ops or read_bytes/write_bytes should be mapped.
    metrics: dict[Literal["md_ops", "read_bytes", "write_bytes", "read_ops", "write_ops",
                          "other_ops"], str] = {}
    # A gap longer than this (Prometheus unreachable) is not filled in.
    max_interval_seconds: int = 900
    # A job's series new since the previous run counts from zero only when
    # its scrape target was up then (otherwise a target recovering from a
    # failed scrape would count every job's lifetime total). The targets'
    # health series, and the labels it shares with the jobstats series:
    # Prometheus' own target labels, unless a site relabels them.
    up_selector: str = "up"
    up_match_labels: list[str] = ["job", "instance"]


class JobstatsConfig(BaseModel):
    source: Literal["spool", "prometheus"] = "spool"
    spool: JobstatsSpool = JobstatsSpool()
    prometheus: JobstatsPrometheus | None = None
    retention_hours: int = 7 * 24
    # A source whose newest snapshot is older than this is shown as stale.
    stale_after_seconds: int = 300
    # How to read Lustre's job IDs (jobid_name). Named groups "process",
    # "uid" and "host" are shown when present; the default matches
    # Lustre's default "%e.%u" (process name and numeric UID).
    jobid_pattern: str = r"^(?P<process>.+)\.(?P<uid>\d+)$"
    # Optional scheduler details for job IDs. Only "none" exists today;
    # scheduler plug-ins are opt-in and never required.
    job_details: Literal["none"] = "none"

    @model_validator(mode="after")
    def _check(self) -> "JobstatsConfig":
        import re
        re.compile(self.jobid_pattern)
        if self.source == "prometheus" and (self.prometheus is None or not self.prometheus.metrics):
            raise ValueError("jobstats.source is prometheus: configure jobstats.prometheus with metrics")
        return self


class MonitoringConfig(BaseModel):
    enabled: bool = True
    audience: str                      # expected "aud" in machine tokens
    required_role: str = "monitoring"  # client role on the audience client


class SmtpConfig(BaseModel):
    """A site mail relay, for emailing scheduled reports (optional)."""
    host: str
    port: int = 25
    starttls: bool = True              # upgrade the connection before sending
    from_address: str                  # e.g. lamplighter@example.org
    username: str | None = None
    password_file: str | None = None


class ReportsConfig(BaseModel):
    # Runs per report kept at most (a report keeps 1 to this many).
    max_keep_runs: int = Field(400, ge=1, le=10000)
    # Without smtp, reports are stored and downloaded only (no email).
    smtp: SmtpConfig | None = None


class ApprovalConfig(BaseModel):
    """Who confirms a destructive policy (doc/policy-editor.md, "Who approves").

    By default management (policy.approve_large, role management-approver)
    confirms every one: it deletes data owned by others. With
    ``peer_approval`` any approver (policy.approve) may confirm one whose
    per-run limits are set and, times the most runs its triggers allow a
    day, at most ``peer_max_count_per_day``/``peer_max_volume_per_day``.
    Above ``max_count``/``max_volume`` per run (unset: no ceiling) nothing
    is accepted. Unknown keys are refused: a misspelt ceiling must not
    vanish silently."""
    model_config = ConfigDict(extra="forbid")
    peer_approval: bool = False
    peer_max_count_per_day: int = Field(100_000, ge=1)
    peer_max_volume_per_day: str = "10TB"
    max_count: int | None = Field(None, ge=1)
    max_volume: str | None = None

    @model_validator(mode="after")
    def _sizes(self):
        from .policyeditor.schema import size_bytes
        for name in ("peer_max_volume_per_day", "max_volume"):
            v = getattr(self, name)
            if v is not None:
                try:
                    if size_bytes(v) == 0:
                        raise ValueError
                except ValueError:
                    raise ValueError(f"{name}: a size above zero, like 10TB (B, KB, MB, GB, TB, PB)")
        return self


class PolicyEditorConfig(BaseModel):
    """The Policy Editor (doc/policy-editor.md). Off unless enabled.

    Its state is in the store (lamplighter_webui); it writes only to the
    managed directory, which the hand-written ``core_config`` pulls in
    with one line: %include "<managed_dir>/index.conf".
    """
    enabled: bool = False
    fs_name: str = Field(description="The filesystem these policies are for (identity guard)")
    core_binary: str = "/usr/sbin/lamplighter"
    core_config: str = Field(description="The hand-written main config, e.g. /etc/lamplighter.d/lustre1.conf")
    managed_dir: str = "/var/lib/lamplighter/policies.d"
    history_dir: str = "/var/lib/lamplighter/policies.history"
    quarantine_dir: str = "/var/lib/lamplighter/policies.quarantine"
    # Off: saving updates the table only, and reconcile only reports what
    # it would do. Turn on after the first real-world test (Part 2).
    write_enabled: bool = False
    check_timeout_seconds: float = Field(30, gt=0, le=300)
    # Extra environment for the syntax checker (dev: LD_LIBRARY_PATH).
    checker_env: dict[str, str] = {}
    lustre: bool = True                # offer Lustre-only attributes (ost_pool...)
    approval: ApprovalConfig = ApprovalConfig()
    # History copies of replaced or removed policy files (history_dir): kept
    # while younger than history_keep_days, and always the newest
    # history_keep_min of each file. policy_history in the table keeps the
    # same text. Quarantined files are never pruned.
    history_keep_days: int = Field(90, ge=1, le=36500)
    history_keep_min: int = Field(5, ge=1, le=1000)
    # "Count by sampling" (impact preview, tier 2): rows read from ENTRIES
    # per sample, each statement capped at 2 s. The cost does not grow with
    # the filesystem.
    sample_rows: int = Field(20_000, ge=1_000, le=200_000)

    @model_validator(mode="after")
    def _paths(self) -> "PolicyEditorConfig":
        for name in ("core_binary", "core_config", "managed_dir", "history_dir", "quarantine_dir"):
            v = getattr(self, name)
            if not v.startswith("/") or ".." in v.split("/"):
                raise ValueError(f"policy_editor.{name}: an absolute path without '..'")
        dirs = {self.managed_dir.rstrip("/"), self.history_dir.rstrip("/"), self.quarantine_dir.rstrip("/")}
        if len(dirs) != 3:
            raise ValueError("policy_editor: managed, history and quarantine directories must differ")
        return self


class Settings(BaseModel):
    server: ServerConfig
    oidc: OIDCConfig | None = None
    ldap: LDAPConfig
    login: LoginConfig = LoginConfig()
    access: AccessConfig = AccessConfig()
    database: DatabaseConfig           # Robinhood's schema: read only (ideally a replica)
    store: DatabaseConfig              # the web UI's own lamplighter_webui schema: read-write
    collector: CollectorConfig = CollectorConfig()
    monitoring: MonitoringConfig | None = None
    jobstats: JobstatsConfig | None = None   # None: Activity shows the database's side only
    reports: ReportsConfig = ReportsConfig()
    policy_editor: PolicyEditorConfig | None = None

    @model_validator(mode="after")
    def _need_a_login_method(self) -> "Settings":
        if not ((self.oidc and self.oidc.enabled) or self.login.ldap_bind_enabled):
            raise ValueError("enable at least one login method: oidc or login.ldap_bind_enabled")
        return self


def load_settings(path: str | None = None) -> Settings:
    path = path or os.environ.get("LAMPLIGHTER_WEBUI_CONFIG", "/etc/lamplighter.d/webui/config.yaml")
    with open(path, encoding="utf-8") as fh:
        return Settings.model_validate(yaml.safe_load(fh))
