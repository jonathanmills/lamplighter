# Policy Editor: design and first real-world test

Status: built on `master` (2026-12-05): the foundation, the impact preview,
and the report, purge and rmdir types, with two-person approval for the two
that delete. Not yet released, and
not yet tested on a real filesystem (Part 2). Tested in the development
environment, where an approved purge run by the real daemon deleted exactly
the files the impact preview predicted.

This document has two parts:
- Part 1, the design: what the Policy Editor does and how it is built.
- Part 2, the first real-world test checklist: what to run on a test node once
  the code is committed, because the code will be written before it can be
  tested on a real system.

Related documents: `lamplighter-test-plan.md` (the core test plan, whose
conventions Part 2 follows).

"Syntax checker and parser" in Part 1 records what the spike found in the
dev environment; Phase A of Part 2 confirms it on a real node.

---

# Part 1: Design

## Goal
A web UI feature that lets an authorized admin create, update, and delete
Lamplighter policies without hand-editing config files. Policies are persisted
as config files in a directory pulled in by %include. The editor never touches
hand-written config.

## Scope and boundaries
- All editor code lives in `webui/`. It does NOT modify the Lamplighter core
  (the Robinhood-derived code).
- The core ingests policies ONLY from static config files. It never reads
  policies from a database. This is a firm decision.
- The core reads config only from `/etc/lamplighter.d/` (never
  `/etc/robinhood.d/`); the UI-managed directory is reached via %include.
- The editor's contract with the core is config syntax: the editor generates
  config text, and the core's own tools validate it.
- Non-goal: no built-in "review with AI" feature. Operators may copy the raw
  config and review it however they see fit; the editor provides a Copy button
  and nothing more.
- Non-goal: SELinux in enforcing mode. v1 is designed and tested for HPC nodes
  where SELinux is disabled or permissive, which is the norm for this
  environment. A site that enforces it must label `/var/lib/lamplighter`
  itself.

## Branch plan
- Branch prefix: `policyeditor/<n>-<name>`, parallel to `rust/<n>-<name>`.
- `policyeditor/0-foundation` (merged): everything not specific to one
  policy type: schema mechanism, config generator, validator interface, state
  table and reconcile, atomic write path, group-based authorization, audit
  log, the pages and the packaging. The `report` type proves it.
- `policyeditor/1-impact` (merged): the impact preview (see "Impact preview").
- `policyeditor/2-purge` (merged): the purge type and the two-person rule.
- `policyeditor/3-rmdir` (merged): removing empty directories.
- `policyeditor/4-checksum` (merged): checksums, and types that change the
  schema.
- `policyeditor/5-archive`: Lustre HSM archive. Checked against the Lustre
  build of the reference engine's parser; not run end to end (the dev
  environment has no Lustre HSM): Part 2, Phase D.
- Any further type gets its own branch, mostly
  adding schema entries and small UI details.
- Editor and Rust conversion should be able to proceed in parallel with few
  merge conflicts. Likely friction points: shared build files (Makefile.am,
  configure.ac, spec file, webui dependency manifests), CLAUDE.md, ChangeLog.
  Rebase often.
- Guard against config-format drift with golden-file tests: sample generated
  configs that the real core parser must accept in CI.

## Testing without the live system
The code will be committed before it can be tested for real. Layers:
1. Generator tests: structured policy in, golden config text out; determinism;
   English summary per case. No core binary needed.
2. Real-parser tests in CI: build the core (or just the syntax-check mode),
   run every golden config through it, plus bad configs that must be rejected.
   Mark these so they skip when the core binary is absent. Record the spike's
   exit codes and error text as fixtures.
3. Safety tests: hostile input (quotes, newlines, comment markers, `../`,
   oversized values, unknown fields) is rejected or emitted safely. Property
   test: any document that passes the schema produces output the real parser
   accepts.
4. Reconcile tests: temp directory, test database, stubbed validator; one case
   per rule in "State and reconciliation", including the identity guard.
5. Behavior test (done in the development environment, which has MariaDB and a
   scanned tmpfs tree in POSIX mode): a report policy written by the editor was
   run by the real daemon and acted on exactly the files a SQL count predicted;
   a purge approved by a second person deleted exactly the files the impact
   preview predicted, and nothing else.
6. Safeguard until the first live test: the write path and the startup
   reconcile are behind `policy_editor.write_enabled`, off by default, with
   reconcile in REPORT-ONLY mode ("would regenerate X, would quarantine Y").
Then run Part 2 of this document on the test node.

## Flow

1. SELECT POLICY TYPE (unqualified context)
   - Show a catalog of supported policy types (purge, archive, rmdir,
     checksum, ...), each with a one-line description.
   - Destructive types (purge, rmdir) are visually distinct (color/icon).
   - The user picks exactly one type.

