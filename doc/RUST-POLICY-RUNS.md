# The last stage: policy runs in Rust (design, for review)

Status: **6a to 6d done (2026-12-08)**; design agreed (2026-12-08): questions 1, 2, 3 and 6 decided
by the maintainer (below); 4 and 5 are needed only at the end of the
stage. Nothing that deletes data is written before its tests are
reviewed. Branch: `rust/6-policies`. The rules of `doc/RUST-PLAN.md`
apply unchanged: prove it against C (`v1.2.0`), fix C's bugs instead of
copying them, keep compatibility absolute, replace the C binary only
when the whole daemon is Rust.

## What is left in C

After stage 5, the daemon's scan, changelog reader, pipeline and status
managers are Rust (proven, not shipped). What remains is everything a
policy run does, about 11,000 lines of C:

| Part | C source | What it does | Harm if wrong |
|---|---|---|---|
| Run configuration | `policies/policy_run_cfg.c` (1,400) | `<policy>_parameters` (threads, limits, sort, `action_timeout`, `report_actions`...) and `<policy>_trigger` blocks; their reload | none (reads text) |
| Triggers | `policies/policy_triggers.c` (2,250) | periodic, global/OST/pool usage (statfs, llapi), user/group usage (`ACCT_STAT`); `--check-thresholds`; trigger status in `VARS` | none (reads) |
| Candidate selection and run loop | `policies/policy_run.c` (3,300) | DB iterator in `lru_sort_attr` order, scope, ignore rules, rule and fileclass matching, the re-check on the filesystem before acting (`check_entry`), limits (`max-count`, `max-vol`, targets), worker queue, `action_timeout`, reports | chooses what is acted on |
| Schedulers | `policies/policy_sched.c`, `modules/common_sched.c`, `modules/sched_ratelimit.c` (770) | per-run maxima, rate limits | how fast |
| Actions | `modules/common_actions.c` (`common.log`, `copy`, `sendfile`, `gzip`, `move`, `unlink`, `rmdir`), `lhsm.c` (archive, release, remove), `backup.c` (archive, remove), `checker.c` (checksum), `modeguard.c` (chmod), `alerter.c` (alert), external commands with placeholders | the actions themselves | **deletes, moves, copies, changes modes** |
| After an action | status managers' action callbacks, `PA_UPDATE` / `PA_RM_ONE` / `PA_RM_ALL`, `SOFT_RM` | the database after the action | DB out of step with the filesystem |

Three facts from reading C that shape the design:

