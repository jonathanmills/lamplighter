# Lamplighter backlog (after 1.0)

Ideas for after the 1.0 release. 1.0 is tagged when every web UI
feature and the scale testing are complete. Nothing here is scheduled
or designed yet. Each entry records the idea, why it matters, the
questions to settle first, and how it fits the project's standing rules
(`CLAUDE.md`, `doc/COMPATIBILITY.md`). The order is the order the ideas
were proposed, not a priority.

**Release plan (decided 2026-11-28):**
- **1.1:** the Blue theme (item 1, done) and the first steps of the Rust
  work (item 2).
- **Not in 1.1:** the policy editor (item 3), quota emails (item 4) and
  support tickets (item 5).

**Before tagging 1.1:**
- Screenshots of the Blue theme for `README.md`, next to the existing
  gallery (`doc/screenshots/`, made with
  `webui/devenv/tools/screenshot.py`): at least the overview, and a few
  of the other pages, so the README shows all three themes.

---

## 1. Blue theme (done after 1.0.0)

**Built 2026-11-28** (commit `e9fff3bd`): a third theme, a cool middle
ground between Dark and Light.
- The lightest blues are the surfaces, and Carolina Blue fills buttons
  and selections.
- The sidebar runs from medium blue to deep navy, with the lamp lit in
  amber.
- Purple and orange take over the charts from blue.
- Choose it in the user menu (Dark · Light · Blue).

Still open: the server-rendered sign-in page uses the dark styling in
every theme.

---

## 2. Rust, from the outside in

**Idea:** a slow, ongoing rewrite of Robinhood's C core in Rust,
starting with the least risky parts (read-only tools) and ending with
the riskiest (policy actions that delete data). Each step must be
proven identical to the C behaviour.

**Why:**
- **Better threading.** Robinhood's core is a multi-threaded pipeline. In
  Rust most data races and missed locks are compile errors, which makes
  it far safer to raise concurrency.
- **Better performance, possibly,** through rewrites with better
  algorithms, such as batched database writes or more concurrent
  metadata requests. A plain translation would run at about C speed: the
  core mostly waits on the Lustre metadata servers and MariaDB, not on
  the CPU. The gains come from redesign, which Rust makes less risky.
- **Safer memory management.** The core runs as root for weeks at a time
  and parses paths and changelog records. Rust rules out buffer
  overflows, use-after-free bugs and similar memory errors by
  construction. Memory-safe languages are also what CISA and the NSA
  recommend, which counts for security reviews.

**Questions:** all for a dedicated planning conversation first:
- the order of components
- the differential test harness (C and Rust run against the same input
  and their output compared)
- calling Lustre's C library (`liblustreapi`)
- packaging
- feature-branch rules

**Fit:** the database schema, configuration syntax, module names and
the `robinhood` database user never change. Until the plan exists, the
rule "leave the C engine alone" stands.

---

## 3. Policy editor

**Idea:** create, edit and delete policies from the web UI, without
hand-editing configuration files.

**Why:** editing policy files by hand on a server is error-prone, and
mistakes in purge policies are costly. A form with validation, previews
and an audit trail is safer.

### Design intent (decided 2026-12-02, not yet built)

**Storage:**
- UI-managed policies are configuration files, one file per policy, in
  `/var/lib/lamplighter/policies.d/`. The hand-written configuration in
  `/etc/lamplighter.d/` pulls them in with `%include`.
- The editor never touches hand-written configuration. Policies written
  there are protected: the UI can't edit or delete them.
- Not under `/run`: it is tmpfs and does not survive a reboot.
- This replaces the earlier idea of a database table as the source of
  policy definitions.

**Flow:**
1. **Select a policy type.** A catalog of the supported types (purge,
   archive, rmdir, checksum...), each with a one-line description.
   Destructive types (purge, rmdir) look different (color and icon). The
   user picks exactly one.