2. CONFIGURE POLICY (qualified context)
   - The UI switches modes. Title and breadcrumb now name the chosen policy
     (e.g. Policies > Purge > Rule 2).
   - Show ONLY the parameters, triggers, and rule options valid for that type.
   - Layers: fileclass (what files), rule condition (when a rule applies),
     trigger (when the policy runs), run parameters (how aggressively).
   - Show the most common options first; put the rest under "Advanced".
   - Condition builder: row-based (attribute, operator, value) with AND/OR
     groups, not free text.
   - Show a live preview of impact from the metadata tables
     (matching file count and total size). Cross-check against the core's
     `--status-info` count during live testing.

   Result panes (below or beside the form):
   - Top pane, shown by default: a plain-language English summary of what the
     policy does (e.g. "Purge files in scratch not accessed for 30 days when
     the filesystem is over 90% full"). Generated deterministically from the
     same structured data using templates, never by an LLM, so it cannot
     contradict the config.
   - A disclosure triangle (labeled "Show raw config", with aria-expanded,
     keyboard accessible) expands a second pane: the "Raw" preview of the
     config exactly as it will be written to disk. Both panes stay visible
     when expanded.
   - The raw preview MUST be produced by the same function that produces the
     file on disk (byte-for-byte identical), so preview and file cannot drift.
   - Raw pane has line numbers, a Copy button, and a validation badge
     ("Valid" / "N errors"). If the syntax checker reports line numbers,
     highlight the offending line.

3. VALIDATE (two tiers)
   - Tier 1, realtime: check each field against a single shared schema
     (allowed types, attributes, operators per attribute type, ranges,
     duration formats). The same schema generates the form, so form and
     validator cannot drift apart.
   - Tier 2, authoritative: generate config text from the structured input,
     then validate it with the real core parser, in the context of the full
     include set (temporary copy of the include directory with the candidate
     swapped in). Only Tier 2 may authorize a write.
   - v1 implementation of Tier 2: shell out to the core's syntax-check mode,
     `lamplighter -f <conf> --test-syntax` (it parses and exits; see the core
     test plan, Phase 2, and "Syntax checker and parser" below). Wrap it behind a small interface,
     `validate(candidate_config) -> ok | list of errors`, so it can later be
     swapped for a faster stdin/library entry point from the Rust work.
   - Calling the checker: argument list (never a shell string), unprivileged,
     with a timeout and a scratch directory; the only variable argument is the
     path of a temp file the editor created itself.
   - Map checker errors to fields where possible (line number -> the
     structured field that generated that line); otherwise show the error at
     the policy level.
   - First task of the foundation branch: a spike running the syntax checker on
     good and bad configs, recording exit codes and error text.
   - Reject anything that fails either tier; show the error next to the
     offending field.

4. WRITE (only after Tier 2 passes)
   - Order: validate, write the database (in a transaction), render the file,
     atomic rename. If the file step fails, the database still holds the truth
     and the next reconcile repairs the disk.
   - Filename comes from a validated slug [a-z0-9_-]+, never raw user text.
   - Write to a temp file in the target directory, fsync, then atomic rename.
   - Before overwrite or delete, keep a backup (move to a disabled/history dir).
   - Make the running daemon pick up the change: SIGHUP does not reload
     policies, so the editor reports "restart required" (see "Syntax checker
     and parser" below).

## State and reconciliation
Classical Robinhood keeps state only in static config files. Lamplighter's
webui adds a state store, WITHOUT changing how the core works.

- The webui's policy table is the source of truth for the webui's policy
  definitions ("desired state"). Config files in the UI-managed directory are
  rendered output.
- The core still reads only the files. The core never reads this table.
- DECISION (2026-12-05, revised the same day): the state lives in the web
  UI's own schema, `lamplighter_webui` (the `store` database in the web UI's
  `config.yaml`), next to the collector's tables and the audit log. It does
  NOT go in Robinhood's database: the web UI only reads that one (the
  `database` connection, ideally a replica), and Robinhood's schema is never
  changed. The tables are added by a numbered migration like every other
  `lamplighter_webui` table, so they are created, upgraded and backed up the
  same way. Restoring or recreating Robinhood's database (a rebuildable
  mirror) therefore cannot roll back policy edits, and the core's schema
  tools never see these tables.
- Identity guard against restored copies (still REQUIRED): each row records
  the filesystem name and the Robinhood database name it was written under.
  On startup, if the configured values do not match what the rows recorded
  (for example a production `lamplighter_webui` dump restored on a test node),
  the editor stays in report-only mode, writes no files, and requires an
  explicit operator confirmation to proceed. This prevents a test copy from
  regenerating production policy files.

Schema (deliberately simple, no complex relational design), table
`policies` in `lamplighter_webui`:
- `id`: primary key, the validated slug.
- `created_at`, `modified_at`, `modified_by`.
- `fs_name`, `db_name`: the identity recorded for the guard above.
- `doc`: the whole policy as a JSON document (`LONGTEXT` with a `JSON_VALID`
  check). The document includes `schema_version` so the generator can
  migrate old documents, and the policy type.
- `revision`: integer, incremented on each change, for optimistic concurrency
  (detect two admins editing the same policy).
- `enabled` flag.
- `policy_history`: append-only, one row per change (revision, who, when,
  the document and the rendered text before and after). The general
  `audit_log` also records each change.

Rendering must be deterministic: the same document always produces
byte-identical file text, so reconcile can compare rendered text (or hashes)
to what is on disk.

Reconcile on webui startup:
1. Take an advisory lock (e.g. GET_LOCK) so multiple webui instances do not
   race.
2. Identity guard: compare each row's recorded `fs_name`/`db_name` with the
   configured values. On any mismatch, switch to report-only mode and stop
   here until an operator confirms.
3. For each policy in the table, render it and run Tier 2 validation.
4. File missing: regenerate it (this covers `rm -f` of the policy files while
   the daemons are down).
5. File differs from the rendered text: the database wins. First move the
   diverged file aside to the history directory and log loudly, then rewrite.
6. File on disk with no row: quarantine it (move aside, alert); do not delete
   it.
7. A stored policy that fails validation (e.g. after a core upgrade changes
   syntax): do NOT write it, flag it prominently in the UI, and keep starting
   up. A missing purge policy is safe (it simply does not run); a wrongly
   regenerated one is not.
8. Editor-written files with no row (the first run, or rows lost to a restore
   of `lamplighter_webui`) are never quarantined automatically: nothing in the
   directory changes, saves included, until an operator adopts them into the
   table (or moves them away).
9. `index.conf` always exists: the package creates it empty, and the web UI
   recreates it if missing, in every mode (writes off included). The core does
   not start when an included file is missing, and an empty index loads no
   policy.
10. Replacing a file never leaves a gap: the old file is copied to history, then
   the new one is renamed over it. A file with a wanted name that cannot be
   read (a symlink, non-UTF-8 bytes, too large) is quarantined and rewritten.
11. A checker run that cannot complete (timeout, busy) blames no policy: the
   reconcile stops with "checker unavailable" and changes nothing.
12. History retention: a copy in the history directory is deleted once it is
   older than `policy_editor.history_keep_days` (default 90) and is not among
   the newest `history_keep_min` (default 5) copies of the same file. Ages
   come from the UTC stamp in the copy's name; names the editor did not write
   are never touched, and the quarantine directory is never pruned (a person
   should look at it). Report mode lists what would be deleted. The table's
   `policy_history` keeps the same text.

