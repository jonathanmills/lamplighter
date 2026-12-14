# Roles and what they can do

This is the authoritative chart of Lamplighter's web UI roles: every
permission each built-in role holds, and above all **who can cause data to
be deleted**. The chart is checked against the code (`webui/backend/src/
lamplighter_webui/acl.py`) by the development environment's smoke test, so
it cannot drift from what the software enforces.

Permissions are granted to roles, and roles to LDAP groups
(`access.role_mappings` in `/etc/lamplighter.d/webui/config.yaml`; members
of `access.bootstrap_admin_groups` are `admin`). A person's permissions are
the union over all their groups' roles. Everything is enforced in the API on
every request; the interface only hides what a person cannot use. Role
mappings live only in that configuration file: no role can change them from
the web UI.

## Who can delete data

Two principles decide it:

1. **Every user may always delete their own files.** It is their right
   under the filesystem's own permissions (POSIX, and Lustre), whatever
   their web UI role, or none: Lamplighter never takes it away and never
   asks anyone's approval for it. Today they do it on the filesystem with
   `rm`, exactly as the filesystem allows (write permission on the
   directory, and the sticky bit). A self-service way from the web UI is
   planned, done **as the user** so the filesystem still decides
   (`doc/policy-editor.md`, "Self-service deletion").
2. **Deleting files owned by others takes two people:** a data manager
   identifies what to delete, and management confirms it. The rest of this
   section is about that.

**No one can delete a file from the web UI.** There is no delete button for
files anywhere in it. Data is deleted only by the `lamplighter` daemon
running a destructive policy (purge, or remove empty directories), and an
editor-managed destructive policy is in force only after **two different
people** have acted:

| Step | Who | Deletes anything? |
|---|---|---|
| 1. **Identify** what to delete: draft a purge or rmdir policy | `data-manager`, `policy-editor`, `admin` (`policy.edit`) | **No.** A draft is never written to the engine's configuration. |
| 2. **Confirm** the draft (management) | `management-approver` (`policy.approve_large`), never the person who wrote any part of the draft | **Yes, from here on.** The policy is written to the engine's configuration, and the daemon deletes what it matches from its next restart, run after run, until it is disabled or deleted. |
| 2′. Confirm a small, bounded draft (only if the site turns on `policy_editor.approval.peer_approval`) | `approver` (`policy.approve`), never an author of the draft | **Yes, from here on**, as above. |
| **Stop** a deletion: disable or delete a destructive policy | `data-manager`, `policy-editor`, `admin` (`policy.edit`) | No: it takes effect at once, with no second person, because it removes a deletion. |

Also:

- **`admin` cannot confirm deletions** unless the site deliberately maps an
  admins' group to `management-approver` or `approver`. System
  administrators know the systems, not the data.
- **`manager` alone cannot confirm deletions.** It sees everything and
  changes nothing; management confirms by holding `management-approver` as
  well (map the managers' group to `[manager, management-approver]`).
- While `policy_editor.write_enabled` is off (the default), the editor
  writes no files at all, so even a confirmed policy deletes nothing.
- After a restore of the web UI's tables, a destructive policy file found
  on disk is **adopted as a draft and taken out of force** until it is
  confirmed again (`policy.reconcile` cannot put a deletion in force).
- An optional ceiling (`policy_editor.approval.max_count`, `max_volume`)
  refuses any destructive policy that could delete more per run, whoever
  asks.

**Outside the web UI, Lamplighter's roles do not apply.** Be explicit with
your security team about these paths:

- **Users on the filesystem** delete their own files (principle 1) with
  `rm`, as POSIX lets them. Lamplighter neither grants nor restricts that.
- **Root on the Lamplighter host** can write purge policies by hand in the
  site configuration (`/etc/lamplighter.d/<fs>.conf` and what it includes)
  or run one with `lamplighter --run`. No two-person rule applies there:
  it is governed by who holds root on that host.
- **Root on the web UI host**, or anyone who can write its `config.yaml` or
  the `lamplighter_webui` database, can change role mappings or the
  approval settings, and so who confirms.

## Every permission, by role

`yes` means the role holds the permission; `–` means it does not.

<!-- roles-matrix: checked by webui/devenv/tools/check_roles.py; keep the format -->
| Permission | What it allows | `user` | `viewer` | `manager` | `data-manager` | `policy-editor` | `approver` | `management-approver` | `admin` |
|---|---|---|---|---|---|---|---|---|---|
| `dashboard.view` | See the overview dashboard | yes | yes | yes | yes | yes | yes | yes | yes |
| `usage.view_aggregates` | See group usage and their own usage | – | yes | yes | yes | – | – | – | yes |
| `usage.view_all_users` | See every user's usage | – | – | yes | yes | – | – | – | yes |
| `paths.view_own` | Browse their own files | yes | yes | yes | yes | – | – | – | yes |
| `paths.view_all` | Browse everyone's files | – | – | yes | yes | – | – | – | yes |
| `cold.view` | See cold data and the owners to contact | – | – | yes | yes | – | – | – | yes |
| `cold.export` | Export lists of paths and owner contact details (CSV/JSON) | – | – | – | yes | – | – | – | yes |
| `reports.manage` | Create, edit, run and delete scheduled reports (report definitions, not data) | – | – | – | yes | – | – | – | yes |
| `activity.view` | See I/O activity (jobs, Lustre targets) | – | – | yes | – | – | – | – | yes |
| `collector.status.view` | See collector runs | – | – | yes | yes | – | – | – | yes |
| `policy.view` | See editor-managed policies, their impact and history | – | – | yes | yes | yes | yes | yes | yes |
| `policy.edit` | Draft destructive policies (deletes nothing); create and change the others; disable or delete any (at once) | – | – | – | yes | yes | – | – | yes |
| `policy.reconcile` | Reconcile the policy files, adopt files (destructive ones as drafts), confirm the identity, stage schema changes | – | – | – | – | – | – | – | yes |
| `policy.approve` | Confirm a destructive draft someone else wrote: small, bounded ones only, and only with `peer_approval` on | – | – | – | – | – | yes | yes | – |
| `policy.approve_large` | Confirm any destructive draft someone else wrote (management) | – | – | – | – | – | – | yes | – |
| `admin.ldap` | Directory settings, connection test, user lookup | – | – | – | – | – | – | – | yes |
| `admin.acl` | See roles, permissions and who holds them (read only) | – | – | – | – | – | – | – | yes |
| `admin.audit.view` | Read the audit log | – | – | yes | – | – | – | – | yes |

## The roles, in a sentence each

- **`user`**: anyone with an account: their own files and the dashboard.
- **`viewer`**: read-only staff: aggregates and their own files.
- **`manager`**: oversight (the data managers' own managers): sees
  everything, changes nothing. Usually mapped with `management-approver`.
- **`data-manager`**: the experts in the data sets: cold data, owners,
  exports, reports, and drafting policies (identifying what to delete).
- **`policy-editor`**: drafts policies, for sites that keep drafting apart
  from data management.
- **`approver`**: confirms small, bounded deletions drafted by someone else,
  only where the site allows peer approval.
- **`management-approver`**: management's confirmation of deletions drafted
  by someone else.
- **`admin`**: everything technical (directory, access chart, reconcile,
  audit), but no confirmation of deletions.

The design behind this is in `doc/policy-editor.md` ("Who approves") and
`doc/webui-design.md` (section 4).