2. **Configure the policy.** The UI switches modes: the title and
   breadcrumb name the chosen policy, and the form shows only the
   parameters, triggers and rule options valid for that type.
   - Layers: fileclass (which files), rule condition (when a rule
     applies), trigger (when the policy runs), run parameters (how
     aggressively).
   - The most common options first, the rest under "Advanced".
   - A plain-language summary sentence that updates as the user edits.
   - The generated configuration text beside the form, read-only.
   - A preview: a short list of example files the policy would match
     (path, owner, size, age), not a count or a total. It reads
     `ENTRIES` with `LIMIT` (for example 100 matches), stops after a
     fixed number of rows examined and a statement time limit
     (`max_statement_time`), and so never scans the whole table. If
     the cap is reached first, the preview says "no examples found in
     the first N entries", never "matches nothing". Showing paths
     follows the usual `paths.view_*` rules.
3. **Validate, in two tiers.**
   - Tier 1, realtime: each field is checked against one shared schema
     (allowed types, attributes, operators per attribute type, ranges,
     duration formats). The same schema generates the form.
   - Tier 2, authoritative: generate the configuration text from the
     structured input, then run the real parser on it, in the context of
     the full include set. Only Tier 2 may authorize a write.
   - Anything that fails either tier is rejected, with the error shown
     next to the field responsible.
4. **Write, only after Tier 2 passes.**
   - The filename is a validated slug (`[a-z0-9_-]+`), never raw user
     text.
   - Write a temporary file in the target directory, fsync, then rename
     it into place atomically.
   - Before an overwrite or delete, move the old file to a history
     directory.
   - Make the running daemon pick up the change (see below).

**Who may see and edit (decided 2026-12-02):**
- Two new permissions, enforced in the API like every other one:
  `policies.view` (read-only: the list, each policy's form, summary and
  generated text, and its history) and `policies.edit` (create, edit,
  delete).
- `admin` has both, as it has every permission.
- A new built-in **`manager`** role: a viewer who can see data that
  isn't theirs. Managers see all data and the policies that exist,
  strictly read-only. The role has `dashboard.view`,
  `usage.view_aggregates`, `usage.view_all_users`, `paths.view_own`,
  `paths.view_all`, `cold.view`, `triage.view` and `policies.view`.
  It has nothing that changes anything: not `policies.edit` or
  `reports.manage`, no `admin.*`, and not `cold.export`. Sites map
  their managers' LDAP group to it. The role doesn't depend on the
  editor and could be added before it, if asked.
- **`data-manager`** is a manager trusted to create purge policies,
  and little more. Data managers see all data, as managers do, and
  can also create, edit and delete policies (`policies.edit`). They
  keep the permissions the role already has (`cold.export`,
  `reports.manage`, `collector.status.view`) and gain `triage.view`
  and `policies.view`, so the role covers everything `manager` has.
  **Policy types (decided 2026-12-02):** data managers may not create,
  edit or delete rmdir policies (`rmdir.inc`, `rmdir_old.inc`) or
  checksum policies (`check.inc`); those stay with `admin`. For now
  they may handle every other type, purge included. So editing is
  checked per type: rmdir and checksum need a second permission,
  `policies.edit_restricted`, which only `admin` holds. Data managers
  still see those policies read-only.
  They are far below `admin`: no `admin.*` permission, so no access to
  administrative settings. That means none of the LDAP directory
  connections, OpenID Connect (Keycloak) login settings, role mappings
  or the audit log (`admin.ldap`, `admin.acl`, `admin.audit.view`).
- Unprivileged users (`user`, `viewer`) get neither. The policy pages
  are absent from their navigation and the API refuses them.
- Every create, edit and delete is recorded in the audit log.

**Security rules:**
- Never build configuration text by concatenating user strings: always
  generate it from validated, structured data.
- Allowlist every field. Anything not in the schema is rejected.
- Free-text command actions (`cmd`) are out of scope for v1, or limited
  to an allowlist the admin defines: they run with the engine's
  privileges.
- The validator runs unprivileged, with a timeout.
- Every file operation is guarded against path traversal.

### Answers from the source (checked 2026-12-02)

- **`%include` takes one file per directive**, no directory or
  wildcard (`src/cfg_parsing/conf_lex.l`). The value can be `$VAR`, and
  relative paths resolve against the including file's directory.
  Includes nest at most 10 deep. So the editor must keep an index file
  (`policies.d/index.conf`, listing one `%include` per policy), and
  replace it atomically too. Temporary and history files are never
  read, because nothing globs.