Other triggers: a periodic or on-demand drift check (to catch `rm -f` while the
webui is running). If the daemon is running when files are regenerated, it
also needs a reload.

Until the first live test, reconcile runs in report-only mode by default.

## Impact preview (branch `policyeditor/1-impact`)
What a policy would select (files and bytes), shown while it is edited. At
5 to 20 billion entries no request may scan `ENTRIES`, so the preview never
runs the rule against the database. It has two tiers.

**Tier 1, instant: a histogram kept by the collector.** The collector's
nightly pass adds one more parallel `GROUP BY` over `ENTRIES`, the same
pattern as its age histogram. It counts entries and bytes per cell of:
- the entry's fileclass list, exactly as stored (`+a+b+`, first 255 bytes),
- the entry type,
- a size band, with edges at 0, 1 KB, 4 KB, 32 KB, 64 KB, 1 MB, 16 MB,
  100 MB, 128 MB, 512 MB, 1 GB, 4 GB, 10 GB, 16 GB, 100 GB and 1 TB,
- an age band for last access, and another for last modification, with edges
  at 0, 1, 7, 14, 30, 60 and 90 days, 182 days, and 1, 2, 3 and 5 years.

Each edge is a band of its own (values exactly equal to it), and so is each
interval between edges, so `>` and `>=` are both exact at an edge; a missing
value has its own band (the core cannot match it, so it counts as unknown).
Only non-empty cells are stored, and only the newest run's (table
`impact_hist`). The cell count depends on the number of distinct fileclass
lists and on how files spread over the bands, not on the number of entries.
Its theoretical bound (lists × 7 types × 34 × 26 × 26 bands) is far above
what files occupy; the real count is to be recorded on a real site (Part 2,
Phase C). The preview evaluates every cell in Python, about a microsecond
each.

The preview evaluates the policy on every cell with three-valued logic. Each
condition is *true* for the whole cell, *false* for the whole cell, or
*unknown* (the cell straddles the threshold, or the attribute is not in the
histogram: owner, group, path, tree, name, depth, links, creation time,
metadata change, Lustre attributes). As in the engine (`policy_case()`),
an entry is handled by the first rule that targets one of its fileclasses,
otherwise by the `default` rule, and only entries in the policy type's
scope count. The result is a range: *at least* the cells where the policy is
true, *at most* those where it is true or unknown. When every condition
falls on band edges and uses histogram attributes, the two are equal and the
count is exact (as of the collector run). The preview names the conditions
it could not evaluate. Ages are as of the collector run, not of the moment
of editing. Fileclasses are as last stored by the engine.

**Tier 2, on request: a sampled count.** "Count by sampling" evaluates the
whole policy, owner, group, path and name included, on a sample of
`ENTRIES`: the table is split into strata of about equal size with the
collector's key-range method (`parallel.split`, InnoDB estimates only), and
from a random key in each stratum a short run of consecutive rows is read
by primary key. The start of each run is chosen at random by rank (halving
the key range, picking a half in proportion to InnoDB's row estimates), not
by key, because text ids leave gaps. Paths are resolved by walking `NAMES`
upward in batched, indexed lookups (no stored function). The row budget is
fixed (`policy_editor.sample_rows`, default 20,000 rows, 100 strata, each
statement capped at 2 s), so the cost does not grow with the filesystem.
Strata are weighted by InnoDB's estimate of their size and the result is
scaled to the entry count of the newest collector run. The margin comes
from differences between neighbouring strata (collapsed strata), because
each stratum is one cluster of correlated rows. A table smaller than the
budget is read whole, and the count is exact. One sample runs at a time per
web UI process.

Measured (dev environment, synthetic 10 million entries, 4 workers): the
collector's impact pass took 4.8 s (age histogram 6.1 s, fileclass counts
3.5 s, whole collector 88 s); a tier 1 estimate took under 1 ms (65 cells:
the synthetic data has few fileclass lists) and was exact against SQL
(636,180 files); a sample took 0.5 to 0.9 s, or 2 to 5 s with path or name
conditions. Over 10 seeds, sampling an owner pattern holding 0.5 % of the
files gave a mean within 1.2 % of the truth, but its margin covered the truth
9 times in 10, not 19 in 20: rare owners clustered in id order are hard to
sample. Read the margin as a guide, not a guarantee.

Both tiers are estimates. Phase C of Part 2 compares them with the core's
own count (`lamplighter-report --status-info`, or a log-only run).

## Authorization and audit
Lamplighter authenticates via Keycloak (OIDC) and uses LDAP group membership
for ACLs. The editor must use the same model:
- Group membership decides who can view policies, who can create/edit them,
  and who can approve destructive types (purge, rmdir).
- **Two-person rule (built, branch `policyeditor/2-purge`).** A destructive
  policy (purge) is written to disk only as a second person approved it:
  - Saving one stores a draft (a new revision); the files keep the last
    approved revision, or nothing for a policy never approved.
  - Management (`policy.approve_large`, role `management-approver`; where
    the site allows peer approval, an `approver` for small, bounded ones;
    see "Who approves") approves exactly
    the newest revision, after reviewing the diff from the revision in force
    (the encoded document line is left out) and the impact preview. The core's
    parser must still accept it.
  - Nobody approves a change they wrote any part of, admins included: every
    author of a revision since the last approval (even one cleared since by a
    disable), or since creation, is refused (403, audited). Revisions made
    while the policy was disabled or of another type count: their content is
    in the draft. The whole history is read; if it shows neither an approval
    nor the creation, nobody can approve.
  - Disabling or deleting a destructive policy, or changing it to another
    type, takes effect at once: each removes a deletion. It also clears the
    approval, so re-enabling it (or making it destructive again) is a new
    draft that a second person reviews whole, against nothing in force: an
    old approved revision never comes back on its own.
  - If the checker cannot run during an approval, the answer is "try again"
    (503), never "rejected".
  - An editor-written file adopted into the table counts as approved only if
    it needs no confirmation (report, checksum, archive). A destructive one
    is adopted as a draft and taken out of force (copied to the history
    directory) until it is confirmed: finding it on disk proves nobody
    confirmed it under today's rules (changed 2026-12-06).
  - Approvals are in `policy_history` (`approve`) and the audit log
    (`policy.approve`, with denials).
