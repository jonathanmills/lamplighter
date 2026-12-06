# Policy Editor: design and first real-world test

Status: design draft, updated 2026-12-05. Nothing here is built yet.

This document has two parts:
- Part 1, the design: what the Policy Editor does and how it is built.
- Part 2, the first real-world test checklist: what to run on a test node once
  the code is committed, because the code will be written before it can be
  tested on a real system.

Related documents: `lamplighter-test-plan.md` (the core test plan, whose
conventions Part 2 follows).

Items under "Open questions" in Part 1 must be verified before building;
Phase A of Part 2 answers the ones that need a real node.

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
- `policyeditor/0-foundation`: everything not specific to one policy type:
  schema mechanism, config generator, validator interface, state table and
  reconcile, atomic write path, group-based authorization, audit log.
- One branch per supported policy type afterwards (`policyeditor/1-purge`,
  `policyeditor/2-archive`, ...), mostly adding schema entries and small UI
  details.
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
5. Optional behavior test: a container with MariaDB and a scratch directory
   (POSIX mode): scan a small tree and run a policy in dry-run or log-only mode
   to check which files a rule selects. Verify feasibility in the fork first.
6. Safeguard until the first live test: ship the write path and the startup
   reconcile behind a config flag, with reconcile in REPORT-ONLY mode
   ("would regenerate X, would quarantine Y") by default.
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
     test plan, Phase 2). Wrap it behind a small interface,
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
   - Make the running daemon pick up the change (mechanism to be confirmed).

## State and reconciliation
Classical Robinhood keeps state only in static config files. Lamplighter's
webui adds a state store, WITHOUT changing how the core works.

- The webui's policy table is the source of truth for the webui's policy
  definitions ("desired state"). Config files in the UI-managed directory are
  rendered output.
- The core still reads only the files. The core never reads this table.
- DECISION (2026-12-05): the state lives in ONE EXTRA TABLE in the existing
  Lamplighter database, not in a separate schema. This keeps configuration,
  backup and restore simple (one database, one dump, one set of credentials).
  The trade-off is that the table shares the lifecycle of a database that is
  otherwise a rebuildable mirror, so the guards below are REQUIRED:
  1. Distinct table name: prefix `webui_` (e.g. `webui_policies`), so it is
     clearly not part of the Robinhood schema. Verify on the test node that
     the core's own schema tools (alter/recreate commands) leave unknown
     tables alone.
  2. Table-level grants: the editor's database user gets SELECT on the
     metadata tables (impact preview only) and read/write only on the
     `webui_` table(s). It must not be able to write to the mirror tables.
  3. Identity guard against restored copies: each row records the filesystem
     name and the database name it was written under. On startup, if the
     configured values do not match what the rows recorded (for example a
     production dump restored under a different name for testing), the editor
     stays in report-only mode, writes no files, and requires an explicit
     operator confirmation to proceed. This prevents a test copy from
     regenerating production policy files.
  4. Separate small backup of just the `webui_` table(s), taken before ANY
     restore or recreate of the mirror, and kept independently. Restoring the
     mirror from an older dump would otherwise silently roll back policy
     edits. The table is tiny, so this can run often.

Schema (deliberately simple, no complex relational design):
- `id`: primary key, the validated slug.
- `created_at`, `modified_at`.
- `fs_name`, `db_name`: the identity recorded for the guard above.
- `doc`: the whole policy as a JSON document (use `JSON` or `LONGTEXT`;
  FULLTEXT is a search index, not a storage type, and is not needed).
  The document includes `schema_version` so the generator can migrate old
  documents, and the policy type.
- `revision`: integer, incremented on each change, for optimistic concurrency
  (detect two admins editing the same policy).
- Optional: `enabled` flag; a separate append-only history table, also
  `webui_`-prefixed, for audit (may replace file backups).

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
8. One-time first-run "adopt existing files" step, so existing policies are
   imported into the table instead of being quarantined.

Other triggers: a periodic or on-demand drift check (to catch `rm -f` while the
webui is running). If the daemon is running when files are regenerated, it
also needs a reload.

Until the first live test, reconcile runs in report-only mode by default.

## Authorization and audit
Lamplighter authenticates via Keycloak (OIDC) and uses LDAP group membership
for ACLs. The editor must use the same model:
- Group membership decides who can view policies, who can create/edit them,
  and who can approve destructive types (purge, rmdir).
- Consider a two-person rule for destructive policies: one admin drafts,
  another approves before the file is written.
- Audit log for every create/update/delete: who, when, and before/after config.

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
  byte-for-byte comparison in reconcile breaks. Confirm the config syntax's
  comment character first (open question).
- The package should own `/var/lib/lamplighter` (and `policies.d`), as it now
  owns `/var/log/lamplighter` (core test plan, Finding 8). Owned by the editor's
  service user; readable by the daemon's user.
- The files are regenerable from the database, so the database (including the
  separate `webui_` table backup) is what needs backing up, not this directory.
- SELinux enforcing is out of scope for v1 (see Scope and boundaries).

