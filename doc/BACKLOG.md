# Lamplighter backlog (after 1.0)

Ideas for after the 1.0 release. 1.0 is tagged when every web UI
feature and the scale testing are complete. Nothing here is scheduled
or designed yet. Each entry records the idea, why it matters, the
questions to settle first, and how it fits the project's standing rules
(`CLAUDE.md`, `doc/COMPATIBILITY.md`). The order is the order the ideas
were proposed, not a priority.

## Where things stand (updated 2026-12-18)

Start here to pick the work up again.

**Current release: 1.4.1 (2026-12-13)**: web UI tweaks. The Triage
page is now Activity (URL, API, permission and report sources), without
"Robinhood" in its panels, and the Solar theme is calmer.

**Planned for 1.4.2** (list opened 2026-12-18, no code written yet): a
read-only view of the policies defined in configuration files,
modeguard no longer adding setgid to files by default, a version label
linked to its release, and the one-version rule in the documentation
(item 14).
**Planned for 1.5.0:** modeguard in the Policy editor, one policy with
many rules, and its symlink fix (item 15).

1.4.0 (2026-12-10): Lamplighter is written in Rust.
The daemon, `lamplighter-diff`, `-undelete`, `-rebind` and `lhsmtool_cmd`
replaced the C programs, each compared side by side with C first; the C
sources left the tree (the references build from tags). **Next: the
test-node kit (6h)** on the test node's 1.4.0, with a C engine unpacked
from the 1.3.4 package as its reference (`rust/nodekit/README.md`); the
bugs it finds ship as 1.4.x. Lustre/HSM, backup and `lhsmtool_cmd` are
proven on the stand-in only (no HSM).