- Audit log for every create/update/delete: who, when, and before/after config.

### Who approves (decided 2026-12-06; branch `policyeditor/6-approval-roles`)

Two principles, the user's, firm:

1. **Users may always delete their own files.** POSIX gives them that right
   (Lustre too), and Lamplighter respects it: no approval, ever, for a user
   deleting what the filesystem already lets them delete. Self-service
   deletion is a separate design, not built yet (below).
2. **Deleting data owned by others needs gravitas and safety.** Someone
   asserts that another person's files should go: there can be good reasons,
   but it takes two people. The **data manager** (the expert in the data
   sets) identifies what to delete, by drafting the policy; a **manager**
   who also holds the approval role **confirms** it. An editor policy runs
   as root over everyone's files, so every destructive editor policy is
   this case.

The roles follow the people (every permission of every role: `doc/ROLES.md`):

| Role | For | Policy Editor |
|---|---|---|
| `user` | everyone with an account | nothing (their own files elsewhere in the UI) |
| `viewer` | read-only staff | nothing |
| `manager` | the data managers' own managers | sees everything (all users, paths, cold data, every policy with its impact and history), read only: no edits, no exports, no confirmation on its own |
| `data-manager` | the experts in the data sets | sees everything, and drafts policies (`policy.edit`): identifies what to delete |
| `policy-editor` | sites that keep drafting apart | drafts policies |
| `management-approver` | management | confirms destructive policies (`policy.approve`, `policy.approve_large`) |
| `approver` | peers, only where the site allows it | confirms small, bounded ones (`policy.approve`), with `peer_approval` on |
| `admin` | system administrators | everything technical, **not confirmation**: they know the systems, not the data; a site may map its admins to an approver role on purpose |

Approval is a role of its own, mapped alongside the reader role: one LDAP
group may carry several roles. The usual mapping is managers
`[manager, management-approver]` and data managers `[data-manager]`.

**By default, management confirms every destructive policy.** A site may
let an ordinary `approver` (for example another data manager) confirm a
policy whose limits are set and small (`peer_approval`). "Small" is judged
by what the policy can do in a day, from its parameters, never by the impact
estimate (a guess): its per-run count limit (`max_action_count`) times the
most runs its triggers allow a day (each trigger may start a run every
`check_interval`; a policy with no trigger counts as one run) at most
`peer_max_count_per_day`, and, for types that delete files, the same for
its volume limit (`max_action_volume`) and `peer_max_volume_per_day`. So a
small per-run limit on a trigger checked every minute is not small. A limit
of 0 is "unlimited" to the engine, and counts as none. The approval panel says who
must confirm and why; the impact estimate is shown as information.

```yaml
policy_editor:
  approval:
    peer_approval: false            # true: an approver may confirm small, bounded policies
    peer_max_count_per_day: 100000  # files or directories a day (per-run limit x runs a day)
    peer_max_volume_per_day: 10TB   # bytes a day, types that delete files
    max_count: null                 # a ceiling per run: above it, nothing is saved enabled or confirmed
    max_volume: null
```

Unknown keys in this block are refused at startup: a misspelt ceiling must
not vanish silently.

- The ceiling (`max_count`, `max_volume`) is checked when a destructive
  policy is saved enabled, previewed and confirmed; a disabled one may be
  saved, to be fixed before it is enabled.
- The level is decided when the confirmation is given: changing these
  settings later does not revoke one in force (disable the policy to stop it).
- The two-person rule holds at every level: nobody confirms a change they
  wrote any part of.
- Approvals that a process outside the web UI can verify (a signed
  approval, against a compromised web UI host): deferred.

### Self-service deletion (decided 2026-12-06; not built)

Users may always delete their own files, and that right is exactly POSIX's:
deleting a file needs write and search permission on its **directory**
(plus ownership of the file, or of the directory, where the sticky bit is
set), not ownership of the file alone. So a user may own a file they cannot
delete (in a directory they cannot write), and, without the sticky bit, may
delete someone else's file from a directory they can write.

The engine runs policies as root, so a policy merely restricted to
`owner == <user>` would let a user delete files the filesystem refuses
them. Self-service deletion is therefore **done as the user**: a helper
takes the user's uid, gid and supplementary groups before each `unlink`
(or `rmdir`), so the kernel (and Lustre) decides, exactly as for `rm`.
Nothing is granted beyond what the user already has, so no approval is
involved.