- **The parser:** the C parser reads a file by name. The Rust parser
  (`rust/crates/lamplighter-config`, proven identical to C in Rust
  stage 1) also has `parse_bytes`, which parses text held in memory.
  The policy-loading layer (stage 2a) is also ported to Rust and proven
  identical, so it can check meaning (fileclass and policy references,
  status managers) as well as syntax, in-process and with no temporary
  file. Includes inside the text are still read from disk.
- **Syntax check:** `lamplighter --test-syntax -f <file>` parses every
  block (parsing mask set to all) and exits 0 with "has been read
  successfully".
- **Reloading:** `SIGHUP` reloads some settings, but **not policies**.
  `reload_policies()` in `src/policies/policy_loader.c` is a TODO stub,
  and a change in the number of policies logs "program restart required".
  Some run parameters (`nb_threads`, `queue_size`, `lru_sort_attr`)
  also can't change without a restart. A running daemon picks up an
  edited policy only on restart (`systemctl restart lamplighter@<fs>`),
  unless the C engine changes. One-shot runs (`--run=<policy> --once`
  from a timer) read the configuration afresh each time.

### Conflicts with the standing rules (to settle before building)

- **Preview cost (settled 2026-12-02).** A preview is examples, not
  a count (see the flow above), so it is a bounded query and fits the
  rule against full scans on a request. A rule that matches rarely may
  show no examples within the cap; that is acceptable.
- **Privilege boundary.** The daemon runs as root and acts on whatever
  is in `policies.d/`. If the web UI's user (`lamplighter-webui`) can
  write there, a compromised web UI can purge any file. The options: a
  small privileged helper that accepts only structured requests and
  regenerates the file itself, or a second person's approval before a
  purge or rmdir policy is written.
- **Reload needs the C engine or a restart.** A restart is privileged
  (same helper), and it interrupts changelog reading and running
  policies. Making SIGHUP reload policies would be a C change, which
  must be raised first.

### Other open questions

- Which policy types, attributes and trigger kinds v1 supports. Policy
  types map to the templates in `doc/templates/includes/*.inc`
  (`tmpfs` cleanup, `lhsm`, `backup`, `rmdir`, `check`...). Alert
  policies are classifiers only, never alerts (Checkmk does alerting).
- **Ownership of a policy.** In Robinhood a policy is a
  `define_policy` block plus `<name>_rules`, `<name>_trigger` and
  `<name>_parameters` blocks. Does the editor own whole policies only,
  or can it add rules to a hand-written policy? Fileclasses are global,
  so UI-made fileclass names need a prefix to avoid colliding with
  hand-written ones.
- **One directory per filesystem?** Hosts that run several
  `lamplighter@<fs>` instances need `policies.d/<fs>/`.
- **A second person's approval** for purge and rmdir policies.
- **Version history and rollback**, built on the history directory.

**Fit:** Robinhood configuration files keep working unchanged when
copied to `/etc/lamplighter.d/`. The UI-managed directory is an
optional Lamplighter addition, and the configuration syntax never
changes.

---

## 4. Quota emails to users

**Idea:** automatic emails to users who have hit their quota, or who
are close to it.

**Why:** users usually find out they're over quota when a job fails.
An early warning saves compute time and support tickets.

**Questions:**
- **Where do quota figures come from?** Robinhood records usage, not
  Lustre quotas. Quotas would need `lfs quota`, or reading quota
  settings from the Lustre servers, as a new collector input.
- **Thresholds and frequency:** for example 90% and 100%, at most once a
  day, and a "back under quota" message.