1.3.4 (2026-12-09): the Prometheus jobstats source counts exactly
(issue #2), and the Rust policy engine (stages 6a to 6g, test programs)
with the test-node kit merged.

1.3.3 (2026-12-08): configuration and list
manager fixes in the Rust tools, and the Solar theme (item 13). 1.3.2
(2026-12-07): the Rust tools find their configuration in
`/etc/lamplighter.d`, and an upgrade restarts the daemon. 1.3.1 (2026-12-07): fixes in `lux-report` and `lux-find` from
the Rust work, which now fixes C's bugs instead of
copying them (`doc/RUST-PLAN.md`). 1.3.0 (2026-12-07) renamed
`lamplighter-report` to `lux-report`, in `/usr/bin` (item 10). The C
bugs the Rust code copied are all fixed (stages 1 to 5b). Next on the
Rust side: the engine's Lustre changelogs (stage 5c).

**Releases:** 1.0.0 (2026-11-28), 1.1.0 (2026-12-02: the Blue theme, the
Rust `lux-find`, `lux-du` and `lamplighter-report`), 1.2.0 (2026-12-06): the Policy Editor (item 3), the roles that say who can delete
data (`doc/ROLES.md`), and the engine fixes from the first real-Lustre
runs (prepared as 1.1.1, never released). Each release has both source
RPMs, the Checkmk MKP and `SHA256SUMS` on GitHub.

**The rule from here (the maintainer's, 2026-12-06):** bugs found in 1.2
ship as **1.2.x point releases**; new features wait for the next minor
release.

**Next, in order:**
1. **The Rust stages (resumed 2026-12-07, `doc/RUST-PLAN.md`).**
   Stage 5 (the scan, the changelog readers and the daemon mode) is
   done and proven on the test node's Lustre; test programs only, the C
   daemon still runs. Stage 6, the policy runs (design and decisions:
   `doc/RUST-POLICY-RUNS.md`), is under way on `rust/6-policies`: 6a,
   the run configuration, 6b, the triggers (`--check-thresholds`), and
   6c, the dry-run selection, and 6d, the actions that change no data,
   are done (2026-12-08; 6b fixed a C bug that ran a policy's actions
   under `--check-thresholds --target`, 6c one that stopped OST runs
   early, 6d one that kept checksums from detecting corruption without
   xattrs); 6e, the actions that copy, and 6f, the actions that delete
   (with the identity check before a removal, and a fix for the names
   C's POSIX runs left in the database), and 6g, the daemon (2026-12-09),
   are done too, and merged for 1.3.4 (test programs); 6i and stage 7,
   the Rust daemon and every other C program in place of C's, released
   as 1.4.0. Next: 6h, the test-node kit, run on the test node's 1.4.0
   (the maintainer's decision, 2026-12-09); its findings ship as 1.4.x.
2. **The maintainer's real-node test of the Policy Editor**
   (`doc/policy-editor.md`, Part 2, Phases A to G): paused 2026-12-07 for
   the Rust work. Phase D step 6 is archive on Lustre HSM, Phase F the
   roles against the site's real LDAP groups. Findings are fixed and
   shipped as 1.2.x.
3. **Web UI candidates** (none started): item 8 (views for what only
   `lux-report` shows; recommended first), item 12 (the
   self-service deletion design, as a document), item 9 (users and groups
   from NSS versus LDAP, better after the real-site test).
4. **The Solar theme (item 13)** shipped in 1.3.3.

**Decided 2026-12-06 (firm, the maintainer's):**
- Every user may always delete their own files (POSIX); Lamplighter
  never takes that away. Self-service from the web UI is done as the
  user, never as root (item 12).
- Deleting files owned by others takes two people: a data manager
  identifies, management confirms (`management-approver`). Admins do not
  confirm unless a site maps them to an approver role. Peer approval is a
  site opt-in, judged per day.
- Policy editing is not tied to a login method (OIDC or LDAP is the
  site's choice).

**Loose ends:**
- Not tested yet: the Policy Editor on a real filesystem, archive on
  Lustre HSM, the Checkmk plug-in on a live site, production scale
  (item 6), x86-64 rebuilds of the 1.2.0 source RPMs (built on ARM).
- Deferred: approvals that a process outside the web UI can verify
  (signed); the daemon does not reload policies on SIGHUP.

**Earlier release plans (done):** 1.1 was the Blue theme (item 1) and
the first Rust work (item 2); the policy editor, quota emails (item 4)
and support tickets (item 5) were kept out of it.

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

## 3. Policy editor (released in 1.2.0, 2026-12-06)

**Idea:** create, edit and delete policies from the web UI, without
hand-editing configuration files.

**Why:** editing policy files by hand on a server is error-prone, and
mistakes in purge policies are costly. A form with validation, previews
and an audit trail is safer.

**Built** (design and test plan: `doc/policy-editor.md`, rewritten
2026-12-05; branches `policyeditor/0-foundation`, `1-impact`, `2-purge`,
all merged):
- Policies stored in `lamplighter_webui` and rendered to their own files
  in `/var/lib/lamplighter/policies.d/`, pulled in by one `%include` of
  `index.conf`; hand-written configuration is never touched.
- A type catalog, then a form limited to that type, with a plain-English
  summary, the exact generated text, and an impact preview (a range from
  the collector's histogram, or a bounded sample; never a full scan).
- Two-tier validation: one shared schema, then the engine's own parser.
- Types: report, purge, rmdir (empty directories), checksum and archive (Lustre HSM). Purge and rmdir need a second person's approval; checksum and archive change Robinhood's schema, gated by a maintenance step.
- Reconcile, identity guard, adoption, history and quarantine; off by
  default and report-only until writes are enabled.

**Changed from the first design (2026-12-02):** the web UI writes the
files itself (no root helper on the daemon host), permissions are
`policy.*` with roles `policy-editor`, `approver` and
`management-approver`, plus a read-only `manager` role (2026-12-06: data
managers identify what to delete, management confirms; admins do not
approve), and the preview shows
counts from the collector's histogram instead of example files.

**Also built after the rewrite (2026-12-06):** `policyeditor/3-rmdir`,
`4-checksum`, `5-archive` and `6-approval-roles`, all merged and released
in 1.2.0.

**Still open:**
- The first test on a real filesystem (`doc/policy-editor.md`, Part 2).
- Archive's end-to-end test on a node with Lustre HSM (Part 2, Phase D). HSM release and hsm_remove (which free data) are not offered.
- Dropped 2026-12-06: tying policy editing and approval to an OIDC sign-in.
  A site may lack OIDC, and an LDAP sign-in may be needed to bootstrap it;
  the choice of login method is the site's (`doc/webui-design.md`, 4.1).
- Done 2026-12-06: a site-wide ceiling on run limits
  (`policy_editor.approval.max_count`, `max_volume`).
- Deferred: approvals a separate process could verify (a signed token
  bound to the content), so that a compromised web UI could not forge one.
- The daemon does not reload policies on SIGHUP; restarting it after a
  change is manual.

**Fit:** Robinhood configuration files keep working unchanged when
copied to `/etc/lamplighter.d/`; the editor is an optional addition,
and the configuration syntax and Robinhood's database never change.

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

**Why:** the person who notices a problem in the Activity or usage views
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
for these. Several are exactly what the cold-data and Activity audiences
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

---

## 9. Reconcile the engine's and the web UI's views of users and groups

**Idea:** the two halves of Lamplighter resolve UIDs and GIDs from
different authorities. The engine (the C daemon, the scanner and policy
matching, and the Rust `lux-find`/`lux-du`/`lamplighter-report`) resolves
names through the host's NSS — in practice SSSD's cache on the Lamplighter
host — via `getpwuid_r`/`getgrgid_r`/`getpwnam_r`/`getgrnam_r`
(`src/common/uidgidcache.c`, `rust/crates/lamplighter-common/src/names.rs`),
exactly as Robinhood's C code does. The web UI talks to LDAP directly over
TLS (`webui/backend/src/lamplighter_webui/ldapdir.py`) and treats that as
authoritative for identities, group memberships, `uidNumber`/`gidNumber`,
and the names shown for the numeric owners in Robinhood's tables. A stale
SSSD cache or a client error on the engine host can therefore make the
names stored in the database (and matched by policies) disagree with what
the web UI shows for the same numeric id, and nothing reconciles the two.

**Why:** the web UI's directory view is fresher, but the engine's is what
policies act on. Once the Rust conversion (`doc/RUST-PLAN.md`) is complete
— and only then — it may be worth exploring ways to close that gap: for
example, having the engine resolve through the directory, detecting and
reporting disagreements (a collector pass comparing NSS-resolved names with
LDAP for the ids in `ACCT_STAT`), or documenting `uid_gid_as_numbers = yes`
as the supported way to keep policy matching independent of name resolution.

**Questions:**
- What should the engine's authoritative source be at that point, and what
  does that do to `doc/COMPATIBILITY.md`'s promise of unchanged behavior?
- Which component would do any reconciliation: the engine itself, the
  collector (read-only, its own schema), or an external check?
- How are disagreements surfaced without alerting (Checkmk remains the only
  alerting tool)?
- What does this mean for the Rust tools' side-by-side identity with the C
  reference built from `v1.0.0`?

**Fit:** gated on `doc/RUST-PLAN.md` being complete. Until then the rules
stand: the engine and the Rust tools keep Robinhood's NSS-based behavior
exactly, and the web UI stays read-only against Robinhood's schema. Any
change that alters what the engine stores or what a policy matches is a
deliberate break with Robinhood behavior and needs the same treatment as a
schema or compatibility change.

---

## 10. Name the read-only tools alike: `lux-report`

**Done for 1.3.0 (decided 2026-12-07, the maintainer):** `lux-report` is
installed in `/usr/bin` with the other `lux-` tools (man section 1), so
the `lux-` tools are again exactly the ones in `/usr/bin`. A user can run
it only if they can read the configuration and its database password, as
with `lux-find` and `lux-du`. The old name stays: `/usr/sbin/lamplighter-report`
(and its man page) as a link in the main package, `rbh-report` in
`lamplighter-compat`, both pointing at `lux-report`; when the main
package drops its alias is still open. `renamed_cmds[]` still maps a
`cmd("rbh-report ...")` action to `lamplighter-report`: the translation
keeps the program's directory, and `/usr/sbin/lux-report` does not exist.
It changes when the alias goes. The web UI's `lamplighter-reports`
scheduler keeps its name (item 8).

**Idea:** rename `lamplighter-report` to `lux-report`, and change the
naming rule so that it follows what a tool does rather than where it is
installed (decided 2026-12-02):
- **`lux-`:** the read-only query tools: `lux-find`, `lux-du` and
  `lux-report`.
- **`lamplighter`:** everything that runs or changes things: the daemon,
  `lamplighter-diff`, `-undelete`, `-rebind`, `-config`, the helpers,
  services, packages, users, paths and environment variables.

**Why:** the three read-only tools are one family (all three are now
Rust, built and tested together), and people expect a family to share a
prefix. Under today's bin/sbin rule `lamplighter-report` is named
correctly, because it is installed in `/usr/sbin`, but it reads as the
odd one out next to `lux-find` and `lux-du`.

**Questions:**
- **Where it is installed:** `lux-report` can stay in `/usr/sbin` (man
  section 8) as an admin tool, or move to `/usr/bin` for any user. Moving
  it means deciding what a non-admin may see, as `lux-find` and `lux-du`
  already do.
- **How long the old name lives:** `lamplighter-report` shipped in 1.0,
  so `doc/COMPATIBILITY.md` requires it to keep working: an alias in the
  main package for at least one release, then only in
  `lamplighter-compat`?
- **The web UI scheduler `lamplighter-reports`:** item 8 suggests
  renaming it too, since it is one letter from the command-line tool.

**Fit:** a naming change only; no change to behavior, the database
schema or the configuration syntax. To update together: the rule in
`CLAUDE.md` and `doc/COMPATIBILITY.md`, `webui/devenv/tools/check_names.py`,
`rust/Makefile.am`, the man page, `lamplighter.spec.in`, the
`lamplighter-compat` links and every doc or script that names
`lamplighter-report`. Until then, the current bin/sbin rule stands.

---

## 11. Binary packages for four platforms

**Idea:** ship binary packages with each release, for exactly these
platforms (decided 2026-12-02), nothing more and nothing less:
- Enterprise Linux 9.x (RHEL, Rocky, Alma)
- Enterprise Linux 10.x
- the latest Debian stable (Debian 13 as of 2026-12)
- the latest Ubuntu LTS (Ubuntu 26.04 as of 2026-12)

Each on x86-64 and ARM. "Latest" moves with upstream: when a new Debian
or Ubuntu LTS ships, it replaces the previous one.

**Why:** sites should be able to install Lamplighter without setting up
a build host. Today the releases carry only source RPMs (and, from 1.1,
the Checkmk MKP).

**Questions:**
- **Debian and Ubuntu packaging:** none exists yet. The engine, the
  Rust tools, the web UI (venv in `/opt/lamplighter-webui`, systemd
  units, sysusers) and `lamplighter-compat` all need `.deb` equivalents,
  with the same names and paths (`doc/COMPATIBILITY.md`).
- **EL10:** check the build dependencies (MariaDB client, jemalloc,
  `rust-toolset`, Node.js for the web UI build) and run the test suite
  there.
- **Build hosts:** native x86-64 and ARM builders (for example CI
  runners of both architectures), never x86-64 emulation. The source
  packages stay the contract; binaries are built from them.
- **Lustre builds:** Lustre client packages exist for some of these
  platforms only, and are tied to the Lustre version: which Lustre
  binaries to publish, if any, or whether Lustre sites keep rebuilding
  from source.
- **Signing and a package repository:** signed packages, and whether to
  publish dnf/apt repositories or only release attachments.

**Fit:** packaging only; no change to behavior, names or paths.

## 12. Self-service deletion: users delete their own files

Decided 2026-12-06 (the user's principle, firm): users may always delete
their own files, as POSIX lets them, with no approval. Done **as the user**
(a helper takes the user's uid and groups before each unlink, so the kernel
decides exactly as for `rm`), never as root: owning a file is not the POSIX
right to delete it (that is write permission on its directory, and the
sticky bit). Design questions are in `doc/policy-editor.md`, "Self-service
deletion". Not before 1.0.

---

## 13. Solar theme (built 2026-12-08, released in 1.3.3)

A fourth theme, the maintainer's idea: a sunflower.
- Faint warm yellow surfaces; the sidebar is petal yellow, inked in the
  brown of the flower's central disc, with the lamp in disc brown.
- Buttons and selections are disc brown; links are soft purple, so they
  never read as body text.
- Charts lead with orange, soft purple and faded red, with teal and blue
  between the warm hues; age bands run from honey to disc brown.
- Warnings are burnt orange, apart from the browns.
- Choose it in the user menu (Dark · Light · Blue · Solar).

Contrast: text 14.1:1, links 7.9:1, sidebar text 7.0:1 at its deepest
point. The categorical palette passes the lightness, chroma, adjacent CVD
(>= 9.0) and normal-vision (>= 18.7) checks against the panel, and every
slot is at least 3:1. Released in 1.3.3 (the maintainer's decision,
2026-12-08), not held for 1.4.0.

## 14. The 1.4.2 list

Opened 2026-12-18. 14a, 14b and 14c are written; the release is not made yet.

### 14a. Show every policy, read-only (feature)

**Why:** full disclosure to the people who oversee the filesystem: every
policy in its configuration, not only the editor's. Today the Policy
editor page lists only the policies made in it. Fileclasses & policies shows entry counts for a
hand-written policy that has a status column (modeguard, for example),
but not its rules, triggers or action; a hand-written policy without one
(a plain purge) appears nowhere.

**Decided (the maintainer's, 2026-12-18):** start with a read-only view
of the policies that exist in configuration files, outside the web UI.

**Who sees it (the maintainer's, 2026-12-18):** the access control model
does not change. The view needs the existing `policy.view` permission, so
`manager` is the role for seeing every policy read-only, and `user` and
`viewer` see none of them, not even a summary. The other roles that hold
`policy.view` (`data-manager`, `policy-editor`, the approvers, `admin`)
see it too. Policies made in the editor are still edited with
`policy.edit` (the `policy-editor` role, for example); those in
configuration files are read-only for everyone.

**Not chosen:** requiring every policy to be created in the web UI. It
would break existing configurations (`doc/COMPATIBILITY.md`), make the
engine depend on the web UI, and shut out sites that keep their
configuration in Git or Ansible; root could still edit the files.

**Done (2026-12-19):**
- `lamplighter --list-policies` (`listing.rs`) loads the configuration as
  `--test-syntax` does and prints its policies as JSON, each block with its
  file and line. It reads only the policies' blocks, their status
  managers' `<module>_config` and the fileclasses: never the database
  settings.
- The web UI runs it on the syntax checker's scratch copy, with the
  editor's own policies left out, and writes the plain-language summaries
  (`policyeditor/listing.py`, `GET /api/v1/policy-editor/configured`).
- The Policy editor page shows them under "Defined in configuration
  files", read-only, as not approved there, and says that the daemon may
  have loaded an earlier version.
- Command lines and action parameters are shown to everyone with
  `policy.view`.
- **Limits:** it needs the Policy editor enabled, and a configuration the
  web UI's service account can read (it says which file it cannot).

### 14b. Modeguard adds setgid to files by default (bug, from Robinhood)

`set_mask` defaults to `2000` (setgid) when `modeguard_config` does not
give it (`DEFAULT_SET_MASK` in Robinhood's `modeguard.c`, copied in the
Rust engine). The default was meant for directories, but applies to
whatever the policy's scope covers. With only `clear_mask = "0002"`, on
files:
- 0666 becomes 2664, not 0664, and a 0777 executable becomes 2775: it
  then runs with its group's privileges;
- every file without setgid has the status `invalid`, so a rule on
  `modeguard.status != ok` selects nearly all of them.

**Workaround, for Robinhood v3 too:** always write both masks, with
`set_mask = "0000"` for files. "Fixing invalid mode" lines in the log
give each entry's old and new mode. Do not remove setgid from every file
to repair the damage: some have it legitimately.

**Decided fix (the maintainer's, 2026-12-18):** the implicit setgid
applies to directories only; an explicit `set_mask` works as before
(`"2000"` gives the old behaviour). Lamplighter goes its own way where
Robinhood's behaviour is wrong; `doc/COMPATIBILITY.md` still holds. The status and the action must
follow the same rule (`status.rs`, `actions.rs`, `smcfg.rs`). It departs
from C, so list it in `doc/RUST-PLAN.md` ("C bugs fixed") and the release
notes, with tests for files, directories and an explicit mask. Say in the
modeguard template that both masks should be written.

### 14c. A version label linked to its release (feature)

**Why:** the web UI does not show which version is running, and the name
at the top left is not a link. A co-worker of the maintainer suggested
linking the name to the release on GitHub.

**Decided (the maintainer's, 2026-12-18):**
- A small version label ("v1.4.1") links to that version's release page,
  `https://github.com/jonathanmills/lamplighter/releases/tag/v<version>`,
  in a new tab.
- The name and logo link to the Overview page, as people expect of a
  logo.

**Details:**
- The label goes next to the name or at the bottom of the sidebar (to
  choose when building; check phone width and all four themes).
- It shows the web UI's version (`__version__`). The engine is a separate
  package and can differ; showing its version too is a later idea.
- A development build, which has no release page, shows plain text.
- Only after login: the login page does not show the version.
- The user's browser opens the link; the server never contacts GitHub, so
  it works on servers without internet access.

### 14d. One version for everything (documentation)

**Decided (the maintainer's, 2026-12-18):** the engine and the web UI are
built from the same release and upgraded together. Mismatched versions
are not supported or tested, and nothing is built to allow for them.

- Done 2026-12-18: said in `README.md` and `webui/packaging/README.md`;
  the README's repository layout lists `rust/`, not `src/`.
- To do: say it in the upgrade instructions of the 1.4.2 release notes.

### Later, not in 1.4.2 unless decided

- **Modeguard in the Policy editor:** planned for 1.5.0 (item 15).
- **A strict setting** (an idea, off by default): refuse destructive
  policies defined outside the editor, for sites that want every one
  approved.

## 15. Modeguard in the Policy editor (planned for 1.5.0)

Asked for by the maintainer, 2026-12-18. Nothing is built yet.

**Why:** sites want to keep modes in order in many places at once. For
example: every `~/.ssh` directory 0700, ssh private keys 0600, home
directories held to a mode the site chooses, and no world-writable files.

**Decided (the maintainer's, 2026-12-18):**
- One modeguard policy per filesystem, with many rules, shown as such in
  the web UI.
- The symlink fix (below) ships in 1.5.0, with this.

**Proposed design:**
- **Each rule has its own mode.** Today all modeguard policies share the
  masks of one `modeguard_config` block, and each policy adds its own
  status column. One policy with many rules needs one column and one
  maintenance step (`--alter-db`), and adding a rule needs neither. Rules
  already take `action_params`, which could carry the mode. The engine
  work: the status, not only the action, must use the mode of the rule
  that matches the entry.
- **Rules are ordered, and the first match decides.** The page lets
  people reorder them, and warns when an earlier rule hides a later one.
- **"At most" or "exactly".** "At most 0711" only removes permissions, so
  a user who chose 0700 keeps it, and a 0400 key is left alone. It is the
  default. "Exactly" can open up what a user closed, so it needs an extra
  confirmation.
- **The site chooses the modes.** The editor suggests none for home
  directories, says in words what a mode means (0711: others can pass
  through but not list), and never offers setuid.
- **Entries out of line, per rule:** counted by the collector, never on a
  request.
- **Approval:** suggested, a second person, although it deletes nothing:
  a wrong mode can lock users out or expose data.

**Compatibility:** "only one" is the editor's rule, not the engine's:
hand-written configurations with several modeguard policies keep working,
and a rule without its own mode uses `modeguard_config`. If a
hand-written modeguard exists, the editor shows it read-only (item 14a)
and does not create a second; its rules can be imported, and the admin
removes the hand-written one.

**The symlink fix (from Robinhood; found by reading the code, not
tested):** `modeguard.enforce_mode` calls `chmod(2)` as root on the
entry's path, and `chmod` follows symbolic links. A user who replaces the
entry, or a directory above it, with a link between the scan and the
policy run could have root change the mode of another file. First check
whether an earlier step of the policy run already catches some of this.
The fix: open the entry without following links, check that it is the
entry in the database (as the delete actions do), change the mode of what
was opened, and skip and log anything else. List it in
`doc/RUST-PLAN.md` ("C bugs fixed"), with tests that swap the entry and a
parent directory. Rules on home directories must not ship without it.

**Limits to state in the UI:**
- Lamplighter sees metadata only: private keys are found by name
  (`id_*`, not `*.pub`), so a key with another name is missed, unless a
  rule covers everything in `.ssh` but known public files.
- It corrects, it does not prevent: soon after the change with
  changelogs, otherwise after the next scan.