This honours an uncomfortable fact of POSIX, which the design acknowledges
rather than hides: owning a file does not guarantee being able to delete it.
Deleting removes a name from a directory, so the directory decides, not the
file's own mode. A user's file may sit in a directory owned by someone else
(a PI, a project account, root) that they cannot write, under a sticky bit,
or be marked immutable (`chattr +i`, root's doing). In each case the owner
of the namespace overrides the owner of the file, which can feel like losing
ownership of one's own data. Lamplighter follows the filesystem's rules all
the same, as `rm` would, and owes the user an explanation: a refused
deletion says why (for example "you own this file, but `/proj/x/results`
belongs to `pi_smith` and is not writable by you") and whom to ask (the
directory's owner, or a data manager). Open questions for its design: where the helper runs (a Lustre
client, under the user's identity), how the user's identity reaches it
from a web session, one-off deletions of a listed set (for example from
Cold data) versus a standing policy, and the audit trail.

## Security rules
- NEVER build config text by concatenating user strings. Always generate it
  from validated structured data.
- Allowlist every field. Anything not in the schema is rejected.
- Free-text command actions (cmd) are out of scope for v1, or restricted to
  an admin-defined allowlist. They run with the engine's privileges.
- The validator process runs unprivileged, with a timeout.
- Guard against path traversal in every file operation.

## File locations
Decision (2026-12-05): hand-written and editor-generated policies live in
different places, on purpose.

- /etc/lamplighter.d/                hand-written config (admin-owned);
                                     contains the %include line for the
                                     UI-managed directory
- /var/lib/lamplighter/policies.d/   UI-managed policies, one file per policy

Why `/var/lib` and not `/etc`:
- By FHS convention `/etc` is host-specific configuration maintained by an
  administrator. A file that a program rewrites at startup and regenerates
  from a database is closer to application state, which is what `/var/lib`
  is for.
- The path itself tells operators who owns the file. Under `/etc` an admin
  will reasonably edit it by hand and the reconcile will overwrite the edit;
  under `/var/lib/lamplighter` it is plainly the application's.
- The editor service can write there without needing write access to `/etc`,
  and can never clobber hand-written rules.

Why not the alternatives:
- `/var/cache`: the files are regenerable, but cache directories may be
  cleaned by tooling, and the core needs these files to exist.
- `/run` (tmpfs): systemd generators regenerate into `/run` at every boot, but
  here the core daemon could start before the web UI has reconciled and come up
  with no editor-managed policies. A persistent location means the policies
  are already in place at boot.

Details:
- DECISION: every generated file starts with a header comment warning admins
  how it was created and not to edit it by hand, for example:
  "Generated by the Lamplighter Policy Editor. Do not edit by hand; changes
  will be overwritten. Edit this policy in the web UI." The header must NOT
  contain a timestamp or anything else that varies between renders, or the
  byte-for-byte comparison in reconcile breaks. The header uses `#`
  (confirmed by the spike).
- The package should own `/var/lib/lamplighter` (and `policies.d`), as it now
  owns `/var/log/lamplighter` (core test plan, Finding 8). Owned by the editor's
  service user; readable by the daemon's user.
- The files are regenerable from the database, so the `lamplighter_webui`
  schema is what needs backing up, not this directory.
- SELinux enforcing is out of scope for v1 (see Scope and boundaries).

## Relationship to the C-to-Rust conversion
The config parser is a natural early Rust target. A validate-only entry point
(stdin or library call, no temp file) would give the editor a fast,
authoritative Tier 2 check essentially for free. That change touches the core,
so it belongs on a `rust/` branch; the editor must not depend on it for v1.

## Syntax checker and parser: answers from the spike (2026-12-05)
Found by reading the core's source and running `lamplighter --test-syntax`
(the 1.1.0 C build, POSIX flavor) in the dev environment. Phase A of Part 2
confirms them on a real node with the deployed build.

- **`%include` takes one file, never a directory or a wildcard** (a directory
  makes the scanner fail with exit 2; a wildcard is "No such file"). A
  relative name is relative to the including file, and includes nest up to 10
  deep. So the editor maintains `index.conf` in the managed directory, with one
  relative `%include` per enabled policy, and the hand-written config needs
  exactly one line: `%include "/var/lib/lamplighter/policies.d/index.conf"`.
  An index with no includes is valid. The line may be in the main config or
  in any file it includes.
- **Comments:** `#` and `//` both work, anywhere outside quoted strings. The
  generated header uses `#`. Each file also carries its document as one
  base64 comment line, which makes a file adoptable and shows whether it was
  edited. A line over 20 KB is fine.
- **Exit codes:** 0 and "Configuration file '...' has been read successfully"
  when accepted; 1 and "Error reading configuration file '...': ..." when not;
  other codes for scanner failures (2: "input in flex scanner failed").
- **An unknown parameter is only a WARNING, with exit 0.** The checker treats
  every WARNING line as an error.
- **Line numbers:** lexer and include errors name the file and the line.
  Policy-level errors (unknown fileclass or attribute, a bad value, duplicate
  rule) give only "line N", without the file. The editor maps a line to a form
  field when the message names the policy, one of its rules or fileclasses.
  Otherwise it shows the error at the policy level.
- **No database connection is needed**, but **it opens the ListManager
  `password_file` and fails if it cannot.** The web UI must never be able to
  read Robinhood's database password. So the checker runs on a scratch copy
  of the site's config and every file it includes, in which two things are
  redirected: the managed index include (to the candidate set) and every
  `password_file` (to an empty dummy), wherever the ListManager block lives.
  Errors name the site's own files, not the copies. The web UI user needs
  read access to the config files (not to the password file). At most two
  checker processes run at once, and previews beyond that are refused (the
  page retries).
- **Input:** a file name (`-f`). `/dev/stdin` works for a single file, but not
  with `%include`, so v1 uses a scratch directory. It runs as an unprivileged
  user and writes no log file.
- **Duplicates are errors:** policy names (including clashes with hand-written
  policies), rule names within a policy, and fileclass declarations. **A
  fileclass can be the target of only one rule per policy**, so the schema
  enforces this as well. A rule with no fileclass must be named `default`.
- **Entry type names:** the parser accepts `file, directory, symlink, char,
  block, fifo, socket`. Its error message wrongly lists `chr, blk, sock`. (The
  property test found this.)
- **Reload: SIGHUP does not reload policy definitions or rules.**
  `reload_policies()` in `src/policies/policy_loader.c` is a TODO, and it says
  "program restart required" when the policy count changes. Only some trigger
  parameters are reloaded. So every change that touches the files reports
  "restart required", and the operator restarts `lamplighter@<fs>`. The web UI
  runs unprivileged and does not restart the daemon itself. (A narrow sudo or
  polkit rule could come later.)
- **Types so far:**
  - `report` (action `common.log`, changes nothing);
  - `purge` (Robinhood's `cleanup` template: `common.unlink`, scope
    `type != directory`);
  - `rmdir` (Robinhood's `rmdir_empty`: `common.rmdir`, scope
    `type == directory and dircount == 0`; attributes that mean nothing for
    an empty directory, size, type and dircount, are not offered, and only
    periodic and scheduled triggers: removing empty directories frees no
    space, so a usage trigger could never be met). The recursive
    variant (`rm -rf` through `cmd()`) is never written: the editor writes no
    command actions a user can edit;
  - `checksum` (Robinhood's `check.inc`: status manager `checker`, action
    `cmd("/usr/sbin/lamplighter-cksum.sh '{output}' '{path}'")`, fixed by the
    type so no user text reaches it; scope `type == file`; periodic and
    scheduled triggers). Its rules may also use the checker's own information,
    written `<policy>.last_check` and `<policy>.last_success`; `== 0s` means
    "never" (the engine's rule in `policy_matching.c`). It deletes nothing, so
    it needs no second person, but it **changes Robinhood's schema** (see
    below);
  - `archive` (Robinhood's `lhsm_archive`, Lustre HSM, offered only when
    `policy_editor.lustre` is on): action `lhsm.archive`, scope
    `type == file and no_archive != 1 and (status == new or status == modified)`,
    `status_current = archiving`, periodic and scheduled triggers, and an
    optional `archive_id` (the HSM backend, written as
    `action_params { archive_id = N; }`). The `lhsm` status manager is
    **shared** by every HSM policy, so its columns are `lhsm_*` and its
    attributes `lhsm.last_archive` and `lhsm.last_restore` (not the policy's
    name): on a site that already runs an HSM policy the columns exist and the
    policy is ready at once. Deleting one, or changing its type, drops the
    columns only if no other policy uses the `lhsm` manager: the editor checks
    its other policies and the site's own configuration (the main file and
    everything it includes), and asks for a confirmation only when none does,
    or when the site's configuration cannot be read. `archive_id` is at most
    2^31 - 1 (the core reads it as a signed int). The impact preview cannot
    know a file's HSM status, so it gives a range, and says so (sampling cannot
  know it either). It deletes nothing (release
    and hsm_remove, which free data, are not offered).

  Purge and rmdir are destructive: they need the two-person rule, and each of
  their rules needs at least one condition. Report, purge and rmdir use status
  manager `none`, so they add no column to Robinhood's database. Attributes are those
  of the core's criteria table (Lustre-only ones are offered when
  `policy_editor.lustre` is true); triggers are `periodic`, `scheduled` and
  `global_usage`. A type's scope beyond the entry type (rmdir's
  `dircount == 0`) is evaluated by the impact preview like a condition: the
  histogram cannot tell an empty directory, so tier 1 gives a range (and says
  its total counts all directories, not only the empty ones), and the sample
  counts entries in `NAMES` only for sampled directories a rule targets and
  does not already rule out, each with a `LIMIT` (1 when the scope requires an
  empty directory, otherwise one more than the largest number a rule compares
  `dircount` with), so a directory with millions of children costs no more
  than a small one; 10 s at most, and a directory not counted in time is left
  unevaluated, not guessed. Rmdir offers no per-run volume limit (a volume
  means nothing for empty directories).
