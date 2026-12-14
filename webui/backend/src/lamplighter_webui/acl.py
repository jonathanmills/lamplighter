# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Access control: permissions, grouped into roles, assigned to LDAP groups.

A user's effective permissions are the union over the roles of every
LDAP group they belong to. A user whose groups map to no role has no
access at all. Permissions are enforced in the API on every request;
the front end only hides what a user cannot use.
"""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum

from .config import AccessConfig
from .ldapdir import norm_dn


class Perm(str, Enum):
    DASHBOARD_VIEW = "dashboard.view"
    USAGE_VIEW_AGGREGATES = "usage.view_aggregates"
    USAGE_VIEW_ALL_USERS = "usage.view_all_users"
    PATHS_VIEW_OWN = "paths.view_own"
    PATHS_VIEW_ALL = "paths.view_all"
    COLD_VIEW = "cold.view"
    COLD_EXPORT = "cold.export"
    REPORTS_MANAGE = "reports.manage"
    ACTIVITY_VIEW = "activity.view"
    COLLECTOR_STATUS_VIEW = "collector.status.view"
    POLICY_VIEW = "policy.view"
    POLICY_EDIT = "policy.edit"
    POLICY_RECONCILE = "policy.reconcile"
    POLICY_APPROVE = "policy.approve"
    POLICY_APPROVE_LARGE = "policy.approve_large"
    ADMIN_LDAP = "admin.ldap"
    ADMIN_ACL = "admin.acl"
    ADMIN_AUDIT_VIEW = "admin.audit.view"


P = Perm
# Everything a reader can see, changing nothing (no exports, no edits).
_READ_ALL = frozenset({
    P.DASHBOARD_VIEW, P.USAGE_VIEW_AGGREGATES, P.USAGE_VIEW_ALL_USERS, P.PATHS_VIEW_OWN, P.PATHS_VIEW_ALL,
    P.COLD_VIEW, P.ACTIVITY_VIEW, P.COLLECTOR_STATUS_VIEW, P.POLICY_VIEW, P.ADMIN_AUDIT_VIEW})
_APPROVE = frozenset({P.DASHBOARD_VIEW, P.POLICY_VIEW, P.POLICY_APPROVE})

BUILTIN_ROLES: dict[str, frozenset[Perm]] = {
    "user": frozenset({P.DASHBOARD_VIEW, P.PATHS_VIEW_OWN}),
    "viewer": frozenset({P.DASHBOARD_VIEW, P.USAGE_VIEW_AGGREGATES, P.PATHS_VIEW_OWN}),
    # Oversight (e.g. the data managers' own managers): sees everything,
    # changes nothing. Approving is a separate role mapped alongside.
    "manager": _READ_ALL,
    # The experts in the data: what to keep and what to purge. They draft
    # policies; a second person approves the destructive ones.
    "data-manager": frozenset({
        P.DASHBOARD_VIEW, P.USAGE_VIEW_AGGREGATES, P.USAGE_VIEW_ALL_USERS,
        P.PATHS_VIEW_OWN, P.PATHS_VIEW_ALL, P.COLD_VIEW, P.COLD_EXPORT,
        P.COLLECTOR_STATUS_VIEW, P.REPORTS_MANAGE, P.POLICY_VIEW, P.POLICY_EDIT}),
    # Writes editor-managed policies (for sites that want drafting apart).
    "policy-editor": frozenset({P.DASHBOARD_VIEW, P.POLICY_VIEW, P.POLICY_EDIT}),
    # Approves bounded destructive policies (purge, rmdir) drafted by
    # someone else; never their own change.
    "approver": _APPROVE,
    # Also approves large ones: no per-run limit, or limits above the site's
    # threshold (policy_editor.approval). Usually mapped with "manager".
    "management-approver": _APPROVE | {P.POLICY_APPROVE_LARGE},
    # Everything technical. Not approval: system administrators know the
    # systems, not the data. A site may map its admins to an approver role.
    "admin": frozenset(Perm) - {P.POLICY_APPROVE, P.POLICY_APPROVE_LARGE},
}

@dataclass(frozen=True)
class Grants:
    roles: frozenset[str]
    permissions: frozenset[Perm]

    def allows(self, perm: Perm) -> bool:
        return perm in self.permissions

    @property
    def has_access(self) -> bool:
        return bool(self.permissions)


class AccessPolicy:
    def __init__(self, cfg: AccessConfig, roles: dict[str, frozenset[Perm]] | None = None):
        self.roles = dict(roles or BUILTIN_ROLES)
        self.bootstrap = {norm_dn(g) for g in cfg.bootstrap_admin_groups}
        self.mapping: dict[str, set[str]] = {}
        for m in cfg.role_mappings:
            unknown = set(m.roles) - self.roles.keys()
            if unknown:
                raise ValueError(f"role mapping for {m.group}: unknown roles {sorted(unknown)}")
            self.mapping.setdefault(norm_dn(m.group), set()).update(m.roles)

    def grants_for(self, group_dns: tuple[str, ...] | list[str]) -> Grants:
        groups = {norm_dn(g) for g in group_dns}
        roles: set[str] = set()
        if groups & self.bootstrap:
            roles.add("admin")
        for g in groups:
            roles |= self.mapping.get(g, set())
        perms: set[Perm] = set()
        for r in roles:
            perms |= self.roles[r]
        return Grants(roles=frozenset(roles), permissions=frozenset(perms))


    def explain(self, group_dns: tuple[str, ...] | list[str]) -> list[dict]:
        """Which of these groups grant which roles, and why (for the admin page)."""
        out = []
        for g in sorted({norm_dn(x) for x in group_dns}):
            roles = sorted(self.mapping.get(g, set()))
            if g in self.bootstrap:
                out.append({"group": g, "roles": sorted(set(roles) | {"admin"}), "via": "bootstrap admin group"})
            elif roles:
                out.append({"group": g, "roles": roles, "via": "role mapping"})
            else:
                out.append({"group": g, "roles": [], "via": None})
        return out