## Relationship to the C-to-Rust conversion
The config parser is a natural early Rust target. A validate-only entry point
(stdin or library call, no temp file) would give the editor a fast,
authoritative Tier 2 check essentially for free. That change touches the core,
so it belongs on a `rust/` branch; the editor must not depend on it for v1.

## Open questions
Verify before building. Phase A of Part 2 answers the ones that need a real
node.
- Does %include accept a directory or wildcard, or one explicit file per line?
  If the latter, the editor must also maintain an index file.
- How does the config parser take its input (filename only, or stdin /
  library call)?
- How does the running daemon reload config (signal, restart, next run)?
- The syntax-check command is `lamplighter -f <conf> --test-syntax`. Still to
  confirm: its exit codes, whether its error output includes line numbers,
  whether it needs a database connection, and whether it follows %include.
- Do the core's schema tools (alter/recreate) leave an extra `webui_` table
  alone?
- Which comment syntax does the config accept, so the generated-file header
  parses cleanly?
- Which policy types, attributes, and trigger kinds to support in v1.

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
   editor's `webui_` table(s) on their own (see ground rule 8).
3. Never run real policies against a shared filesystem. Bound every run with
   `--target`, and keep test files under a sandbox directory
   (e.g. `/testfs/lamplighter-sandbox`).
4. Work on a COPY of the config for include and syntax experiments. Re-read it
   before moving on: a config that still names the production database is the
   most dangerous mistake in these plans.
5. Ship the editor's write path and startup reconcile with the safety flag ON:
   reconcile in report-only mode ("would regenerate X, would quarantine Y"),
   writes disabled. Turn them on only at the phase that says so.
6. The editor's state is ONE EXTRA TABLE (prefix `webui_`) in the existing
   Lamplighter database. Its database user must have SELECT only on the
   metadata tables (impact preview) and read/write only on the `webui_`
   table(s), via table-level grants. Verify this in Phase A.
7. After any step that could have touched the daemon, check
   `systemctl is-active lamplighter@<fs>` and `pgrep -a lamplighter`. A
   package upgrade stops the daemon and does not restart it.
8. Before ANY restore, drop or recreate of the metadata database, dump the
   `webui_` table(s) separately and keep the dump. Restoring the mirror from an
   older dump would otherwise roll back policy edits.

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
4. Database grants: confirm the editor's user cannot write to a metadata table
   (try an INSERT or UPDATE on a copy or throwaway; it must fail), can write to
   its `webui_` table, and `SHOW GRANTS` shows table-level grants only.
5. Core schema tools: run the core's schema check/alter tool (read-only form if
   there is one) with the `webui_` table present, on a test database copy.
   Confirm it neither errors on, drops nor alters the table. If it does, stop and
   report: the single-database decision needs revisiting.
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
5. Compare the editor's live impact preview for the same condition with the
   `--status-info` count. They should agree. If not, the preview is wrong.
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
4. Real action, one file, then verify only that file changed.
5. Real action, `target=all`, then a `--readlog`, then verify the count is zero.
Reminders: a policy with no trigger and no `--target` is silently disabled
(exit 0, nothing done). A log-only action does not mark entries as handled, so
it is the right rehearsal. After a policy's own action the database is stale
until the next `--readlog`.
Report back: the log lines and counts at each step.

## Phase E: State table and reconcile
Gate: the reconcile behaves exactly as the design says. Run each case first in
report-only mode and read the report, then repeat with writes enabled.
Take a dump of the `webui_` table(s) first. For each case record what the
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
8. Identity guard: restore a dump of the database under a DIFFERENT database
   name (as the core plan does for testing) and start the editor against it.
   Expected: report-only, NO files written, an explicit operator confirmation
   required. Also change the configured filesystem name and repeat. Verify the
   managed directory is untouched in both cases.
9. Restore safety: dump the `webui_` table, make and save a policy edit,
   restore the mirror from the older full dump, then restore the saved
   `webui_` dump. Expected: the edit is back, none lost.
Report back: for each case, the reconcile report and `ls -la` of the managed
directory and the history/quarantine directories before and after.

## Phase F: Authorization and audit
Sign in through the real Keycloak/LDAP path with accounts in each group.
1. A viewer can see policies and cannot create, edit or delete.
2. An editor can create and edit non-destructive types.
3. Creating or changing a destructive type (purge, rmdir) by an editor does
   not take effect until an approver approves it; the drafter cannot approve
   their own.
4. Every create, update and delete appears in the audit log with who, when and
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
4. Remove or quarantine the managed directory's contents. The `webui_`
   table(s) can stay; they hold only policy documents and the core never
   reads them. Restore them from the separate dump if anything damaged them.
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
| Editor DB user: read-only on metadata tables, read/write on `webui_` only? | | |
| Core schema tools leave the `webui_` table alone? | | |
| Comment syntax accepted (for the generated-file header) | | |
| SELinux mode (`getenforce`) | | |
| `lamplighter --version` and build flavor | | |

## Success criteria
- Phases A to G complete with every Expected outcome met.
- Nothing outside the sandbox and the managed directory changed.
- The daemon's state is the same at the end as at the start.
- Any deviation is written up as a numbered finding, in the style of the core
  test plan, with the commit that fixes it.