- **Types that change the schema (checksum, archive), decided
  2026-12-05: full support, gated by maintenance.** A status manager adds
  columns to `ENTRIES` (and `ACCT_STAT`), named after the policy. The daemon
  refuses to start (exit 18, "DB schema change detected … run
  `lamplighter --alter-db`") while a configured policy's columns are missing,
  and also while columns of a removed policy remain. At billions of entries,
  `--alter-db` runs for hours. So:
  1. **Pending:** a saved policy whose columns do not exist is not written
     (the daemon would not start with it).
  2. **Staged:** someone with `policy.reconcile` stages the schema change,
     typing the policy's name to confirm. Its file is written, and the page
     shows the maintenance steps: stop the daemon; run
     `lamplighter -f <core_config> --alter-db --check-thresholds --once` (adds
     the columns and runs no policy); start the daemon. Unstaging stops the
     file being written.
  3. **Ready:** the editor reads `ENTRIES`' columns in Robinhood's database
     (read only, `information_schema`); once they exist, the policy is like
     any other.
  4. **Disabled:** only its definition stays on disk (no rules, no trigger),
     so the columns and the daemon are unaffected.
  5. **Deleting it, or changing its type,** drops its columns: refused (409,
     `schema-change`) unless confirmed by someone with `policy.reconcile`,
     with the same maintenance steps to drop them.
  6. **Reconcile never takes away the definition** of a policy whose columns
     exist (an orphan file, an invalid stored policy): it keeps the file, and
     keeps it in `index.conf`, and reports it. If Robinhood's schema cannot be
     read and a policy changes it, reconcile writes nothing.
  7. **One rule for "its columns exist":** any one of the policy's columns
     (an interrupted `--alter-db` can leave some), so removing its definition
     always needs a confirmation then. A delete is checked against the file on
     disk too, even if the stored policy no longer matches the schema.
  8. **The parser checks exactly what is written:** when the files on disk
     differ from the full set checked first (a definition alone, a protected
     file, a policy awaiting its schema change), that set is checked again
     before anything is written.
  9. **A staging is used once:** it is cleared when the columns appear, and
     when the policy's type changes, so an old staging never writes a file
     years later. Unstaging is always allowed.
  10. **Removals are recorded until done** (`policy_schema_drops`, migration
      013): every delete, and every confirmed schema drop (a change of type of
      a policy whose columns exist). If the change's own file sync cannot
      finish (writes off, a busy lock, a write error), the next reconcile still
      carries it out, and a leftover file is never offered for adoption. A
      record is cleared only once the file is gone, or no longer defines the
      policy's columns.
  11. **Protected files are reported, not "changes":** the reconcile report
      lists them separately (and the log warns), and they never count as
      pending or failed actions.

  The impact sample does not read a status manager's information (its
  columns exist only once the policy is ready): conditions on it count as
  unevaluated, giving a range.
- **Checksum, end to end in the dev environment (2026-12-05):** saved
  (pending, nothing written); staging refused until the name was typed, then
  written, after which the daemon refused to start (4 columns to add); the
  maintenance command added them and the editor showed "ready"; the daemon ran
  the policy: 300 checksums (its per-run limit), 0 errors, stored as
  `<mtime>-<size>:<sha1>`; disabled, only the definition remained and the
  daemon started; deleting was refused until confirmed; the maintenance
  command then dropped the 4 columns and the daemon started again.
- **Purge, end to end in the dev environment (2026-12-05):** dave drafted a
  purge of genomics files unread for 3 years and under 1 GB; the impact
  preview said exactly 2,688 files, 784 GB (the sample about 2,730); dave's own
  approval was refused; carol approved; the real daemon then ran it
  (`--run=<policy>(all) --once`) and deleted 2,688 files and 730.37 GiB (the
  same bytes), 0 errors, and no remaining file matched the rule.
