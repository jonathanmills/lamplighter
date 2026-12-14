# Robinhood Web UI: Design Plan

Status: **draft for discussion**. It replaces Robinhood's PHP GUI (`gui_v3`, removed from this repository; tag `robinhood-php-gui-final` keeps the last copy).

## 1. Goals

| Goal | Meaning |
|---|---|
| No PHP | Nothing PHP is installed on any server. PHP is not banned, but security teams treat it as an elevated risk and continuous monitoring (CISA's CDM program in US federal agencies) scrutinises the servers that run it; leaving it out keeps Lamplighter's servers out of that spotlight. |
| Modern, polished UX | The *visual style* of the Checkmk Pro GUI (see section 5.0). Only the look is borrowed, not Checkmk's monitoring concepts. |
| Multi-user auth and ACLs | OpenID Connect login through Keycloak (or a direct LDAP bind), with groups from LDAP (RFC 2307bis or RFC 2307) and ACLs tied to LDAP group membership (section 4). |
| Operational insight | I/O activity ("why is the filesystem slow?"), and cold-data discovery for data managers. |
| Engine untouched | No changes to the C code in `src/`. The UI only reads what Robinhood v3 already writes to MariaDB. |
| Checkmk does all alerting | Robinhood and the UI expose metrics. Checkmk Pro, the site's only alerting tool, holds every threshold and sends every notification (section 7). |

Out of scope for v1: changing data from the UI (deleting, purging, migrating) and running policies from the UI. The UI is read-only and exports lists that other tools act on.

Out of scope permanently: alerting or notification of any kind in Robinhood or the UI. That includes alert states, alert emails and syslog alerts.

## 2. The constraint that shapes everything

Robinhood's main table `ENTRIES` has one row per filesystem entry, so billions of rows at our scale. Robinhood itself creates essentially **one useful index on it: `parent_id`** (see `src/include/db_schema.def`). `last_access`, `last_mod`, `size` and `uid` are **not indexed**.

What that means:

- A query like "files not accessed in 3 years, largest first" is a **full table scan** over billions of rows. That is fine for a nightly job and unacceptable for a page load.
- Adding indexes to `ENTRIES` would slow the engine's write path, which runs the changelog and scan updates. Robinhood also checks its own schema at startup.
- Robinhood already keeps cheap aggregates:
  - `ACCT_STAT`: per uid/gid/type counts, sizes and size profiles, maintained by triggers. Reads are instant.
  - `VARS`: health counters such as `CL_LastRead`, `CL_LastCommit`, `CL_LastCleared` and the last scan times.
  - `NAMES`: name and parent links, indexed. Directory browsing is cheap through `parent_id`.

**Design response:** the web UI never runs unbounded queries against `ENTRIES` while a page loads. Instead:

1. **Live reads** use only cheap, indexed or aggregated sources: `ACCT_STAT`, `VARS`, and `NAMES`/`ENTRIES` by `id` or `parent_id`.
2. A **collector** (a Python batch job, run on a timer) scans `ENTRIES` once per cycle, ideally on a **replica**. It writes pre-computed rollups into a separate `lamplighter_webui` schema that the UI owns. Age histograms, cold-data rankings and per-directory trees all come from these rollups.
3. The collector also **snapshots** `ACCT_STAT` each cycle, giving per-user and per-group usage history. Robinhood itself only stores current values.

```
Lustre ──changelogs──▶ robinhood daemon ──▶ MariaDB (robinhood schema, engine-owned)
                                                │
                                   (replica)    │ read-only
                                                ▼
                               lamplighter-collector ──▶ MariaDB (lamplighter_webui schema: rollups, history)
                                                │
Lustre jobstats ─▶ (spool dir or Prometheus) ─▶ lamplighter-jobstats ─┤
                                                ▼
                       lamplighter-webui API (Python) ◀──▶ browser (static SPA)
                                ▲
                     OIDC IdP ──┘   (behind nginx, TLS)
```

## 3. Technology stack (recommendation)

| Layer | Choice | Why |
|---|---|---|
| API server | **Python 3.12 + FastAPI**, served by Uvicorn/Gunicorn under systemd | Python matches the fork's "modernize toward Python" goal. FastAPI is typed, fast, generates OpenAPI docs, and Rocky 9 ships Python 3.12. |
| DB access | **SQLAlchemy Core** (no ORM) + `mariadb` or `PyMySQL` driver | Hand-written, reviewable SQL against a schema we don't own. Read-only accounts. |
| Collector | Python, same package, run by a **systemd timer** | Same codebase and configuration, no extra runtime. |
| Front end | **TypeScript + React** with React Router, built with **Vite** into static files that the API server serves (one origin, one session cookie) | Large ecosystem for dense data UIs. Node.js runs **only in a build container**: never on developer Macs or servers. |
| UI kit | **No component library.** Hand-written CSS built on the palette tokens (`webui/frontend/src/styles/tokens.css`). **Apache ECharts** for charts. **TanStack Table** later, when tables need virtual scrolling. | Exact control over the Checkmk-style density, the palette and the layout rules, with fewer dependencies. Fonts are the system stack, with Ubuntu first where it is installed; bundling a web font is a separate licensing decision. |
| Web server | **nginx**: TLS termination, serves static assets, reverse proxy to the API | Standard, fits SELinux and FIPS-mode setups. |
| Packaging | **RPM** (`lamplighter-webui`), alongside the existing RPMs | Same deployment path as the rest of Robinhood. |

A lighter alternative is server-rendered HTML with htmx (no JavaScript build step at all). It would help if npm supply-chain policy is a problem, at the cost of a less rich interface. Decide before Phase 1.

## 4. Authentication, directory and access control

**This is a core design goal.** The UI is a true multi-user application. *Who you are* is established by login. *What you may do* is decided by ACLs tied to your **LDAP group memberships**, which follows the same model as Checkmk's user and role management.

Three concerns are kept separate:

| Concern | Source | Notes |
|---|---|---|
| **Authentication** (login) | **OIDC via Keycloak** (preferred), or a **direct LDAP bind** (optional, configurable) | Either method can be enabled, or both. |
| **Directory** (user identity and groups) | **LDAP**, always | Group memberships always come from LDAP, whichever login method was used. |
| **Authorization** (ACLs) | Roles and permissions in the UI, **assigned to LDAP groups** | Managed in the UI's admin pages and stored in `lamplighter_webui`. |

### 4.1 Authentication

**OIDC (Keycloak).** This is the preferred method: the UI never sees user passwords, and users get single sign-on and multi-factor authentication through Keycloak.
- Authorization Code flow with PKCE, implemented **in the back end** (a "backend-for-frontend"). Tokens never reach the browser. The browser holds only an `HttpOnly; Secure; SameSite=Lax` session cookie containing a random session id. `Lax` rather than `Strict` is required, because the return from Keycloak is a cross-site navigation that must carry the cookie. Cross-site writes are refused by an Origin check. Library: Authlib.
- `lamplighter-webui` is a **confidential** Keycloak client with standard flow and PKCE (S256) enabled, and redirect URIs restricted to the UI's hostname. The endpoints come from the realm's `.well-known/openid-configuration` discovery document.
- The logged-in user is mapped to the LDAP directory through a configured claim, `preferred_username` by default, matched against the LDAP `uid`. No roles are needed in Keycloak.
- **Logout** uses RP-initiated logout (Keycloak's `end_session_endpoint`). Back-channel logout should also be enabled, so ending a session in Keycloak ends the UI session.

**Direct LDAP bind (optional).** For sites or situations without Keycloak:
- The user submits a username and password over HTTPS. The back end finds the user's DN with the service account, then **binds as that DN** to verify the password. Passwords are never stored or logged.
- Login rate limiting and lockout logging apply.
- It is off by default (`login.ldap_bind_enabled: false`). Many sites keep no passwords in LDAP at all (smartcard and Keycloak only).

**Login methods (decided 2026-12-02, not yet built).**
- **A new install allows local admin sign-in only.** OIDC and LDAP password login are both off. The only way in is the local admin account (below), from the web UI host itself. The admin then enables **either** OIDC **or** LDAP password login.
- **Never both.** A configuration that enables OIDC and LDAP password login together is rejected at startup with a clear error, rather than one silently winning. (Today the configuration accepts both, and refuses to start with neither; both change.)
- **Only a local admin can change the login method.** Nothing in the web UI can enable, disable or switch login methods. **Decided:** login settings stay in `/etc/lamplighter.d/webui/config.yaml`, which is owned by root and edited only by root (or `sudo`). The web UI reads it and never writes it (its user has no write access). Proposed: a small local command that checks the file, warns where needed, and restarts the service.
- **Switching to LDAP password login warns, and keeps warning.** It has no second factor. The command prints a warning and asks for confirmation, and the change is written to the audit log. While it is on, every page shows admins a banner ("LDAP password login is enabled: sign-ins have no second factor"). The monitoring endpoint reports the active login method, so Checkmk can raise its own warning (Checkmk holds the thresholds; Lamplighter raises no alerts).
- Policy editing and approval are **not** tied to a login method (decided 2026-12-06, reversing a 2026-12-02 idea that they would need an OIDC sign-in). A site may have no OIDC at all, and an LDAP sign-in may be the only way in while OIDC is being set up. Which method staff use to change policies is the site's policy, for its administrators to decide; the editor enforces permissions (`policy.*`), the two-person rule and the audit log, whatever the sign-in.

**The local admin account (decided 2026-12-02, not yet built).** One account, role `admin`, that works without LDAP or Keycloak: for first setup, and afterwards as the break-glass way in when the directory or Keycloak is down.
- **Local only, judged by where the connection really comes from.** nginx forwards every request to the back end at `127.0.0.1:8000`, so "the connection comes from 127.0.0.1" proves nothing: every network user looks local. Proposed: the back end serves local admin sign-in only on a **separate listener that nginx never forwards to**, preferably a Unix domain socket (or a second loopback port), and refuses it on the normal listener whatever the headers say. An admin elsewhere reaches it through SSH (`ssh -L`), which means SSH access to the host is the first check.
- **Its credential** is a password, stored only as a strong hash (argon2 or bcrypt) in its own file under `/etc/lamplighter.d/webui/` (proposed `local-admin.hash`: owner root, group `lamplighter-webui`, mode 0640, so the web UI can check a password but never change it). Never in `config.yaml`, never in LDAP, never in the database. No default password: until one is set, the account does not exist.
- **Always there (decided).** After setup it stays available, locally, as emergency access. There is no setting to disable it. Every local admin sign-in is audited and shown on the monitoring endpoint.
- **Setting and resetting the password, outside the web UI (decided; command proposed).** The way to set or reset it is a root-only command on the web UI host, in the spirit of MariaDB, whose `root@localhost` account authenticates through the Unix socket as the system root user, and whose server can be restarted with `--skip-grant-tables` to recover a lost password. Proposed: `lamplighter-webui-passwd` (in `/usr/sbin`):
  - It runs only as root (effective UID 0), and refuses otherwise. Being root on the host is the proof: it never asks for the old password, so a forgotten password can always be recovered by whoever administers the host.
  - It reads the new password twice from the terminal without echo, or once from standard input with `--stdin` (for automated installs), and refuses any password that breaks the rule (decided): **at least 20 characters, with all four character classes**: at least one uppercase letter, one lowercase letter, one digit and one special character. Only printable ASCII is accepted: letters, digits and the ASCII punctuation characters ``!"#$%&'()*+,-./:;<=>?@[\]^_`{|}~``, which are the special characters. Spaces, tabs and other whitespace are refused anywhere in the password, as are non-ASCII characters: no passphrases. The expected practice is a random password from a password generator, kept in a password manager. The minimum matches the strongest password the macOS Passwords app generates: 20 characters (16 lowercase letters, one uppercase letter, one digit and two hyphens, about 71 bits of entropy, per Apple Platform Security), which meets all four classes. Longer passwords from other generators are welcome. It says which rule failed, never echoing the password.
  - It writes the new hash to a temporary file in the same directory, sets owner, group and mode, `fsync`s it, and renames it into place atomically.
  - It ends every signed-in local admin session (the back end notices the hash file changed and drops them), so a reset also locks out anyone using an old password.
  - It records the reset in the audit log (who ran it, from which terminal, when) and in the system journal, and the monitoring endpoint shows the time of the last reset.
  - It works whether the web UI is running or stopped, and needs no database, LDAP or Keycloak, so it works when those are down.
  - The same command sets the first password at install. Nothing in the web UI can set, change or reveal it.
- It has no LDAP identity, so it has no "own data". It sees what `admin` sees.

### 4.2 LDAP directory

Feature parity with Checkmk's LDAP connection settings is the target.
- **Transport:** `ldaps://` or StartTLS, with **certificate verification required** and a configurable CA bundle. Plain `ldap://` is refused unless explicitly allowed for testing.
- **Server failover:** a list of servers, tried in order. Connect and response timeouts are configurable.
- **Service account:** a bind DN, with the password read from a root-only file and never kept in the main configuration file.
- **Directory types:**
  - **RFC 2307bis** (this site: OpenLDAP with `groupOfNames` groups, users carrying `uid` and `memberOf`).
  - **RFC 2307** (`posixGroup` with `memberUid`).
  - **Active Directory.**
  Each type sets sensible defaults for the attributes and filters below.
- **Users:** user base DN, scope (`sub` or `one`), user filter (for example `(&(objectClass=posixAccount)(uid={username}))`), and attribute mapping for the login ID (`uid`), display name (`cn`), e-mail (`mail`) and the Unix `uidNumber`/`gidNumber`. The Unix IDs link a person to their files in Robinhood.
- **Groups:** group base DN, scope, group filter (for example `(objectClass=groupOfNames)`), and the membership source, which is either the user's `memberOf` attribute or a search for groups whose `member` contains the user's DN. Nested groups are optional.
- **Paged searches** for large directories, and a **cache** of user and group lookups with a short configurable lifetime (for example 5 minutes), refreshed at login.
- An admin **Directory page** (`/admin/directory`, permission `admin.ldap`; built) shows:
  - the effective LDAP settings, with defaults resolved and secrets never shown;
  - a step-by-step **connection test** per server (TLS, certificate subject, issuer and expiry, service bind, user and group searches), with plain-language errors;
  - a **user lookup** that shows the DN, attributes, every group, and which mapping produced each role;
  - a check that every configured role group exists, with its member count.
  Every test and lookup is audited.
- Library: `python-ldap`, whose permissive license avoids the GPLv2 compatibility questions raised by `ldap3` (LGPLv3); see section 10.

Example (site-specific values are placeholders):

```yaml
ldap:
  servers: [ldaps://ldap1.example.org, ldaps://ldap2.example.org]
  ca_file: /etc/pki/tls/certs/site-ca.pem
  bind_dn: cn=lamplighter-webui,ou=services,dc=example,dc=org
  bind_password_file: /etc/lamplighter.d/webui/ldap.secret
  directory_type: rfc2307bis
  users:
    base_dn: ou=people,dc=example,dc=org
    filter: (&(objectClass=posixAccount)(uid={username}))
    attrs: {login: uid, name: cn, mail: mail, uidnumber: uidNumber, gidnumber: gidNumber}
  groups:
    base_dn: ou=groups,dc=example,dc=org
    filter: (objectClass=groupOfNames)
    membership: memberOf        # or: member_search
    nested: false
```

### 4.3 Access control (ACLs)

The model follows Checkmk's: **permissions** are grouped into **roles**, and roles are **assigned to LDAP groups**. A user's effective rights are the union over all their groups.

- **Permissions** (a fixed list defined in code), for example:
  - `dashboard.view`
  - `usage.view_aggregates`
  - `usage.view_all_users`
  - `paths.view_own`, `paths.view_all`
  - `cold.view`, `cold.export`
  - `activity.view`
  - `collector.status.view`
  - `admin.ldap`, `admin.acl`, `admin.audit.view`
  - `policy.view`, `policy.edit`, `policy.reconcile`, `policy.approve`, `policy.approve_large` (the Policy Editor, `doc/policy-editor.md`)
- **Built-in roles** (the authoritative chart of every role's permissions, and of who can delete data, is `doc/ROLES.md`, checked against the code):

  | Role | Typical permissions |
  |---|---|
  | `viewer` | Dashboards and aggregates; no file paths outside their own data |
  | `user` (self-service) | Their **own** usage, cold data and files only |
  | `manager` | Oversight (the data managers' own managers): sees everything, read only; changes, exports and confirms nothing on its own |
  | `data-manager` | Cold-data explorer, owner details, exports of candidate lists; drafts editor-managed policies (identifies what to delete) |
  | `policy-editor` | Create, change and delete editor-managed policies (destructive ones as drafts) |
  | `management-approver` | Confirm destructive policies (purge, rmdir) drafted by someone else; usually mapped with `manager` |
  | `approver` | Confirm small, bounded ones, only where the site turns on `peer_approval` |
  | `admin` | Everything technical, including I/O activity, collector status, LDAP settings and ACL management; not policy approval (a site maps admins to an approver role on purpose) |

- **Data scope** is the second axis, separate from permissions. A role can be restricted to the user's own files (by `uidNumber`), to the user's Unix groups (`gidNumber`), or to specific path prefixes or projects. So a group's PI can see only their project's data.
- **Mapping:** LDAP group DN to one or more roles, managed in the UI's admin pages and stored in `lamplighter_webui`. A bootstrap admin group is set in the configuration file, so the first login can configure the rest.
- **Enforcement:** permissions are checked in the API, on every endpoint and query. The front end only hides what you can't use; it doesn't enforce anything.
- **Audit log:** every login, permission denial, lookup and export is recorded with user identity and client address, as structured JSON to journald (the authoritative copy for the site's log collection). A copy also goes to `lamplighter_webui.audit_log` through a background writer, so admins can search it on the **Audit log page** (built; `admin.audit.view`). That copy is pruned after `collector.audit_retention_days`. Routine successful monitoring polls are not audited (one a minute would bury real events); refused ones are.
- **Access control page** (built; `admin.acl`): a read-only roles × permissions matrix in plain words, and each mapped LDAP group with its members resolved to login names. Role mappings stay in the config file for now. *Open question:* make them editable in the UI (stored in `lamplighter_webui`, audited, with the config file as a fallback)?

**Machine clients** (Checkmk) don't go through LDAP. They use the separate Keycloak client-credentials client with a `monitoring` permission only (section 7.4).

The old GUI's `ldapauth` and `netauth` plugins are not carried over; this design replaces them.

### 4.4 Implementation is original
Checkmk's LDAP connector is part of the commercial Pro edition, not the GPLv2 Community code, so it is not copied or adapted. Checkmk's *documented features and settings* serve only as a functional reference. The implementation is written fresh on standard Python LDAP libraries.

## 5. Views (feature plan)

### 5.0 Visual style
Modelled on the appearance of the Checkmk Pro GUI:
- A compact, collapsible left navigation sidebar, with the main content area taking up most of the screen.
- High information density: compact tables with small, legible type and tight row spacing, so a lot of data fits on screen without feeling cluttered.
- A restrained, mostly neutral palette with a single accent color, and polished light and dark themes.
- Dashboards built from rearrangeable panels (charts, tables, key numbers), each one clicking through to a detailed view.
- A consistent page header with breadcrumbs, a page-level action menu, and quick filters.
- A global search box for jumping to a user, group, project or path.

### 5.0.1 Page structure and layout rules
- **No HTML frames, ever.** No `<frame>`, `<frameset>` or `<iframe>`. (The original Robinhood GUI used a frameset, and `gui_v3` imitates one with an independently scrolling sidebar.)
- **Whole pages.** Every view is a complete page with its own URL: back and forward work, views can be bookmarked and shared, and a reload returns to the same place.
- **One scroll per page.** The sidebar and header may be sticky but are never separate scrolling regions. Only wide tables and code blocks scroll inside their own containers.
- **Publishing-industry panel layout:**
  - Panels sit on a column grid with one gutter size used everywhere, and edges align to shared grid lines.
  - Content sizes panels: there are no fixed-height boxes. Panels in a row equalize height so their bottom edges align.
  - **Never trap whitespace.** No empty pockets inside or between panels. A lone panel at the end of a row spans the row, and the grid packs panels to close gaps.
  - Whitespace is active: it lives in margins and between groups, where it separates sections.
  - At narrow widths, panels reflow and stack in reading order rather than shrinking into slivers.

### 5.1 Overview (landing page)
- Filesystem capacity and inode usage, plus growth trend (from snapshots).
- **Robinhood status**: changelog backlog (`CL_LastRead` versus `CL_LastCleared`, age of the oldest pending record), last full scan, recent policy runs, and when the collector last ran.
- Top users and groups by volume and file count (`ACCT_STAT`).

### 5.2 Users and groups (built)
- Users and Groups tabs: sortable, searchable dense tables from `ACCT_STAT`, with names, e-mail and group descriptions from LDAP (one cached, paged bulk search each), the share of small files (under 32 KiB), and the change since the last collector snapshot.
- A per-user page at `/usage/user/<uid>`: totals, data by last access, files by size, volume over time (snapshots, then the live figure) and the groups the data is charged to.
- Scope: without `usage.view_all_users`, a person sees only their own row and page. The API enforces this.
- Top directories per user arrive with the per-directory rollups (section 6.3).

### 5.3 Cold-data explorer (data managers)
- Age-bucket heatmap: **bytes by last_access or last_mod age** (for example <30d, 30–90d, 90d–1y, 1–3y, >3y) × owner, group or project.
- Ranked **cold directories**: subtrees whose newest access is older than N, sorted by bytes. This is where whole datasets are found, rather than single files.
- For each candidate: owner, group, project, size, file count, oldest and newest access.
- **Export** a candidate list (CSV/JSON) for owner contact or offload tooling, such as migration to cold storage or Glacier.
- Later: owner notification drafts, and tracking a candidate's state (contacted, approved, offloaded).

### 5.4 Activity ("the cluster is slow")

The page was called Triage until 1.4.0; in 1.4.1 its URL, API (`/api/v1/activity`), permission (`activity.view`) and report sources (`activity-jobs`, `activity-targets`, renamed in saved reports by migration 14) took the new name.
What Robinhood can and cannot say:
- It can show **what changed recently**: files and directories by owner with recent `last_mod` or `md_update`, and bursts of metadata activity (changelog rate from `VARS`).
- It **cannot** show live I/O. Lustre updates atime lazily, and ATIME changelog records are off by default. Real I/O by job comes from **Lustre jobstats**, kept on the metadata and storage servers.

The view combines the two:
- Top jobs by metadata operations and by bytes read and written, per Lustre target and over time. Job IDs are shown as Lustre labels them (`jobid_name`): process name and UID by default (for example `dd.1234`, with the UID resolved to a name through LDAP), the hostname, or a scheduler's job ID.
- Recently changed data by user, group and directory, and the changelog rate, linked to the same users.

**No job scheduler dependency.** Lamplighter must work at sites without Slurm (or any scheduler). Scheduler details (user, account, nodes, working directory) may come from **optional plug-ins**, Slurm first, under strict rules: **off by default**, enabled and configured explicitly in `config.yaml`, no scheduler libraries, clients or packages needed to install or run Lamplighter, and no scheduler code runs unless enabled. The Activity page is complete without one: a plug-in only adds details to job IDs that are already that scheduler's. The activity code has a generic job-details hook from the start, whose default does nothing.

**Sources (decided November 2026):** sites should not need new infrastructure, so jobstats come from:
1. **A spool directory (default).** A cron one-liner on each Lustre server (`lctl get_param -n mdt.*.job_stats` / `obdfilter.*.job_stats`) writes timestamped snapshot files; the site moves them by any means (NFS, rsync, scp). Lamplighter never connects to the servers. The files are untrusted input: strict names and size limits, safe parsing, never executed, rotated after processing, and stale servers are flagged.
2. **Prometheus (the only alternative)**, for sites that already scrape jobstats. Metric and label names differ between exporters, so they are mapped in `config.yaml`. Each run asks for each counter's exact change since the previous run, with the spool reader's rules: the value at the end minus the value at the start; a job new on a target counts from zero, as does a counter that went down. Not `increase()`, which takes a series' first sample as a baseline (a short job that ran between two scrapes would vanish) and extrapolates the window's edges. A job's series counts as new only if its scrape target was up at the start (`up_selector`, matched on `up_match_labels`, by default `job` and `instance`): after a failed scrape Prometheus marks the target's series stale, and their return must not count every job's lifetime total, so that interval is lost, as the spool reader loses a gap. Consecutive runs share their edge sample, so they add up to the counter's real change.

Both produce the same normalized records (window, filesystem, target, job ID, metadata operations, bytes read and written). Jobstats are cumulative and Lustre drops idle jobs (`job_cleanup_interval`), so the spool reader takes differences between consecutive snapshots per target and job, and treats a counter that goes down as a reset. A separate, frequent and cheap timer (`lamplighter-jobstats`) does this, independent of the heavy `ENTRIES` collector.

**Storage built for scale (schema version 6).** Raw records are one row per job, per target, per snapshot: at 2,000 running jobs on 5 targets each, with one snapshot a minute, that is 14 million rows a day, all read by every 24-hour Activity page. So `lamplighter-jobstats` stores none of them. It adds each snapshot's figures to totals per job and per target, by minute (kept 25 hours: the longest Activity window plus one) and by hour (kept `retention_hours`), plus filesystem totals per minute for the chart. A window reads whole hours from the hourly tables and only its partial first hour from the minute tables; it starts at the minute that holds its start time. "Targets per job" and "jobs per target" are not additive, so a small presence table (hour, job, target, last seen) keeps them exact for any window. Measured with `lamplighter-scale jobstats` (2,000 jobs, 300 targets, 5 per job, 1% of jobs replaced every minute, 25 hours of snapshots, MacBook dev environment): a snapshot of 10,000 intervals is stored in 0.3 s; the Activity page takes 0.12 s for 15 minutes, 0.25 s for 1 hour, 0.37 s for 6 hours, 0.64 s for 24 hours (about 30,000 different jobs). A test checks that every window, sort order and figure equals the sum of the raw intervals.

### 5.5 Browse and search
- Directory tree browser, cheap through `parent_id` and `NAMES`, showing size and count per subtree from the rollups.
- Lookup by path, or by owner within a subtree. Bounded queries only, with pagination and time limits.

### 5.6 Scheduled reports and graphs (built)

The equivalent of the old PHP GUI's "tasks", custom graphs and stacked graphs, for feature parity with Robinhood (decided 2026-11-28).

- **A report** is one of the UI's exportable tables (a *source*: users, groups, fileclasses, policy status, cold owners, coldest directories, a saved search, Activity jobs or targets) with saved parameters, a schedule (manual, hourly, daily, weekly) and a number of runs to keep (1: the latest only; more: a history). Definitions and runs live in Lamplighter's own schema (`reports`, `report_runs`, migration 8), never in Robinhood's. The old Tasks plugin could write its tables into any configured database.
- **Runs** come from `lamplighter-reports` (systemd timer every 15 minutes, running what is due, with 5 minutes' slack) or "Run now". A run executes **as the report's owner**: their directory entry and roles are looked up again, and the source's permissions plus `reports.manage` must still be held, or the run is recorded as denied. The table comes from the same API code as the page's download (`export.py`), so the same rules and columns apply. Saving an edit makes the editor the owner.
- **Permissions:** every source has one fixed permission set, needed to create, run, see and receive a report of it (for example cold owners: `cold.view` + `cold.export`; users: `usage.view_aggregates` + `usage.view_all_users` + `cold.export`). Creating, editing, deleting and "Run now" also need `reports.manage` (data managers and admins). A report someone may not see answers 404.
- **Email** (optional, `reports.smtp`): the table as a CSV attachment through the site's relay. Recipients are directory users, not free-form addresses, and only those who hold the source's permissions receive it; the others are skipped and named in the run's note. These are informational messages, not system alerts (section 7).
- **Graphs:** a report may plot one value column over its kept runs, summed or stacked by another column (the 8 largest series, the rest "Other"). The Users & groups page also stacks the largest users or groups over the collector runs (the old stacked graph). Stacked charts use the validated categorical palette (`--cat-1`..`--cat-8`, Carolina Blue first), always show a legend and offer the numbers as a table, since four light-theme colours fall under 3:1 contrast against the panel.

### 5.7 Policy editor (released in 1.2.0)

Create, change and delete policies in the web UI (Data › Policy editor). The design, its rules and the first real-world test plan are in `doc/policy-editor.md`; in short:
- **Pages:** the policy list with a "Files on disk" (reconcile) panel; a type catalog; a form limited to the chosen type (rules with fileclasses, a row-based condition builder with all/any groups, triggers, run limits), with a plain-English summary, the exact file text ("Show raw config", line numbers, Copy, the parser's error line highlighted), an **Impact** panel and the policy's history. A destructive policy (purge) shows an approval panel with the diff to review.
- **Storage:** tables `policies` and `policy_history` in `lamplighter_webui` (migrations 009 and 011), rendered to one file per policy in `/var/lib/lamplighter/policies.d/` and an `index.conf` the site's configuration `%include`s. Never Robinhood's database, never hand-written configuration.
- **Checks:** one schema (`policyeditor/schema.py`, served to the form) as you type; then the engine's own parser (`lamplighter --test-syntax`) on a scratch copy of the whole configuration, at most two runs at once.
- **Impact:** a range from the collector's `impact_hist` (section 6.1), or a bounded sample of `ENTRIES` on request; never a scan on a request.
- **Permissions:** `policy.view` (managers, data managers), `policy.edit` (data managers, role `policy-editor`, admins), `policy.approve` and `policy.approve_large` (role `management-approver`: management confirms every deletion of others' data; `approver`, with `policy.approve` alone, only small bounded ones where the site allows it; nobody confirms a change they wrote any part of; `doc/policy-editor.md` "Who approves"), `policy.reconcile`. Users deleting their own files is a separate, self-service design (done as the user, never as root). Every change is audited.

## 6. Collector design (`lamplighter-collector`)

Status: **v1 implemented** (`webui/backend/src/lamplighter_webui/collector.py`), covering the age histogram and the `ACCT_STAT` history. Directory rollups are still to be designed (6.3).

### 6.1 How a run works
- The collector runs from a timer (nightly), never from a web request. Only one collector runs at a time (MariaDB `GET_LOCK`), and each run is recorded in `collector_runs`.
- **Age histogram: one scan, aggregated by MariaDB.** The collector sends a single `SELECT … GROUP BY uid, gid, access_band, modify_band` over `ENTRIES`, with the age bands computed in SQL `CASE` expressions. MariaDB reads every row once, and only a few thousand summary rows come back, whatever the size of the filesystem. Python never streams the entries themselves.
- The scan runs under `max_statement_time` (setting `collector.max_scan_seconds`, 6 h by default), so a runaway scan aborts instead of loading the server indefinitely.
- **`ACCT_STAT` snapshot:** a cheap copy each run (Robinhood's triggers keep `ACCT_STAT` current), which gives usage history over time.
- **Impact histogram** (`collector.impact_hist`, on by default): one more parallel `GROUP BY` over `ENTRIES` into `impact_hist` (migration 010, newest run only): entries and bytes per fileclass list, type, size band and access/modify age bands, for the Policy Editor's impact preview (`doc/policy-editor.md`, "Impact preview"). 4.8 s at 10 million entries with 4 workers.
- **Retention:** the newest `keep_runs` runs are kept, and their rows are deleted with them (`ON DELETE CASCADE`).
- **Where it runs:** point `database` at a **read replica**. A long consistent read on the primary holds InnoDB's undo history while Robinhood writes changelog updates.

### 6.2 Schema (`lamplighter_webui`, managed by numbered migrations in `lamplighter_webui/migrations/`)
- `collector_runs`: start and finish times, status, file count, error.
- `age_hist`: run × uid × gid × access band × modify band → files, bytes, for regular files. Bands: < 7 d, 7–30 d, 30–90 d, 90 d–1 y, 1–3 y, > 3 y. Storing the joint distribution means "written long ago but still read" can also be answered.
- `acct_history`: run × uid × gid × type → entries, bytes, blocks.

The web UI's database user has `SELECT` on Robinhood's schema and full rights on `lamplighter_webui` only. Robinhood's own tables are never written.

### 6.3 Per-directory rollups (built, Phase 3)
Implemented in `lamplighter_webui/rollup.py`, run by the collector on its source connection:
1. A **recursive query** (`WITH RECURSIVE`, MariaDB 10.2+) walks only *directories*, through the `NAMES.parent_id` index, from the root down. The root is found as the parent that is nobody's child. Each directory is mapped to its ancestor at `collector.rollup_depth` (default 4), or to itself when shallower. The result goes into a **TEMPORARY table**, which works on a read-only replica.
2. **One `GROUP BY` over the files** gives totals per tracked directory: files, bytes, newest and oldest access, and bytes not read for 1 and 3 years. A second `GROUP BY` per (directory, owner) gives the top owner.
3. Python adds the totals up the tracked tree. Only directories at depth ≤ `rollup_depth` reach Python. Results go in `dir_rollup` (migration 003).

**Database privilege:** the collector's database user needs `CREATE TEMPORARY TABLES` on Robinhood's schema, in addition to `SELECT`.

**Scale:** cost grows with the number of *directories* (the recursion), plus one more pass over the files. Measure it on a production-size replica (6.4), and lower `rollup_depth` if needed.

**Browse** uses these totals down to `rollup_depth`. Below that it lists entries live through the `parent_id` index (bounded: 500 sub-directories, the 200 largest files, a 10 s statement limit), with no subtree totals. Browsing with `paths.view_all` shows everything. With only `paths.view_own` (the `user` and `viewer` roles), a person browses their own data: the directories that hold some of it, with their own totals (files, volume, last read, cold share) from a per-owner rollup (`dir_rollup_owner`, written by the collector for the latest run only), their own files, and no other person's name (no directory owner unless it is them, no top owner). Any other directory answers "No such directory" (404), so its existence is not confirmed. Below the rollup depth, a sub-directory is listed if they own it or have files directly in it. Cost: one row per tracked directory and owner with data below it; at 10 million entries with 2,000 owners spread over nearly every directory (the synthetic worst case) that is 536,000 rows, stored in about 8 s through multi-row INSERTs. The **coldest-directories** view ranks the leaves of the rollup tree by cold bytes. Hard-linked files are counted once per name.

### 6.4 Scale test (open)
The one-scan approach needs timing on a production-size copy: the expected cost is one full table scan of `ENTRIES`. Run it on the replica once and record the duration here.

## 7. Checkmk monitoring

**Principle:** Robinhood and the UI **report**, and Checkmk **judges**. All thresholds, alert states, notifications and escalation live in Checkmk Pro. Robinhood and the UI publish facts and metrics only.

### 7.1 Robinhood configuration
- Robinhood notifies no one. In the `Log` block, leave `alert_mail` empty and don't route alerts to syslog. On usage triggers, set `alert_high = no` and `alert_low = no`.
- **Policies are the definitions.** Robinhood alert rules and fileclasses (for example "directories with more than 1M entries", "files over 1 TB under /scratch") are still written as normal Robinhood policies, but act only as **classifiers**: the alerter module marks matching entries `alert` or `clear` in the database, and nothing is sent.
- No C changes are needed; this is configuration only.

### 7.2 Services Checkmk sees

| Service | Metrics | Example thresholds (set in Checkmk) |
|---|---|---|
| Robinhood status | Changelog backlog (records), age of the oldest unprocessed record, changelog record rate, time since last scan, daemon running, collector last run | Backlog over 1M records; oldest record over 15 min |
| Policy: *rule or fileclass* (one service per item) | Matching entries, bytes, change since previous run | More than N matches; growth over X per day |
| Usage: filesystem, OST, pool | Used %, bytes, inodes, growth rate | Mirror the purge trigger levels |
| Top users and groups (optional, top N) | Files, bytes, growth per hour or day | Sudden file-count jumps (many-small-files storms) |

Checkmk's predictive levels can be applied to rate metrics to catch "unusual compared with normal" without fixed numbers.

### 7.3 Freshness
- **Cheap and live** (read on every check): Robinhood status from `VARS`, and usage from `ACCT_STAT` and filesystem statistics.
- **From the collector** (updated each collector run, hours apart): per-policy match counts, because counting over all of `ENTRIES` is a full scan. Each metric carries an "as of" timestamp, so Checkmk can flag stale data.

### 7.4 Mechanism
**Design principle: Checkmk polls Robinhood's API.** Nothing is installed on the Robinhood host for monitoring (no Checkmk agent plugin), and Robinhood never pushes to Checkmk.

- **API:** `GET /api/v1/monitoring` on the UI back end. It is read-only and returns JSON of all services and metrics.
- **Machine authentication through Keycloak:** a second Keycloak client, `lamplighter-checkmk`, uses the **client-credentials** grant (a service account) and carries only a `monitoring` role. The Checkmk special agent fetches a short-lived access token and sends it as a Bearer token. The API checks the token's signature against the realm's JWKS, plus its issuer, audience and role. No long-lived static tokens; the client secret is stored in Checkmk's password store. This is independent of how people log in to Checkmk itself (Checkmk's own SSO with Keycloak uses SAML). The special agent is our own code making a standard OAuth 2.0 token request, so the Robinhood side stays entirely OIDC/OAuth 2.0. It must be cheap to call every minute: it reads only live sources and the collector's stored results, and never scans `ENTRIES`.
- **Checkmk plugin (MKP)**, targeting **Checkmk Pro 2.5** (in use: 2.5.0p21):
  - a **special agent**, running on the Checkmk server and configured through `cmk.server_side_calls.v1`, that polls the endpoint;
  - **check plugins** using `cmk.agent_based.v2`, with services discovered per policy, fileclass, OST, pool and user;
  - **rulesets** using `cmk.rulesets.v1`, for the endpoint URL and token, plus threshold rules. Thresholds are set in Checkmk's normal rule screens, so tuning never touches Robinhood.
  - Confirm these API versions against the 2.5 developer documentation before implementing.
- **Early delivery:** the monitoring endpoint can ship before the rest of the UI, as the same back end with only the monitoring routes enabled, so Checkmk can poll it from Phase 2 onward.

## 8. Repository layout

```
webui/
  backend/        # FastAPI app (lamplighter_webui package): api/, auth/, db/, collector/
  frontend/       # React + TS (Vite); `npm run build` → static dist/
  checkmk/        # Checkmk MKP: special agent, check plugins, rulesets
  packaging/      # lamplighter-webui.spec, systemd units, nginx example config
  docs/
```

## 8.5 Scale (target: beyond 100 PB)

Target sites are HPC centres whose Lustre filesystems will grow beyond 100 PB: 5 to 20 billion entries per filesystem, and hardware to match. **One Lamplighter installation serves one filesystem**, like Robinhood (one instance and database per filesystem); a site with several filesystems runs several installations, each a host in Checkmk. What holds today: live pages read ACCT_STAT and indexed NAMES links (cost grows with users and directories, not files); Browse and directory-scoped search are bounded; Checkmk reads pre-computed figures. What must change (in this order):

1. **Scale tests.** A synthetic Robinhood database generator and timing harness: 10^7 to 10^8 entries in the dev environment, 10^9 and more on site hardware. No scale claim without a measurement. *Built: `lamplighter-scale gen` and `lamplighter-scale bench` (in the web UI package, so sites can run them against a scratch server or a replica copy).*

   First measurements (10 million entries, MacBook dev environment, 4 GB buffer pool): page queries 0 to 10 ms (they read ACCT_STAT, NAMES by index and collector output, so they do not grow with file count); directory search in a subtree 0.05 s; collector 381 s, of which the **directory rollup 351 s (92%)**, the age histogram 12 s and fileclass/status counts 16 s. Whole-tree search stopped at its 20 s limit with no matches. So the rollup is redesigned first (item 3 moves ahead of item 2), and whole-filesystem search needs the replica indexes (item 4). *Rollup redesigned:* the old version spent its time in random-access joins (a recursive directory walk that looked up every child in ENTRIES, and two separate file joins) and spilled GROUP BYs to disk (MariaDB's 16 MB temporary-table default). The new one takes the root from VARS, builds the directory tree from directory entries only, and makes ONE pass over the files joined in id order (through a covering index on NAMES (id, parent_id) when a replica has one, otherwise a temporary id-ordered copy), grouping in memory (`collector.work_mem`). At 10 million entries: rollup 351 s → 90 s (68 s with the replica index); whole collector 381 s → 118 s (103 s). Output identical to the old version, directory by directory. *Parallel scans:* the age histogram and fileclass/status counts are split by primary-key range across `collector.workers` connections. Split points come from InnoDB's range estimates (bisection, halving the largest chunk; text ids such as `fsid:inode` leave much of the byte space empty, so empty halves are skipped); 8 chunks per worker go through a queue. Each connection folds its chunks into a server-side MEMORY table and returns it once, because parsing one result per chunk in Python (under the GIL) cost more than the scans. Fileclass lists are grouped on their first 255 bytes, since GROUP BYs on the VARBINARY(1023) column use on-disk temporary tables, with an exact fallback for longer lists. At 10 million entries with 4 workers: age 13 s → 3.9 s, fileclass/status counts 16 s → 2.2 s. *Parallel rollup:* with `collector.scratch_schema` (a writable schema on the same server as Robinhood's database: the single MariaDB instance, or the replica Lamplighter reads), the directory map, and without a covering index the id-ordered copy of NAMES, are ordinary tables there instead of TEMPORARY ones, so `collector.workers` connections share them and join their primary-key ranges in parallel; they are dropped after the run. The collector's user needs full rights on that schema only and SELECT on Robinhood's database, so it cannot change Robinhood's data even on a writable server. Unset, the rollup runs on one connection as before. At 10 million entries: collector 98 s (one worker) → 71 s (4 workers, scratch schema) → 41 s (4 workers, scratch schema, covering index NAMES (id, parent_id)); the remaining serial steps are building the directory map (15 s) and, without the covering index, copying NAMES (27 s).

   Found on the way: the database engine had a 10-second client read timeout for every connection, right for web requests but fatal for the collector at any real scale (its queries run for minutes or hours); batch jobs now have none and rely on MariaDB's max_statement_time.
2. **Jobstats storage.** One row per job and per target per interval (not job x target), and downsampled roll-ups for older data. Job x target x minute is about 400 million rows a week at 2,000 jobs over 20 OSTs.
3. **One collector pass, in parallel.** Today the collector makes three full passes over ENTRIES (age histogram, directory rollups, fileclass/status counts). Combine them, split by primary-key range across parallel workers, on a replica.
4. **Replica indexes for whole-filesystem search.** Opt-in secondary indexes on the read replica only (the primary stays exactly as Robinhood made it), detected by the search API. *Done:* `lamplighter-config replica_indexes status|create|drop <db>` manages ENTRIES (uid, size), (gid, size), (size) and NAMES (id, parent_id), built online (`ALGORITHM=INPLACE, LOCK=NONE`: replication and reads continue), and refuses a non-replica unless `--force-primary`. A whole-filesystem search naming an owner, group or minimum size uses any ENTRIES index with those leading columns, whatever its name: it reads the index biggest first in keyset batches of 5,000 entries, applies the other criteria (names per batch, one result per hard link) and keeps the search limits (1,000 matches, 20 s), so partial answers are the largest matches. A test checks that indexed and walked searches return identical matches. At 10 million entries: building all four indexes took 64 s and 1.9 GiB (about 250 bytes per entry: plan roughly 2.5 TB and many hours of build for 10 billion entries); whole-filesystem search by owner and size went from stopping at the 20 s limit with no matches to 0.38 s, complete (327 matches).

If measurements call for it, an analytical copy of ENTRIES in MariaDB ColumnStore could make whole-filesystem aggregation take seconds.

## 9. Phases

| Phase | Delivers |
|---|---|
| 0. Skeleton | Repo layout, FastAPI app, OIDC login against a local Keycloak container (a test realm with the `lamplighter-webui` and `lamplighter-checkmk` clients), an OpenLDAP test container (RFC 2307bis), LDAP directory lookups and the ACL model, nginx config, read-only DB user, dev environment (Linux container with MariaDB and a sample Robinhood DB). |
| 1. Core | Overview and status, Users/Groups from `ACCT_STAT`, collector v1 (`acct_history` and `age_hist`) **with a scale test**. *Done: Overview, collector v1, a first Cold data page (owners with the most cold data, LDAP contact details, audited CSV export), and Users & groups (sortable tables with LDAP names, small-file share and change since the last snapshot, plus a per-user page with age, sizes, history and groups; viewers see only themselves). Still open: the scale test.* |
| 2. Checkmk | *Done: admin pages (Directory, Access control (read-only), Audit log) and the Checkmk 2.5 plugin (`webui/checkmk`: special agent, 3 services, rulesets, MKP), tested against Checkmk's real APIs. Per-fileclass, per-policy and jobstats services done too (plugin 0.2.0; counts from the collector's fileclass/status pass, migration 005). Still to do: install on the site's real Checkmk 2.5 server (Checkmk publishes x86-64 images only, so not on Apple Silicon).* Monitoring endpoint (deployable on its own), Checkmk 2.5 MKP with a polling special agent (Robinhood status and usage services first, then per-policy services from the collector), Robinhood config guidance for classifier-only alert policies. |
| 3. Data managers | Cold-data explorer, directory rollups, exports, role-based access. *Done: directory rollups, Browse (paths.view_all), coldest directories. Own-files browsing (paths.view_own) done. Scale measured in the dev environment (Scale section).* |
| 4. Triage | Jobstats ingestion (spool directory, then Prometheus), triage dashboard. Rate metrics also feed Checkmk. No job scheduler dependency. *Done: spool source (`lamplighter-jobstats` every minute, migration 004), triage API and page (busiest jobs with owners from LDAP, targets, activity over time, stale sources, Robinhood's recent changes and changelog), no-op job-details hook, RPM units, spool directory and `lamplighter-jobstats` group. Prometheus source done too (the exact change per run with the spool reader's rules, metric/label mapping, checked against a real Prometheus 2.55; until issue #2 it used `increase()`, which lost jobs first seen in a scrape and extrapolated). Still open: rate metrics for Checkmk; trying both sources on a real Lustre system.* |
| 5. Retire PHP | Feature parity check against `gui_v3`, remove `web_gui/` from the build and RPM, RPM packaging for the new UI. *Done: `robinhood-webgui` (PHP) removed from the build and spec; `lamplighter-webui` RPM (`webui/packaging`) with venv, systemd units, collector timer and nginx example, tested by installing it in a fresh Rocky 9.7 container behind nginx. `web_gui/` deleted (last copy: tag `robinhood-php-gui-final`). Feature parity with `gui_v3` reached: file search (directory-scoped or indexed, bounded), per-fileclass and policy-status counts (the Policies page), and a **general data export**: every table the UI shows (users, groups, fileclasses, policy status, Activity jobs and targets, coldest directories, Browse sub-directories and files, search matches, cold owners) downloads as CSV or JSON from the same API endpoint with `?format=csv|json` (`export.py`). Whoever may see a table may export it, except lists of paths or other people's e-mail addresses, which also need `cold.export` (one's own files need nothing more; without it, a users export leaves out e-mail addresses). CSV cells that would start a spreadsheet formula get a leading apostrophe, and every export is audited (`export`, with the table, format and row count). Settled: no x86_64 build host is needed (the contract is an SRPM that `rpmbuild --rebuild` builds on either architecture); `gui_v3`'s scheduled report tasks and custom/stacked graphs are built (section 5.6). Dropped on purpose: access control by client IP address (a job for the firewall or nginx).* |

## 10. Licensing

The fork is a personal project. The only constraint is Robinhood's CeCILL-C license, which treats two kinds of work differently:

| Code | License | Basis |
|---|---|---|
| **New components** in `webui/` (back end, collector, front end, Checkmk MKP) | **GPL-2.0-or-later** | These are *Related Modules* under CeCILL-C: they add functions without modifying Robinhood's source, so the author chooses their license (CeCILL-C article 6.3). |
| **Changes to Robinhood itself** (anything outside `webui/`, for example a Python port of `scripts/type_gen.pl`, or build changes) | **CeCILL-C** | These are *Integrated Contributions*, so the modified software stays CeCILL-C (articles 5.3.2 and 6.2). |

Why "or later": the "or later" grant lets the code be combined with Apache-2.0 code (Apache ECharts, compiled into the front-end bundle) and with LGPLv3/GPLv3 code. Neither of those combinations is allowed under GPLv2-only. It also remains compatible with Checkmk's GPLv2-only plugin APIs, which the MKP imports.

Rules:
- `webui/LICENSE` holds the GPLv2 text, together with a notice that the code is licensed GPL-2.0-or-later.
- Every new source file starts with `SPDX-License-Identifier: GPL-2.0-or-later` and a copyright line.
- **Dependencies** must use GPLv3-compatible licenses: MIT, BSD, ISC, Apache-2.0, PSF, MPL-2.0, LGPL, or GPLv2+/GPLv3. Check the license when adding any Python or npm dependency. Prefer permissive or LGPL libraries, as with `python-ldap` over `ldap3`.
- **No copied code** from proprietary sources (for example Checkmk Pro). Code from GPL-compatible projects may be reused only with its copyright and license notices kept.

## 11. Open questions

1. **Keycloak clients**: can the Keycloak admins create the `lamplighter-webui` (authorization code) and `lamplighter-checkmk` (client-credentials) clients? Does `preferred_username` in tokens always equal the LDAP `uid`?
2. **Replica**: can the collector read from a MariaDB replica of the Robinhood database?
3. **Scale**: roughly how many entries are in `ENTRIES` now, and how fast does it change? This sets the collector's design budget.
4. **JavaScript tooling policy**: is building a React front end with npm on a build host acceptable, or do we need the no-build htmx option?
5. **Self-service**: should ordinary users log in to see their own data, or is it staff only?
6. **Jobstats**: is jobstats collection enabled, and with which `jobid_name`? *Sources decided: spool directory by default, Prometheus as the alternative (section 5.4).*
7. **First policies to monitor**: which conditions caused real slowdowns or data problems recently? Those become the first classifier policies and Checkmk services.