- **Email addresses:** from LDAP (the `mail` attribute).
- **Content and opt-out:** what the message says (usage, the largest and
  oldest files, a link to the user's own page), and whether users can
  opt out.

**Fit:** these are informational messages to users about their own
data, not system alerts, so they don't conflict with the rule that
Checkmk Pro is the only tool for fault detection and operational
alerting. Opt-in for the site, off by default, and holding up at large
user counts.

---

## 5. Opening support tickets from the UI

**Idea:** from the web UI, send an email to the site's support address
(for example `support@`) that opens a ticket in its ticket system. Uses
include a filesystem error, or unusual activity by a user that the
sysadmin team needs to investigate.

**Why:** the person who notices a problem in the triage or usage views
has all the context there. A button that sends that context (what was
seen, when, which job, user, directory or target, and a link back to
the same view) saves time and gives better tickets.

**Questions:**
- **Email or API:** email works with almost every ticket system and
  needs no integration. Per-system APIs (Jira, ServiceNow, RT and so on)
  could follow as optional plug-ins, the same way the job scheduler
  plug-ins work.
- **Who may send:** an ACL permission, recorded in the audit log.
- **Privacy:** what may be included about another user's activity.
- **The line with Checkmk:** a ticket that a person opens on purpose is a
  report, not fault detection, so it fits the rules. Automatic tickets
  raised when something looks wrong would be fault detection, and those
  belong to Checkmk.

**Fit:** opt-in and configured in `config.yaml`. No dependency on any
particular ticket system.

---

## 6. Testing on production-class hardware

**Idea:** run the scale harness on a real Lustre filesystem and a
server-class MariaDB replica:
- `lamplighter-scale gen` and `bench`, from 100 million to billions of
  entries
- `lamplighter-scale jobstats` at the site's real job and target counts
- a collector run against a replica of a production Robinhood database

**Why:** every scale figure so far was measured in a development
environment on a laptop, up to 10 million entries. The design targets 5
to 20 billion entries per filesystem, and the projections (index sizes,
build and collector times) need confirming, or correcting, on real
hardware.

**Questions:**
- Permission to run the software at a site, at scale.
- A replica to test against.
- Which figures to publish without identifying the site.

**Fit:** nothing to build. The harness exists (`webui/backend`,
`lamplighter-scale`) and writes JSON results (`--json`) for comparison.
Until these runs happen, the docs and release notes must say that scale
was measured only in a development environment.

---

## 7. Scheduled reports and custom graphs (moved into 1.0)

**Decided 2026-11-28:** 1.0 is to be feature-complete with Robinhood's
PHP GUI, so this item moves into 1.0 (see `doc/webui-design.md`,
Scheduled reports). The chosen scope:
- scheduled reports over any exportable table, with history
- custom graphs over that history, stacked by a column
- optional email delivery through a site SMTP relay
- a new `reports.manage` permission for data managers and admins

---

## 8. Web UI views for what only `lamplighter-report` shows

**Idea:** give the web UI views (and, where it makes sense, scheduled
report sources) for what the command-line `lamplighter-report` offers
and the web UI does not, as of 2026-12-01:
- **Deferred removals** (`--deferred-rm`): entries waiting to be removed
  from HSM, when they were removed, by whom, how large.
- **Maintenance window** (`--next-maintenance`, `--cancel-maintenance`):
  show the next planned maintenance, and let admins set or cancel it.
- **Size profiles** (`--size-profile`, `--by-size-ratio`): how many files
  of each size range per user, group or fileclass, and which owners have
  the most small (or large) files.
- **Largest directories by entry count** (`--top-dirs`) and **oldest
  empty directories** (`--oldest-empty-dirs`).
- **Lustre detail:** entries on a given OST or set of OSTs
  (`--dump-ost`), with whether each file really has data there, and
  stripe information (count, size, pool, OSTs) in entry details.
- **Policy run history:** when each policy last ran, its trigger, how
  long it took and its summary (and a run in progress).

**Why:** data managers and admins should not need a shell on the server
for these. Several are exactly what the cold-data and triage audiences
ask about (small-file owners, OST imbalance, pending HSM removals).

**Questions:**
- **Where each one lives:** new pages, or tabs on existing ones (usage,
  fileclasses and policies, the status page, entry details in browse).
- **Permissions:** who may see removed entries' paths and owners, and
  who may set a maintenance window (a write to Robinhood's `VARS`, the
  only write the web UI would make to Robinhood's database: or should it
  stay command-line only?).
- **Cost at scale:** size profiles come cheaply from `ACCT_STAT`; top
  directories by entry count and empty directories need `GROUP BY
  parent_id` over `NAMES`, which is expensive at billions of entries and
  probably belongs in the collector, not live queries.
- **Ties:** top directories with equal entry counts come back in no
  stable order in the C tool; the web UI should add a tie-breaker.

**Fit:** read-only views over data Robinhood already records, with the
same ACL and audit rules as the other pages. The maintenance window is
the exception to decide on. Related: the web UI's scheduler is named
`lamplighter-reports`, one letter from the command-line
`lamplighter-report`; renaming it (e.g. `lamplighter-webui-reports`)
could be done at the same time.