- **Rmdir, end to end in the dev environment (2026-12-05):** 40 empty
  directories untouched for 60 days, 10 empty ones modified that day, and 5
  old ones holding a file. Tier 1 said 0 to 45 (it cannot tell empty
  directories), the sample 40; dave's own approval was refused; carol
  approved; the daemon removed exactly the 40 (0 errors), skipped the 5
  non-empty ones, kept the 10 recent ones, and touched no file. Phase D of
  Part 2 repeats this on a real node, in a sandbox.

---

# Part 2: First real-world test checklist

Purpose: the Policy Editor code will be written and committed BEFORE it can be
tested on a real system. When a test node is available, run this checklist
and report the results back. Everything the unit and CI tests could not prove
is covered here.

## Working constraints (inherited from the core test plan)
- The owner runs and observes everything on the test node. Whoever helps from
  outside (a person or an assistant) has no access and only reads pasted
  output. Each phase therefore ends with "Report back": exactly what to paste.
- Code changes arrive as finished builds or a git pull. Do not patch source on
  the test node. Configuration, test commands and read-only inspection are fine.

## Ground rules
1. Test node only. Never a production Lamplighter, never a production DB.
2. Back up first: `cp -a /etc/lamplighter.d ~/pe-backup/etc-lamplighter.d`
   (check with `ls -la`; the DB password file is a dotfile). Also dump the
   `lamplighter_webui` schema (see ground rule 8).
3. Never run real policies against a shared filesystem. Bound every run with
   `--target`, and keep test files under a sandbox directory
   (e.g. `/testfs/lamplighter-sandbox`).
4. Work on a COPY of the config for include and syntax experiments. Re-read it
   before moving on: a config that still names the production database is the
   most dangerous mistake in these plans.
5. Ship the editor's write path and startup reconcile with the safety flag ON:
   reconcile in report-only mode ("would regenerate X, would quarantine Y"),
   writes disabled. Turn them on only at the phase that says so.
6. The editor's state lives in the web UI's own `lamplighter_webui` schema,
   never in Robinhood's database. The web UI's `database` user must have
   SELECT only on Robinhood's database; only its `store` user writes, and only
   to `lamplighter_webui`. Verify this in Phase A.
7. After any step that could have touched the daemon, check
   `systemctl is-active lamplighter@<fs>` and `pgrep -a lamplighter`. A
   package upgrade stops the daemon and does not restart it.
8. Before ANY restore of `lamplighter_webui`, dump the current one and keep
   the dump: policy definitions live there. Restoring or recreating Robinhood's
   database does not touch them.

## Phase A: Preconditions (read-only, answers the design's open questions)
Record each answer in the results table at the end.
1. Syntax checker: `lamplighter -f <conf-copy> --test-syntax`.
   - Run it on the known-good production-style config. Record the exit code.
   - Run it on three deliberately broken copies (bad token, unknown field,
     reference to a fileclass that does not exist). Record exit code AND the
     full error text. Does the text include a line number?
   - Does it need a database connection? Does it follow `%include`?
2. `%include`: does it accept a directory or a wildcard, or only one explicit
   file per line? Test with a scratch include directory holding two small files.
3. Reload: how does the running daemon pick up a changed policy file
   (SIGHUP, restart, or next run)? Change a log-only policy file, send the
   signal, and see from the daemon's log whether it was re-read. Do not guess.
4. Database grants: `SHOW GRANTS` for the web UI's `database` user shows
   SELECT only on Robinhood's database (an INSERT or UPDATE must fail), and the
   `store` user's grants cover `lamplighter_webui` only.
5. (Removed: the editor adds nothing to Robinhood's database, so the core's
   schema tools are unaffected.)
6. Comment syntax: confirm which comment character(s) the config accepts, by
   putting a header comment (as the generated files will have) at the top of an
   included scratch file and running `--test-syntax`.
7. SELinux: record `getenforce`. Disabled or Permissive is expected, and
   nothing more is needed. If it says Enforcing, stop and report: enforcing
   mode is out of scope for v1.
8. Report back: the results table below, plus `lamplighter --version` and the
   build flavor (so CI's parser can be compared with the deployed one).

## Phase B: Generator output against the deployed parser
Gate: everything the generator produces is accepted by the real parser here.
1. Take the golden configs from CI (one per supported policy type, plus the
   negative ones that must be rejected).
2. Run `--test-syntax` on each, on the node's actual build.
3. Compare the results with CI's. Any difference means CI's parser is not
   the deployed parser. Stop and report.
Report back: pass/fail per file, and any difference from CI.

## Phase C: Include integration
Gate: a generated file placed in the UI-managed directory is seen by the core.
1. Create the UI-managed directory (`/var/lib/lamplighter/policies.d/`, see
   Part 1) with the intended owner and permissions. Record `ls -ld`.
2. On a COPY of the config, add the `%include` line for it. Re-read the copy.
3. Put one generated log-only policy file in the directory (action
   `common.log`, never the real action). Check that it starts with the
   generated-file header comment, that the header has no timestamp, and that
   rendering the same policy twice gives byte-identical files (`diff`).
4. `--test-syntax` on the copy. Then confirm the policy is actually known:
   `lamplighter-report --status-info <policy>` and the daemon's own log.
5. Compare the editor's impact preview (the histogram range, and "Count by
   sampling") for the same policy with the `--status-info` count, or with the
   count of a log-only run. The count must lie in the histogram's range, and
   near the sample. If not, the preview is wrong. Also record the number of
   `impact_hist` rows and the collector's "impact" time from its log.
6. Boot-order check: with the web UI stopped, start only the daemon (or reboot
   the node) and confirm the editor-managed policy is loaded without the web UI
   having run. This is why the files live in a persistent location.
Report back: syntax-check output, the status-info count, the editor's count,
the `diff` result, and the boot-order result.

## Phase D: Behavior rehearsal of an editor-generated policy
Same discipline as Phase 6 of the core plan; each step gated on the last.
1. Inventory: `--status-info <policy>` and `lux-find -status <policy>:<value>`.
   Confirm every path is inside the sandbox.
2. Log-only, one file: `--run="<policy>(target=file:<path>)" --once`.
   Verify a log line, and that `stat` shows no change.
3. Log-only, `target=all`: the acted-on set must equal the inventory exactly.
4. Real action: change the policy's type to purge (or create a purge with the
   same rules), and have a second person approve it in the UI (the drafter's
   own approval must be refused). Confirm the file appears only after the
   approval, then restart the daemon. Then one file, and verify only that file
   changed.