- **`--dry-run` updates the database as if the actions were done**
  (C's own help says so): only the action call is skipped. A dry run is
  safe for the filesystem, not for a production database. Every dry run
  in this stage is on a test database.
- **`common.unlink` and `common.rmdir` act on the database's path**
  (`unlink(fullpath)`). Before acting, `check_entry` refreshes the entry:
  on POSIX it lstat's the path and compares the inode (`check_posix_id`);
  on Lustre (FID builds) that inode check is skipped, the entry is
  stat'ed through `.lustre/fid/<FID>` and its path refreshed by fid2path.
  Between that check and the `unlink()` there is a window in which the
  path can come to name another file (a rename over it). Small, but this
  is the one place where a C race deletes the wrong file. The Rust
  actions close it (below).
- **`action_timeout` does not kill anything**: C stops waiting for the
  actions in flight and goes on with other entries. The same in Rust.

## Order inside the stage: by harm

Each sub-stage is its own set of commits, proven and reviewed before the
next starts. The first three cannot change a file.

1. **6a, run configuration.** `<policy>_parameters` and
   `<policy>_trigger` blocks and their reload, compared with C's dump of
   the parsed structures (as stage 2a: `c/cfgdump.c`) on every template
   and test configuration, then fuzzed.
   **Done (2026-12-08):** `lamplighter-config/src/runcfg.rs`, the
   "policy run" module after the status managers, as in C. The run
   parameters, the schedulers and their sub-blocks
   (`common.max_per_run`, `common.rate_limit`), the action and its
   parameters, and every trigger type (`ost_usage` and `pool_usage` in
   Lustre builds), with C's defaults, messages and order of checks. The
   cfgload dumps are identical on 43 edge cases (each error and
   warning), the templates, the web UI's configuration and the test
   suite's configurations (with and without the values its tests set),
   on the POSIX and Lustre builds (`cases/stage6a.toml`,
   `cases-lustre/stage6a-lustre.toml`), and on 10,000 fuzzed mutants
   per run of the suite. Two C bugs fixed: a scheduler list with spaces
   lost schedulers, and a scheduler that could not be loaded gave a
   stale error message (`doc/RUST-PLAN.md`). The reload (polrun_reload, update_triggers) is
   written to C's rules and messages; C reloads the run parameters only
   in a daemon that runs policies, so it is compared in 6g.
2. **6b, triggers.** `--check-thresholds` (`-C`): every trigger type,
   on the stand-in (usage from statfs and the fake OSTs, quotas from
   `ACCT_STAT`). Compared: logs, trigger status variables, exit codes.
   **Done (2026-12-08):** `lamplighter-engine/src/policy.rs` (the policy
   module: start-up with its worker threads and trigger thread, every
   trigger type, targeted checks, the statistics dump, stop and wait),
   the daemon's `--run`/`--check-thresholds`/`--target`/
   `--target-usage`/`-l` options and their errors, and OST and pool usage
   in the Lustre bindings. Compared with C (v1.2.0): 29 POSIX cases
   (`scan-cases/stage6b-triggers.toml`: percentages, volumes, counts and
   entry percentages of the filesystem, of users and groups, listed or
   not, by name or number; periodic triggers; inconsistent statfs; two
   policies, disabled ones; named runs and their arguments; targeted
   checks; 30 command lines; the daemon with a usage that drops, SIGUSR1
   and SIGTERM) and 15 Lustre cases (OSTs and pools by every threshold
   kind, gaps, failures, invalid pool members, targeted checks), with the
   alert file, the logs, `VARS` and exit codes; usage from c/sqllog.c's
   statfs stand-in and c/fakelustre.c's OSTs and pools. Five C bugs
   fixed (`doc/RUST-PLAN.md`), one of them serious: C ran a policy's
   actions under `--check-thresholds` with a `--target`.
   Policy runs that act (`--run` without `-C`) and the checks of
   outstanding actions (`check_actions_on_startup`, and
   `check_actions_interval` in daemon mode, for a policy with a
   `status_current`) are refused (exit 95) until 6c and 6d.
   **For the maintainer's review:** usage triggers with `alert_high`
   raised C's `RaiseAlert` (alert file, and mail with `alert_mail`). As
   decided for `alerter.alert` (question 2), the Rust check writes the
   alert file's lines and sends no mail.
   **Found on the way, needed before shipping (6g/6i):** the Rust daemon
   starts its database connection as the read-only tools do (checks that
   warn); C's daemon also checks the schema's triggers and column
   defaults and creates or alters the schema (`--alter-db`). The scan
   tests run at most at DEBUG level, where that does not show; the
   daemon's database start-up must be C's before it replaces C.
3. **6c, candidate selection, dry-run.** `--run=<policy> --dry-run
   --once` and every run option (`target=`, `max-count`, `max-vol`,
   `target-usage`, `--force-all`, `--ignore-conditions`, `--no-limit`):
   compared are the "(dry-run) Executing policy action on" lines (the
   set of entries and their rules and fileclasses, not their order:
   workers run in parallel), the reports, the database after (dry-run
   changes it), and the run summaries. A tripwire shim makes any
   modifying call (unlink, rmdir, rename, chmod, setxattr, open for
   writing, llapi_hsm_request) abort the process during these tests, on
   both sides.
   **Done (2026-12-08):** `lamplighter-engine/src/run.rs` (run_policy:
   the candidates as SQL, from the scope, the target, the `ignore`
   statements and the rules, sorted or split on the primary key in
   requests of `db_result_size_max`; the workers' queue; each entry
   checked again as `pre_sched_match`/`post_sched_match` say, by path or
   FID, with the status managers' get_status; rule matching; the action
   parameters, in C's GLib table order; the `max_per_run` and
   `rate_limit` schedulers; limits, error suspension, the maintenance
   window's time modifier, `pre_run_command`/`post_run_command`, single
   file runs), the trigger and targeted runs and their reports in
   `policy.rs` (summaries, `VARS` for `lux-report --activity`, the "could
   not reach the target" warning and alert), the policy-level matching
   in the list manager (policy_case, is_whitelisted, policy_match_all;
   the time modifier in conditions and SQL), and the iterator's
   primary-key cursor. A dry run stops in one place (`policy_action`),
   before any action. Compared with C (v1.2.0): 38 POSIX cases, 87 steps
   (`scan-cases/stage6c-dryrun.toml`: periodic, usage and user triggers;
   targets all, user, group, fileclass, file, with names and numbers;
   max-count, max-vol, `--target-usage`, `--no-limit`, `-I`, `-F`,
   `--force-all`, a database never scanned; small requests sorted and
   unsorted, every sort order; both schedulers; pre and post commands, one
   that fails; the four match modes; files changed, removed, moved after
   the scan; ignore rules and classes, rules SQL cannot express;
   parameters from the policy, rules and fileclasses; error suspension;
   maintenance windows; the alert policy; two policies; the refusal of a
   policy sorted by `last_mdchange`) and 8 Lustre
   cases, 20 steps (`scan-cases-lustre/stage6c-dryrun.toml`: OSTs, pools
   by name and wildcard, project ids, OST and pool usage levels and
   triggers, entries checked again by FID after changes, a file with fewer
   full stripes than the OST's index), the logs, the
   report file, the database after the run and the exit codes; the
   tripwire on throughout. Harness: scantest.py's `run_clock` (C's
   rh_sleep waits for time() to move: the clock starts at the step's
   second and runs; timing-dependent lines and times normalized) and
   `sql`; c/sqllog.c's `$LL_TRIPWIRE`. Two C bugs fixed
   (`doc/RUST-PLAN.md`), one of them in what a run on an OST selects; a
   third, the `last_mdchange` sort, is refused (below).
   Runs that act are still refused (exit 95), as are the runs of
   policies on deleted entries (their SOFT_RM listing came with 6f) and
   the test module's `test.sleeper` scheduler.
   **Decided (the maintainer, 2026-12-08):** a policy sorted by
   `last_mdchange` (which the configuration accepts) never acts in C: the
   run cannot read that attribute's value, so it skips every entry as
   having incomplete metadata. The Rust daemon refuses such a run with a
   clear message (EINVAL) instead of fixing it, so that the policy does
   not start acting after the switch to Rust; `--check-thresholds` and
   the configuration check still accept it.
4. **6d, actions that change no data.** `common.log`, external commands
   (harmless commands that write a log), `checker` checksums (read
   files, write status), `modeguard` (chmod: metadata only, reversible),
   `alerter` (see question 2).
   **Done (2026-12-08):** `lamplighter-engine/src/actions.rs` (policy
   actions after the dry-run point: the status manager's executor
   (`checker`, `alerter`) or the action and the status manager's callback
   (`basic`); `common.log`; commands, with their placeholders and the
   rule's and fileclass's names, their error lines in the log;
   `action = none`; action_helper and run_command for the executors, a
   command's first output line kept by the checker; `alerter.alert` with
   the entry's attributes; `modeguard.enforce_mode`), alert batching in
   the logs (`batch_alert_max`, `alert_show_attrs`: the summary in the
   alert file, never mailed), and the run's end (an entry updated in the
   database after its action, or not, as the action says). Before a run
   starts, the daemon refuses (exit 95) the actions not translated yet
   (copies, deletions, Lustre HSM, backup: 6e, 6f) and their status
   managers. Compared with C (v1.2.0): 29 POSIX cases, 63 steps
   (`scan-cases/stage6d-actions.toml`: common.log on triggers and
   targets; commands as default and rule actions, failing, not found,
   with the error limit; `action = none`; max-count; entries changed
   after the scan; two policies; `basic`; `checker` with Lamplighter's
   checksum script and with `act.sh`, a test command that prints its
   arguments; the alerter one alert at a time, batched, in batches of 2,
   with attributes, with a bad or `clear` parameter, with a command;
   `modeguard`) and 4 Lustre cases, 9 steps
   (`scan-cases-lustre/stage6d-actions.toml`: FIDs in common.log and in
   commands, `{ost_pool}`, a run on an OST and on a pool's usage level,
   alerts listing the stripes). Harness: scantest.py's `reset_tree` (the
   two sides act on one tree, the candidate after the reference: the
   modes, times and new entries the reference's actions left are put back
   first) and `SCANTEST_SHOW` for a whole reference log; C's modules are
   loaded with RTLD_DEEPBIND, so their own calls reach neither the
   shim's clock (their times are normalized on the real clock too) nor
   the tripwire: on the C side the tripwire watches the daemon, not its
   modules (the Rust side, one program, is watched whole). For 6f, a
   deletion cannot be put back with the same inode (the entry id): those
   cases need trees of their own per side. One C bug fixed (doc/RUST-PLAN.md).
   **Kept as C does it:** `modeguard.enforce_mode` leaves the database as
   it was after its chmod (the module's PA_NONE): the entry's next scan or
   changelog record updates its mode and status.
5. **6e, actions that copy.** `common.copy`, `sendfile`, `gzip`,
   `backup` archive (to a backend directory), `lhsm` archive (the fake
   MDT records the HSM requests instead of a coordinator).
   **First part done (2026-12-08): the built-in copies.**
   `common.copy`, `common.sendfile` and `common.gzip` in `actions.rs`
   (builtin_copy: the `targetpath`, `compress`, `nosync`, `copyback` and
   `mkdir` parameters; zlib through the same C library, so a compressed
   copy is the same bytes; the copy's owner, mode and times; mkdir_recurse
   under the filesystem's root). Compared with C (v1.2.0): 13 cases, 27
   steps (`scan-cases/stage6e-copies.toml`), what each side wrote compared
   entry by entry (scantest.py's `copies`: path, type, mode, owner, size,
   mtime, contents' SHA-1, each side writing into its own `{logs}`
   directory, `logs_dirs`; `tree_files` for the cases that write in the
   tree, with `reset_tree`, whose steps compare the database without the
   entries' ctimes, which putting the tree back changes). Two C bugs fixed
   (doc/RUST-PLAN.md); a third, not visible in a test: a compressed copy
   was synced before its last data were written.
   **Second part done (2026-12-08): the `backup` and `lhsm` archives**
   (Lustre builds). `backup` (backup.c's copy_executor): the checks
   before the copy (a running transfer, a copy already there), the
   backend directories made with the modes and owners of the
   filesystem's, the copy through a temporary `.xfer` file by the
   policy's action (from the entry's FID path), symbolic links, the old
   copy removed when the entry moved, and the final check for a file
   modified during the copy. `lhsm`: `lhsm.archive`'s HSM request
   (archive id, the copytool's parameters) and the status manager's
   callback (archiving, or the status read again when the request
   fails). The test stand-in records each HSM request
   (c/fakelustre.c's $LL_FAKE_HSMREQ) and fails the ones a case names;
   scantest.py compares the requests as a log file. Compared with C
   (v1.2.0): 8 `backup` cases, 18 steps
   (`scan-cases-lustre/stage6e-backup.toml`, each side's backend compared
   entry by entry) and 4 `lhsm` cases, 9 steps
   (`scan-cases-lustre/stage6e-lhsm.toml`). Two C bugs fixed
   (doc/RUST-PLAN.md). The `backup` and `lhsm` releases and removals
   stay refused until 6f.
   **Third part done (2026-12-08): the checks of outstanding actions at
   the start** (`check_actions_on_startup`, check_current_actions: the
   entries whose status is the policy's `status_current`, older than
   `action_timeout`, read again from the filesystem and updated). 2
   `lhsm` cases, 6 steps (`scan-cases-lustre/stage6e-lhsm.toml`: actions
   finished, still running, failed, a file removed; the timeout). The
   periodic checks (`check_actions_interval`) run only in the daemon and
   come with 6g. **6e is done.**
6. **6f, actions that delete.** `common.unlink`, `common.rmdir` (empty
   and recursive policies), `common.move`, `lhsm` release and remove,
   `backup` remove, the templates' purge policies. Started at the
   maintainer's word (2026-12-08), after the gate on 6c to 6e and this
   test list.
   **The test list.** Every case side by side with C
   (v1.2.0), comparing the tree left after the run (what was removed,
   what stayed), the database (entries removed, names removed, SOFT_RM),
   the logs, the report file and the exit code.
   - *Harness first.* A deletion cannot be put back with the same inode
     (the POSIX entry id; the stand-in's FIDs), so each side gets a tree
     of its own, built by the same commands; the entry ids are compared
     as the paths they name, not as numbers. The tripwire stays on for
     every dry-run step (no unlink, rmdir or rename on either side).
   - *`common.unlink` (the `cleanup` policy, tmpfs.inc):* old files and
     symbolic links removed and dropped from the database, directories
     left; a file with two names (one name removed, the entry kept);
     the limits (`max-count`, `max-vol`) and the targets (user, group,
     fileclass, file, OST and pool on Lustre); a file changed after the
     scan (newer: skipped); a file already gone (counted as C does); the
     same runs as `--dry-run`, nothing removed.
   - *The identity check (decided: a C bug fixed):* a file replaced
     under the same name after the scan, and a directory above it
     renamed and replaced: C removes what is there now; Rust removes
     nothing, skips and invalidates the entry (`fixed`, the correct
     result written into the case).
   - *`common.rmdir` (the `rmdir` policy, rmdir.inc):* empty directories
     removed; a directory with entries (ENOTEMPTY, as C counts it); one
     that got an entry after the scan; `dircount == 0` fileclasses; the
     filesystem's root never removed; the template's recursive variant
     (`cmd("rm -fr {fullpath}")`) on a tree of its own.
   - *`common.move`:* to a `targetpath` in the filesystem (the database
     keeps the new path), onto an existing name, into a missing
     directory.
   - *`lhsm` (Lustre):* `lhsm.release` (the RELEASE request, the
     `released` status, a failed request, `no_release` files left out);
     `lhsm.hsm_remove` on deleted entries (SOFT_RM: the REMOVE request
     with the archive id from the database, the entry dropped from
     SOFT_RM after it, kept after a failure, the removal delay).
   - *`backup` (Lustre):* the removal of deleted entries' copies
     (`backup_remove`, SOFT_RM): the copy removed from the backend, a
     copy already missing, the entry dropped; `release` where the module
     allows it.
   - *End to end:* the templates' purge policies and a purge policy
     written by the Policy Editor (its `render.py` output), run on a
     sandbox tree, dry run then real, C and Rust.

   **Done (2026-12-08).** `lamplighter-engine/src/actions.rs`:
   `common.unlink` (and `invalidate_dbentry`), `common.rmdir`,
   `common.move` (the target's directories made, the database given the
   new parent, name and path), `lhsm.release` and `lhsm.hsm_remove` (the
   HSM request; the callback: `released`, or the status read again; a
   removal's entry dropped from SOFT_RM, or kept after a failure; the
   archive id from the database), and `backup`'s removal of deleted
   entries' copies (the policy's action on the copy's path in the
   backend, guessed when the database has none). The safety rules below:
   unlink, rmdir and move open the entry's directory, check the entry's
   identity there (inode and filesystem key, or FID) and act relative to
   it; another entry at the path is left alone, the entry skipped and
   tagged invalid; the filesystem's root is never removed (EBUSY). The run
   (`run.rs`): the results that remove an entry (one name, or all) from
   the database, or from SOFT_RM for the policies on deleted entries,
   whose candidates come from SOFT_RM (`lhsm_remove`, `backup_remove`).
   Harness (scantest.py): `own_trees`, each side a tree of its own, built
   and changed by the same commands; ids shown as the paths they name
   (logs, log files, the database, the backend's copies); `{tree}` in
   arguments; `fix_ref` substitutions limited to n lines; a file's
   `[fix_all]` corrections; files hashed without touching their access
   times (a policy run checks them after). Compared with C (v1.2.0): 14
   POSIX cases, 48 steps (`scan-cases/stage6f-delete.toml`: the cleanup
   template, limits, user, group, fileclass and file targets, entries
   changed after the scan, `invalidate_dbentry`, the identity check, an
   unlink error, the rmdir template, directories with entries, the root,
   the recursive template, `common.move` and its identity check, a Policy
   Editor purge policy end to end) and 7 Lustre cases, 30 steps
   (`scan-cases-lustre/stage6f-delete.toml`: pool and OST targets, the
   FID identity check, the root, `lhsm` release and a failed release, the
   removal of deleted entries' archives with its delay and a failed
   request, `backup`'s removal of deleted entries' copies). Dry-run
   steps run on the tripwire; so do the HSM requests (no call that
   changes the tree). Three C bugs fixed (doc/RUST-PLAN.md): the identity
   check (decided), positive errnos from unlink and rmdir, and the names
   POSIX runs left behind (which also corrects warnings in the 6c to 6e
   POSIX cases: their files' `[fix_all]`).
   **Differences from the list:** the root is never a run's candidate in
   C (not in a POSIX database; on Lustre, never selected): the cases show
   it kept, and the Rust refusal (EBUSY) is a guard those comparisons do
   not reach. `backup`'s release exists only with shook, not ported, so
   it has no case. A move onto an existing name replaces it, as C's
   rename does (the action is C's).

7. **6g, the daemon.** The periodic checks of outstanding actions
   (`check_actions_interval`), with a C bug fixed: C never moved the time
   of its last check, so once the first interval was over it checked at
   every trigger pass (the Rust loop's code is in place, refused by the
   test binary until its daemon cases).
   `--run` with triggers inside the running daemon,
   next to the scan and the changelog readers; stopping runs on SIGTERM
   (`policy_module_stop`, wait); reload of the run parameters; policy
   statistics in the dumps.
   **Done (2026-12-09).** Most of the daemon's code came with 6b to 6f
   (the trigger loop, `policy_module_stop`/`wait` in the SIGTERM
   shutdown, the run parameters in the SIGHUP reload, the policies'
   statistics in the dumps); 6g lifts the test binary's refusal of
   `check_actions_interval` in daemon mode and fixes a second C bug: a
   reload did not update the wait between trigger passes (the call to
   `policy_module_update_check_interval` is commented out in C's
   `policy_run_cfg_reload`, a FIXME), so a check interval cut from an
   hour to a second still waited out the hour. The Rust reload updates
   the GCD of every running policy's intervals, and the trigger loop
   reads it again each second. Compared with C (v1.2.0) on the real
   clock: 4 POSIX cases (`scan-cases/stage6g-daemon.toml`: a scan and a
   periodic policy run in one daemon; SIGTERM while an action runs; the
   policy statistics at SIGUSR1; SIGHUP, the run parameters and the
   trigger interval) and 2 Lustre cases (`scan-cases-lustre/stage6g-daemon.toml`:
   the periodic checks of outstanding `lhsm` archives with time() moved
   forward, C's check at every pass shown and corrected; an archive
   policy next to the changelog reader, archiving a file the changelog
   reports created). The harness: a `shell` action may change the HSM
   states the stand-in gives while a daemon runs (the candidate starts
   from the step's). C counts its wait between passes in seconds slept
   (`rh_intr_sleep`), the Rust loop in time() elapsed: the same on a real
   clock, so the cases move the clock only for what C reads from time().
8. **6h, the test node.** Dry runs on a copy of the test filesystem's
   database (never the production database itself), compared with C;
   then real actions only inside a test directory of that filesystem
   (`<fs>/lamplighter-rusttest`), with policies whose
   scope is that directory, C on one copy of a tree and Rust on another.
   **How (decided 2026-12-09, for review):** no agent runs anything on
   the test node (a work system). 6h is a kit the maintainer runs there
   by hand, and reports back from (a report bundle, or a GitHub issue);
   fixes go on `rust/6-policies` and a new kit follows. Stages 5c and
   5d on the node were driven live; from 6h on, each round trip is one
   kit version, so the kit must stop safely on its own.
   - *The kit* (`rust/nodekit/`, built 2026-12-09; not yet run on the
     node): `build.sh` on the build host (never the node) makes one
     tarball with the Rust test daemon (Lustre build, with Lustre/HSM as
     configure builds it), the tripwire shim (`c/sqllog.so`) and the
     driver, `nodekit.py` (Python 3.12, as the node runs), with SHA-256
     sums. The reference is the node's installed C engine (as in 5c.4 and
     5d on the node): the engine the site runs. No network, no Claude,
     nothing installed system-wide; every phase a separate command the
     maintainer chooses to run, which prints what it will do and waits
     for "yes". `devtest.sh` (`devenv.sh nodekit-test`) runs every phase
     and the refusals end to end on the fake Lustre, against the C
     reference's Lustre build, before any version is handed over.
   - *Phases.* `check`: read-only (versions, the configuration and which
     policies a dry run compares, the filesystem, the database account,
     the tripwire's self-test). `dryrun`: copies the production database
     (`mysqldump --single-transaction`, read only) into two scratch
     databases on the node's MariaDB (enough room: the maintainer,
     2026-12-09); then C and Rust `--run=<policy> --target=all --dry-run
     --once` on each of the site's policies, each engine on its own copy,
     on one clock (`LL_FAKE_TIME`); compares the logs (the candidates
     selected, at DEBUG), report and alert files. `sandbox`: real actions,
     only in `<fs>/lamplighter-rusttest`: two identical trees (C acts on
     one, Rust on the other), each scanned (a partial scan) into a fresh
     scratch database whose schema C made; then a dry run of a purge
     (`common.unlink`), a purge limited by `max-count`, the removal of
     empty directories (`common.rmdir`), a move (`common.move`), a rescan,
     a purge after a file was put in the place of one the scan saw (the
     identity check: compared as an expected difference), a rescan; each
     step compares the logs, the report, the trees and NAMES. `daemon`:
     the same trees scanned, then both engines as daemons with a purge
     every 5 s, ended by SIGTERM. `cleanup`: drops the scratch databases
     the kit made, removes the sandbox if it made it. No changelog user is
     registered (the readers were compared on the node in 5c.4 and 5d).
     Not in the kit: user, group and OST targets, and the Policy Editor's
     purge output (compared on the stand-in in 6b and 6f).
   - *No HSM.* The test filesystem has no HSM (the maintainer,
     2026-12-09). The kit never issues an HSM request: the policies it
     generates use none, and in `dryrun` it leaves out the site's
     policies that name the `lhsm` or `backup` status managers or their
     actions (listed in the report as skipped), although a dry run never
     reaches an action. `lhsm` and `backup` stay proven on the stand-in
     only (6e, 6f), which is enough to ship (question 7, decided: the
     release notes say so).
   - *Guards (fail closed).* The tripwire (`c/sqllog.c`, loaded into
     every engine run): in `dryrun`, any call that would change anything
     below the filesystem's root aborts the engine; in `sandbox` and
     `daemon`, changes are let through only strictly below each side's
     tree (`LL_TRIPWIRE_ALLOW`: never the tree itself, never through
     `..`). The kit writes only databases named `<prefix>_*` that it made
     (recorded in `<prefix>_meta`), never the production one's name; it
     uses the sandbox only when absent or marked as its own, directly in
     the filesystem's root, on the same device. A side's database holds
     only what the partial scan of its tree found, and the generated
     policies are scoped to that tree. On the first unexpected result a
     phase stops and reports; it never retries or improvises.
   - *Reports.* Each phase writes a directory and a tarball: a summary
     (PASS, EXPECT, SKIP, DIFF per comparison), the diffs, and scrubbed
     copies of the engines' configurations and logs (the raw ones stay
     in the work directory on the node). Scrubbed: the filesystem's path
     and fsname, the MGS NIDs, host names, the database server and names,
     user and group names, and each component of a path outside the
     sandbox (hashed with a salt kept on the node, with a map back), so
     a report can be attached to an issue as it is, after the maintainer
     has read it. A GitHub issue template ("6h node report") gives
     reports one shape.
   - *Found while building it, on the stand-in:* after `common.move`, C
     and Rust alike keep the entry's old name in NAMES next to the new
     one until the next scan (Lustre builds), so a later run may report
     either path; the kit rescans after the move. Not changed: the
     behaviour is C's.
9. **6i, ship.** The Rust `lamplighter` replaces the C binary in 1.4.0,
   with the other C programs (stage 7, `doc/RUST-PLAN.md`), without a
   soak before the release (question 5, decided): 6h runs on the test
   node's 1.4.0, and what it finds ships as 1.4.x. What 6i adds: the
   database schema's creation and upgrade (the test daemon only opens an
   existing one) and `--alter-db`; the options the test daemon lacks
   (`--test-syntax`, `--version`, `--help`, `--defaults`, `--template`,
   and Robinhood's older ones: `--purge`, `--migrate`, `--release`,
   `--archive`, `--hsm-remove`, `--rmdir` and their `-fs`, `-ost`,
   `-user`, `-group`, `-class`, `-file` forms, `--read-log`,
   `--handle-events`, `--diff`), each compared with C; the daemon built
   as a binary and installed in place of C's, with the modules
   (`librbh_mod_*`) gone (built in); shook refused with a message. From
   1.4.0 the node kit runs a C reference unpacked from the 1.3.4 package
   (`c_engine`, `c_libdir`), since the node's installed engine is then
   Rust. **Done: released as 1.4.0.**

## How a run that changes files is compared

Stage 5 compared two engines on one tree, in lockstep, because they only
read it. A policy run changes the tree, so each side gets its own copy:
`policytest.py` builds the same tree twice (names, sizes, modes, owners,
and times set explicitly), scans each copy into its own database with the
C engine (proven equal in stage 5), then runs each side's policy run on
its copy. Entry ids differ between the copies (inodes, FIDs), so
everything is compared by path:

- **the tree after the run**: every entry's path, type, size, mode,
  owner, times and link count (`find -printf`), and file contents by
  checksum;
- **the database after the run**: `ENTRIES` joined to `NAMES` by path,
  `SOFT_RM`, `VARS` (times normalized), ids left out;
- **the operations each side performed**: a shim logs every modifying
  call (path, operation, result) during the run; the two sets must be
  equal: the same deletions, nothing more;
- **the logs and the report file**, ids replaced by paths.

The cases include the adversarial ones, run on both sides by a test hook
between the selection of an entry and its action: the file replaced by
another under the same name (a rename over it), a parent directory
swapped for a symlink, the entry moved out of the policy's scope, a hard
link removed, a file on another filesystem mounted inside the tree. Where
C acts on the wrong entry, that is a C bug: the Rust action must not, and
the case states the correct result (`fixed`).

## Safety rules for the Rust actions

Beyond C's behaviour, kept and tested:

- **Act on the entry that was checked, not on a name.** The Rust
  `unlink` and `rmdir` open the parent directory, check the target's
  identity there (`fstatat`: inode and device on POSIX, FID on Lustre)
  against the entry being acted on, and remove it relative to that
  directory (`unlinkat`). A target whose identity changed is skipped and
  invalidated, as C does when its own check fails. This narrows C's
  window to the kernel's own; it changes no result C gets right.
- **Dry-run never reaches an action function**: one code path decides
  it, and the tripwire tests prove it.
- **Fail closed**: an unresolved user or group stops the configuration
  (already the rule, stage 2a); an entry whose path cannot be checked is
  skipped, never acted on by guess.
- **No new way to delete**: the actions are C's actions, with C's
  parameters; nothing is added to the configuration. The Policy
  Editor's two-person confirmation (`doc/policy-editor.md`, "Who
  approves") stays where it is: no policy file reaches the engine
  without it, whichever engine runs it.

## Decisions and open questions

**Decided 2026-12-08 (maintainer):** 1. the order and the gate, as
proposed (6f starts after the maintainer's review of 6c to 6e and of
6f's test list); 2. `alerter.alert` keeps the status and C's alert file
line, and never sends mail (`alert_mail` is not used by the Rust
action); 3. `shook` is not ported: a configuration that names it is
refused with a clear message; 6. the identity check before `unlink`
and `rmdir` is a C bug fixed.

**Decided 2026-12-09 (maintainer):** 4. no stage 7 after this one:
`lamplighter-diff`, `-undelete` and `-rebind` are ported for 1.4.0 too,
with `lhsmtool_cmd` (untested: the release notes say so) and the
recovery tools; 1.4.0 has no C code. 5. no soak before the release: the
node kit (6h) runs on the test node's 1.4.0, and its findings ship as
1.4.x point releases.

**Decided 2026-12-09 (maintainer):** 7. `lhsm` and `backup` ship with
the rest, on their proof side by side with C on the stand-in (option
(a)); the release notes of the release that ships the Rust daemon say
that their actions are untested against a real HSM, and ask sites with
one to report what they find as GitHub issues.

The questions as they were put:

1. **The order and the gate.** Sub-stages 6a to 6i as above, with 6f
   (deleting actions) starting only after you have reviewed 6c to 6e and
   6f's test list. Agreed?
2. **`alerter.alert`.** C's action raises an entry alert (the alert file,
   and mail when `alert_mail` is set). The project's rule is that
   Lamplighter raises no system alerts; the shipped alert policies are
   classifiers. Options: (a) port it as C has it; (b) keep the status
   classification and the alert file line, no mail; (c) keep only the
   status. Recommended: (b).
3. **`shook`.** Robinhood's shook status manager and its actions serve a
   CEA-specific HSM front end that Lamplighter does not ship tests for.
   Recommended: not ported; a configuration that names it is refused
   with a clear message (as the test daemon does today).
4. **The other C programs.** `lamplighter-diff`, `lamplighter-undelete`
   and `lamplighter-rebind` are separate programs on the same libraries.
   Recommended: a stage 7 after this one; until then they stay C (they
   never run inside the daemon, so the "no mix in one daemon" rule
   holds), and the C sources leave `master` only after stage 7.
5. **The soak before shipping.** Recommended: the Rust daemon runs on the
   test node in place of the C one (scan, changelogs, and the site's
   real policies) for two weeks, with the C daemon's dry runs on a copy
   of the database compared daily; then a release that replaces the
   binary, with the C one still installable as a fallback for one
   release.
6. **The unlink window.** The Rust `unlink`/`rmdir` check identity at
   the parent directory before removing (above). It is stricter than C
   (it can skip an entry C would remove, when that entry was replaced
   between the check and the action) and needs no configuration.
   Agreed that this counts as a C bug fixed, not a behaviour change?
7. **`lhsm` and `backup` without a real HSM** (added 2026-12-09). The
   test filesystem has no HSM, so their actions (archive, release,
   removal of deleted entries' copies) are proven only side by side with
   C on the stand-in (c/fakelustre.c), never against a copytool. Options:
   (a) ship them with the rest, on the stand-in's proof; (b) ship the
   Rust daemon refusing configurations that name them (as shook), until
   a site with an HSM has run the kit's tests; (c) keep the C daemon for
   HSM sites only. Recommended: (b), with a clear message, since an HSM
   site can keep the C daemon meanwhile. (Decided: (a), above.)