5. Real action, `target=all`, then a `--readlog`, then verify the count is zero,
   and that the number of files acted on equals the impact preview's count.
6. Archive (Lustre HSM, only if the test node has an HSM coordinator and a
   copytool): with `policy_editor.lustre` on, create an archive policy on a
   sandbox fileclass. If the site already runs HSM policies it is "ready"
   at once; otherwise stage the schema change and run the maintenance steps.
   Run it on one file (`--run="<policy>(target=file:<path>)" --once`) and
   check `lfs hsm_state <path>` shows it archived, then `target=all` and
   compare the count with the impact preview (a range: HSM status is unknown
   to it). Confirm the `lhsm.last_archive` condition works and that
   `archive_id`, if set, picks that backend.
Reminders: a policy with no trigger and no `--target` is silently disabled
(exit 0, nothing done). A log-only action does not mark entries as handled, so
it is the right rehearsal. After a policy's own action the database is stale
until the next `--readlog`.
Report back: the log lines and counts at each step.

## Phase E: State table and reconcile
Gate: the reconcile behaves exactly as the design says. Run each case first in
report-only mode and read the report, then repeat with writes enabled.
Take a dump of `lamplighter_webui` first. For each case record what the
report said and what actually happened on disk.
1. Missing file: `rm -f` a managed policy file with the daemon stopped, start
   the editor. Expected: file regenerated, byte-identical to the rendered text,
   with the right owner.
2. Diverged file: hand-edit a managed file. Expected: the edited file moved
   aside to the history directory, the file rewritten from the database,
   a loud log line.
3. Orphan file: drop a file in the managed directory with no row in the table.
   Expected: quarantined, not deleted, alert raised.
4. Invalid stored document: store a document that no longer validates (e.g.
   corrupt a field in the table, on a throwaway policy). Expected:
   NOT written, flagged in the UI, startup still completes.
5. First-run adoption: with existing policy files and an empty table,
   run the one-time adopt step. Expected: rows created, nothing quarantined.
6. Two instances started together. Expected: one holds the advisory lock and
   reconciles; the other waits or skips; no corrupted file.
7. File removed while the editor is running: wait for the periodic or
   on-demand drift check. Expected: regenerated; and, if the daemon was
   running, reloaded (per the Phase A answer).
8. Identity guard: point the web UI's `database` setting at a Robinhood
   database restored under a DIFFERENT name (as the core plan does for
   testing), keep the same `lamplighter_webui`, and start the editor.
   Expected: report-only, NO files written, an explicit operator confirmation
   required. Also change the configured filesystem name and repeat. Verify the
   managed directory is untouched in both cases.
9. Restore safety: make and save a policy edit, then restore Robinhood's
   database from an older dump. Expected: the edit is untouched (it lives in
   `lamplighter_webui`), and reconcile changes nothing.
Report back: for each case, the reconcile report and `ls -la` of the managed
directory and the history/quarantine directories before and after.

## Phase F: Authorization and audit
Sign in through the real Keycloak/LDAP path with accounts in each group.
1. A viewer can see policies and cannot create, edit or delete.
2. An editor (role `policy-editor`) can create and edit non-destructive types,
   and can save purge drafts that change nothing on disk.
3. Creating or changing a destructive type (purge) does not take effect until
   management (role `management-approver`) confirms it; nobody who wrote any
   part of the change can confirm it, an `approver` cannot (unless
   `peer_approval` is on and the policy is small and bounded), and admins
   cannot at all unless mapped to an approver role; the approval panel hides
   its button for them. Disabling or deleting a purge takes effect at once.
4. A data manager drafts a purge; a `manager` without the approval role sees
   it all and cannot change or confirm anything; a manager with
   `management-approver` confirms it. Map the site's real groups this way and
   check each.
5. Every create, update and delete appears in the audit log with who, when and
   the before/after config.
Report back: screenshots or output per role, and the audit log entries.

## Phase G: Hostile input in the live UI
Through the real UI and through the API directly, try: quotes, newlines,
comment markers, `../` and absolute paths in names, over-long values, unknown
fields, and a free-text command action.
Expected: each is rejected with a clear message, no file is written, the
managed directory listing is unchanged, and nothing odd reaches the database.
Report back: the inputs tried and the outcome of each, plus `ls -la` of the
managed directory before and after.

## Rollback
1. Turn the editor's write path and reconcile flags off.
2. Remove the `%include` line from the config (or restore the backup).
3. Restore `/etc/lamplighter.d` from `~/pe-backup/` if anything else changed.
4. Remove or quarantine the managed directory's contents. The policy tables
   in `lamplighter_webui` can stay; they hold only policy documents and the
   core never reads them. Restore them from the dump if anything damaged them.
5. Check `systemctl is-active lamplighter@<fs>`, `pgrep -a lamplighter`, and
   that the daemon's log shows no new errors.

## Results table (fill in during Phase A)
| Question | Answer | Evidence |
|---|---|---|
| Syntax check command and exit codes (good / bad) | | |
| Error text includes line numbers? | | |
| Syntax check needs a DB connection? Follows %include? | | |
| %include accepts a directory or wildcard? | | |
| How the running daemon reloads policy files | | |
| Web UI `database` user read-only on Robinhood's DB; `store` user limited to `lamplighter_webui`? | | |
| Comment syntax accepted (for the generated-file header) | | |
| SELinux mode (`getenforce`) | | |
| `lamplighter --version` and build flavor | | |

## Success criteria
- Phases A to G complete with every Expected outcome met.
- Nothing outside the sandbox and the managed directory changed.
- The daemon's state is the same at the end as at the start.
- Any deviation is written up as a numbered finding, in the style of the core
  test plan, with the commit that fixes it.
