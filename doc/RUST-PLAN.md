# Moving Lamplighter's engine to Rust

Lamplighter's engine is Robinhood 3.2.0's C code, about 75,000 lines.
It is moving to Rust **incrementally, from the outside in**: the least
risky parts first (code that only reads), the riskiest last (policy
actions that delete data). There is no big-bang rewrite.

## Why

- **Memory safety.** The engine runs as root for weeks and parses
  paths, changelog records and configuration. Rust rules out buffer
  overflows, use-after-free bugs and similar memory errors by
  construction.
- **Safer concurrency.** Robinhood's core is a multi-threaded pipeline.
  In Rust, most data races are compile errors, which makes it safe to
  raise concurrency later.
- **Maintainability.** Modern tooling, tests, and a language new
  contributors want to work in.

A straight translation runs at about C speed. Any performance gains
come from redesign that Rust makes less risky.

## Rules (decided 2026-11-28)

- **Prove it, then replace it.** Each Rust piece runs side by side with
  the C code it replaces, on the same input, and must give the same
  output. The C reference is built from a release tag, so it stays
  fixed and reproducible: `v1.0.0` for the configuration and the tools
  (stages 1 to 4, whose C sources left `master` after it), `v1.2.0` for
  the engine (stage 5 on: the list manager's writes, the scan, the
  pipeline and the changelog reader), so that the engine is proven
  against the fixes from the first real-Lustre runs (MDT migrations,
  changelog clears), not against the bugs they fixed. **Decided
  2026-12-07 (maintainer).**
- **C's bugs are fixed, not copied** (decided 2026-12-07, maintainer).
  Where C's behaviour is defined but wrong, the Rust code does what is
  correct, and the side-by-side case states the correct result instead of
  C's (`fixed`, with `expect` or `fix_ref`, in `difftest.py` and
  `scantest.py`); everything else is still compared
  with C. What existing sites rely on is not a bug and stays: the
  configuration's syntax and meaning (for example `and` and `or` without
  precedence), output formats, the database schema. The C engine itself
  is not patched: the fixes reach sites when the Rust binary replaces the
  C one. Each fix is listed under "C bugs fixed in the Rust code" below.
- **The Rust binary simply replaces the C one** once its comparison
  tests pass. The C source can then leave `master`; it stays in the
  history and at `v1.0.0`.
- **Compatibility stays absolute.** The database schema, configuration
  syntax, command names and options, and output formats are unchanged
  (`doc/COMPATIBILITY.md`, `doc/NAMING.md`).
- **One feature branch per stage**, merged to `master` only when that
  stage's comparison tests pass. This is the exception to committing
  straight to `master`.
- **Licence:** Rust code translated from Robinhood is a derived work and
  stays under CeCILL-C, like the engine. Crates must be compatible: MIT,
  Apache-2.0, BSD and the like.
- **Toolchain:** Rocky Linux / RHEL 9's own `rust-toolset`. Crates are
  vendored into the source RPM, so `dnf builddep` followed by
  `rpmbuild --rebuild` works on a build host without internet access.

## Stages

| Stage | Branch | What | Risk | Status |
|---|---|---|---|---|
| 0 | `rust/0-foundations` | Cargo workspace, build and RPM integration (vendored crates), crate licence check, the side-by-side test harness (C reference from `v1.0.0`) | none: no shipped behaviour changes | done (merged) |
| 1 | `rust/1-config` | The configuration parser (Robinhood syntax), proven against every test configuration and template, then fuzzed | reads text only | done (merged); see below |
| 2a | `rust/2-lux-du` | The configuration-loading layer every tool loads (General, Log, ListManager, update parameters, fileclasses and policy definitions, status managers), proven identical to C | reads text only | done (merged) |
| 2b | `rust/2-lux-du` | `lux-du` in Rust on that layer, replacing the C binary in both packages | reads the database only | done (merged): the Rust `lux-du` replaces the C one |
| 3 | `rust/3-lux-find` | `lux-find` (filters, output formats) | reads the database only | done (merged): the Rust `lux-find` replaces the C one |
| 3L | `rust/3l-lustre` | The Lustre parts of `lux-du` and `lux-find` (FIDs, stripes, pools, project ids), compared with the C Lustre build without a Lustre filesystem (see below) | reads the database only | done (merged); not yet run on a real Lustre |
| 4 | `rust/4-report` | `lamplighter-report` (`lux-report` since 1.3.0) | reads the database (writes the maintenance variable when asked) | done (merged): the Rust `lamplighter-report` replaces the C one |
| 5 | `rust/5-scan` | The scanner and the entry pipeline (POSIX first), then the changelog reader; proven, not shipped (see below) | writes the database | in progress (resumed 2026-12-07): 5a done; 5b done on POSIX (the SIGHUP reload included); 5c: the Lustre scan, the changelog configuration, the changelog reader, and the lhsm and backup status managers on the stand-in, then the scan and the changelog reader on the test node's Lustre 2.17; 5d: the daemon mode (2026-12-08). Merged to `master` unfinished for 1.1 (test programs only) |
| 6 | `rust/6-policies` | Policy runs and their actions: design in `doc/RUST-POLICY-RUNS.md` (by harm: configuration, triggers, dry-run selection, then actions that change no data, copy, delete; then the daemon, the test node, shipping) | deletes data | in progress: design agreed (2026-12-08); 6a, the run configuration, 6b, the triggers, 6c, the dry-run selection, and 6d, the actions that change no data, done (2026-12-08); 6e, the actions that copy (the built-in copies, the `backup` and `lhsm` archives, the checks of outstanding actions), done (2026-12-08); 6f, the actions that delete, done (2026-12-08); 6g, the daemon, done (2026-12-09); merged for 1.3.4 (test programs); 6i continues on `rust/7-replace-c`; 6h, the test node, after 1.4.0 |
| 7 | `rust/7-replace-c` | **1.4.0: all of the C code replaced** (the maintainer's decision, 2026-12-09): 6i (the Rust daemon in place of C's: the database schema's creation and upgrade, `--alter-db`, the remaining options, packaging), `lamplighter-diff`, `lamplighter-undelete`, `lamplighter-rebind`, `lhsmtool_cmd` (ported untested: no HSM, and the stand-in has no copytool protocol); the recovery tools (`read_lovea`, `set_lovea`, `gen_lov_objid`, `ost_fids_remap`) are not ported: configure built them only without `lustre/lustreapi.h`, which every Lustre since 2.4 has, so no supported build had them; then the C sources leave `master` (the references build from tags) | deletes data | done (2026-12-09): every program is Rust, the C sources are gone; the test node (6h) runs on 1.4.0 |

**Target for 1.1 (met):** stages 0 to 2, and stages 3, 3L and 4 as well.

**Resumed (2026-12-07):** `master` (1.2.0, and the `lux-report` rename
for 1.3.0) is merged into `rust/5-scan`, the engine's reference is now
v1.2.0 (see the rules), and `rust-test` is green. 5b.6 is done (step 3,
the log streams, also fixes the shipped `lux-report`, which logged to
stderr where the C `lamplighter-report` wrote to the configured
`log_file`), so 5b is done on POSIX. Next: the Lustre parts of stage 5
(GET_FID, the backup and lhsm status managers' scan-time code, then 5c,
the changelog reader), on the Lustre stand-in first (`fakelustre.c`,
`chglogtest.py`), then on the test node.

Stages 5 and later need a real Lustre test system (not a production
site), and a review by the maintainer of anything that deletes data.

**Decided 2026-11-28 for stage 2:**
- `lux-du` turned out to load and validate the whole common
  configuration layer, as every C tool does. That layer is ported first
  (2a), once, for every later tool.
- **The Rust `lux-du` ships in both packages.** Its Lustre-specific parts
  (FID arguments through liblustreapi, Lustre filesystem keys) mirror
  the C code but **are tested only on POSIX until a Lustre system is
  available**. Release notes must say so.

**Decided 2026-11-28 for stage 2a (status managers):**
- **The Rust tools know the engine modules from built-in tables.** Each C
  module's status manager (name, flags, statuses, attributes, implemented
  actions) and action names are translated into Rust; the Rust tools never
  dlopen `librbh_mod_*.so` or run C code. They still look for each module
  file where the dynamic loader would, so a module that is not installed
  fails with C's messages. A third-party module that the C daemon could
  load is reported as unsupported by the Rust tools.
- Stage 2a is done in four steps: 2a.1 the configuration access layer,
  2a.2 the General, Log, update and ListManager modules, 2a.3 the module
  tables, boolean expressions and policy definitions, 2a.4 fileclasses,
  policy rules and the status managers' own configuration blocks. The
  order is forced by the C code: fileclass expressions can name status
  manager attributes (`lhsm.status`), and status managers are created by
  the policy definitions.

**Decided 2026-11-30 for stage 2b on (database access):**
- **The Rust tools use libmariadb (MariaDB Connector/C) through a small
  hand-written binding**, the same system library and the same calls as
  the C list manager (about 15 functions). Connections, sockets, TLS and
  error messages are then identical, and no client crate is vendored.
  Like libc and GLib, it is a system library, not engine code.
- **Lamplighter requires a MySQL or MariaDB database** (decided
  2026-11-30; MariaDB is what the target sites run and what Lamplighter is
  tested on). SQLite is not supported: it does not scale to the target
  sites, and configure already builds only the MySQL/MariaDB backend
  (Robinhood had deprecated SQLite). The Rust list manager has no SQLite
  code. The compatibility promise is scoped the same way
  (doc/COMPATIBILITY.md).
- Stage 2b is done in two steps: 2b.1 the list manager layer `lux-du`
  needs (connection, schema and filesystem checks, variables, report
  queries, entry reads, the directory walk), 2b.2 `lux-du` itself. The
  side-by-side tests also compare the SQL each side sends, logged by a
  preload shim on libmariadb's query function.

**Decided 2026-12-02 (maintainer): stage 5 merged to `master` before it
is complete,** as a deliberate exception to the rule that a stage merges
once its side-by-side tests pass. It is safe because stage 5 installs
nothing: the Rust engine is built only as test programs (crate examples),
and no package or `Makefile.am` changed. The merge did touch code the
shipped tools share (the configuration loader's module list, the
duration formatter's home, command substitution without an entry), so
the side-by-side tests of stages 1 to 4 are rerun before 1.1.0 is
tagged. Work on stage 5 continues on `rust/5-scan`.

**Decided 2026-12-01 for stage 5 (maintainer): prove now, ship later.**
The scanner, the entry pipeline and the changelog reader are not tools of
their own: they run inside the `lamplighter` daemon, next to the policy
runs, which stay in C until the last stage. They are built in Rust as a
test-only binary and proven identical to C, but nothing changes for users
until the whole daemon is Rust. No second way to scan, and no mix of the
two engines inside one daemon.

Stage 5 is done in three steps:
- **5a, the list manager's writes:** inserting and updating entries and
  their names (one by one and in batches), removing entries (and moving
  them to `SOFT_RM`), the variables a scan records, transactions and
  retries. Compared like stage 2b: the same calls in the same order send
  the same SQL. The harness (`c/wrtest.c` and the Rust `wrtest`) runs a
  list of writes on both sides and compares return codes, logs, SQL and
  the tables left, under each `commit_behavior` (`cases/stage5a.toml`).
  Done: single and batched inserts and upserts, updates, removal of one
  entry (and of one hard link), commits, removals by filter, soft removal
  to `SOFT_RM` (one entry, or by filter), attribute merging, the
  variables (`VARS`) and tags (`TAG_<name>` tables, which
  `lamplighter-diff` uses). The retries after a lost connection or a
  deadlock are translated but not compared: the cases cannot provoke
  them. Next: 5b.
- **5b, the scanner and the pipeline, POSIX:** the directory walk, the
  pipeline stages (ids, database and filesystem attributes, fileclass and
  status, database update, removal of entries no longer seen), and the
  status managers' scan-time code (built-in, as in stage 2a). Threads
  make the order of SQL statements vary, so a scan is compared by its
  result: the database after a scan of the same tree, table by table,
  with the clock fixed (`LL_FAKE_TIME`), plus the logs, sorted.
  The harness (`scantest.py`, `scan-cases/`) is done: scans of `/data`
  and of a tree changed between rescans (removals, renames, moves, hard
  links, type and mode changes, odd names, a partial scan, `--no-gc`)
  compare equal when the reference runs against itself, run after run.
  Two things had to be normalized or fixed for that: timing (durations,
  ms per entry, the statistics' timing columns), and the access times of
  directories and symlinks, which the first scan's reads update under
  `relatime` (the harness sets them a day ahead).
  Steps: 5b.1 the harness (done); 5b.2 the configuration of the scanner
  and the pipeline, the `FS_Scan` and `EntryProcessor` modules (done:
  compared like stage 2a, on edge cases, the test suite and templates,
  and by fuzzing); 5b.3 a test-only Rust engine: the walk and the
  pipeline, one thread; 5b.4 the status managers' scan-time code; 5b.5
  threads. 5b.3 so far: the list manager's counters, ListMgr_Exists and
  ListMgr_EntryCount (compared with wrtest), and the pipeline's matching:
  every kind of condition (paths and trees, extended attributes, status
  manager attributes, the tolerant mode that lets a missing attribute
  "could match"), match_classes and add_matching_scopes_mask, compared
  with wrtest on attribute sets built to reach each condition. Then the
  engine (crate lamplighter-engine, run by a test-only example): the walk
  and the pipeline stages on one thread, DB_APPLY batching consecutive
  compatible operations (and, as C's id constraints do, applying a batch
  before an operation on an id it holds: a hard link's second name is
  then an update), the scan variables and the statistics. Identical to C
  on the first scan of /data, a rescan, and six scans of a changing tree;
  then on scans with other settings (a case can change the
  configuration: `replace`): ignore rules, fake mtimes, a path longer
  than PATH_MAX, batches of one, scan_only directories, numeric owners,
  atime-only access times, periodic fileclass updates, and no fileclass
  matching. Logs are compared at the default level: above it, the C
  engine logs its threads (signal handler, statistics thread, how many
  pipeline threads were still running at the flush), with counts that
  vary between runs; they come with the threads (5b.5). A line longer
  than C's 2048 bytes is cut where its prefix (process and thread ids)
  makes it end, so cut lines are compared at a fixed length.
  5b.4 (done, POSIX): modeguard's get_status (set and clear masks, the
  default masks, an invalid mask, which C reads up to the bad digit, a
  scope on files), identical to C over scans, rescans and a partial
  scan; and the scan completion command (after a complete scan, partial
  ones included: the global placeholders, the entry ones refused with
  C's messages, error lines logged at EVENT, a command that fails or
  does not exist). The other status managers with scan-time code,
  backup and lhsm, exist only in builds that address entries by FID
  (configure builds backup, HSM_LITE, only with FIDs; its non-FID branch
  does not even compile), so they wait for the Lustre stage with GET_FID;
  the engine and its example are POSIX-only until then (a FID build
  leaves the modules out, and the example exits 95). How much DB_APPLY
  batches is normalized like the other statistics: C applies an
  operation as soon as it reaches DB_APPLY, unless others are already
  waiting there, so its batches depend on its threads' timing (the one
  engine thread batches whatever comes in a row).
  5b.5 so far: the entry processor's threads (entry_proc_impl.c): the
  operations go through the stages in order, worked on by `nb_threads`
  workers with a connection each, under C's rules (sequential and
  parallel stages and their thread limits, the id and parent/name
  constraints at GET_INFO_DB, DB_APPLY's batches of the consecutive
  compatible operations waiting there, `max_pending_operations`); one
  mutex holds the stages, where C locks each. Compared on trees with
  many hard links and names reused between scans, with one pending
  operation and 16 workers, one worker, and 32 workers with big
  batches: identical to C, run after run, and a mutant that ignores the
  id constraints is caught. Then the scan's threads (fs_scan.c):
  `nb_threads_scan` threads take directories (tasks) deepest first; a
  directory is opened from its parent's descriptor, which stays open
  until its subdirectories are done; a task ends once its subdirectories'
  tasks have, and the root's end ends the scan (C's task tree). Compared
  with 32 scan threads on a wide tree 60 levels deep (rescan, partial
  scan) and one thread with scan_only directories: identical, run after
  run; a mutant that ends tasks before their subdirectories is caught.
  A first scan of /data (24,513 entries, 4 + 4 threads) takes as long
  as C's (1.8 to 1.9 s, against 1.9 to 2.1 s). Then the daemon's own
  threads (rbh_daemon.c), detached as in C: the signal handler (SIGTERM
  and SIGINT stop the scan threads, record the scan as aborted, drop the
  pipeline's waiting operations and exit with 128 + the signal; SIGUSR1
  dumps the statistics) and the statistics thread (a dump every
  stats_interval); a termination signal also stops the list manager's
  retries. Compared at the DEBUG and VERB levels, and with signals sent
  during a scan of /data: identical (49 of 49 steps).
  5b.6, the configuration reload on SIGHUP (rbh_cfg_reload, each
  module's reload rules), in steps (decided 2026-12-02): (1) the re-read
  and every module's messages, (2) the values that change applied to the
  running threads, (3) a new log file, (4) the ignore rules and the
  modeguard masks. Compared with a new kind of step (`reload`): during a
  slow scan the configuration file is changed, SIGHUP is sent, and the
  reload's log lines are compared (`scan-cases/stage5b-reload.toml`).
  Step 1 (done): the file is read again, module by module as at start-up
  (a module that fails is reported and skipped, a file that does not
  parse changes nothing), and each module's rule reports what changed:
  updated, or "changed in config file, but cannot be modified
  dynamically". The log state (level, process and host names) is now
  shared by every thread, as C's log_config is, so a new level applies at
  once, to the rest of the reload too. Identical to C on 8 cases, and the
  reference against itself, run after run. Two C behaviours to keep:
  log_cfg_reload takes the log file's lock twice (the second fails, and
  the signal thread's next line releases it: nothing hangs), and a new
  log file is only announced: C switches to it at its next check of the
  file names (every 300 s, regular files only). A policy added by a
  reload is read into a copy of the status manager instances: C would
  add an instance to the running program, with no column for it in the
  database; not compared.
  Step 2 (done): the values a reload changes reach the running threads,
  which read them each time as C's do from its module globals (the scan
  intervals and `stay_in_fs`, atime-only access times, fake mtime
  detection, fileclass matching and the fileclass update policy,
  `max_batch_size`, the database retry intervals, the statistics
  interval). Compared two ways: new scan intervals, then a statistics
  dump that computes the scan interval from them; and whole scans run
  with the new values, the reload done while the engine waits for the
  database (a step's `open_db`: the harness holds the database port
  closed through the first connection's retries, then opens it). The
  scans' results are compared by queries without timestamps. Identical
  to C, and a candidate that ignores the new values fails 4 of the 5
  steps (fileclass matching, atime-only access times, fake mtimes, the
  scan intervals). Not shown by a scan, so not compared beyond their
  messages: the fileclass update policy (C matches every entry during a
  scan whatever it is), `max_batch_size` (how much is batched is
  timing), `stay_in_fs` (it needs a mount inside the tree), and the
  retry intervals (they apply after a connection is lost).
  Step 3 (done): the log streams (rbh_logs.c), which the Rust code did
  not have: every line went to stderr, as before InitializeLogs.
  InitializeLogs now opens the log, the report, the alerts and (changelog
  builds) the changelog dump, each stdout, stderr, syslog or a file;
  lines carry the program and host names; files are buffered and flushed
  as C's stdio files are (at exit too); stdout is one buffer with the
  tools' output; and every 300 s of time() a file whose name is gone or
  names another inode is opened again, which is also how a reloaded
  `log_file` takes effect. The daemon's `-L` and its rule for a terminal
  (log to stderr) came with it. The tools use it too: `lux-report` now
  logs where the configuration says, as C's `lamplighter-report` does
  (1.1.0 to 1.3.0 logged to stderr), and `lux-du` and `lux-find` set the
  log, report and alert files to stderr first, as C does. Compared on the
  tools (`cases/logs.toml`, 11 cases: files, levels, the program and host
  names, stdout with a report, a file that cannot be opened, CRIT lines
  before exit, syslog through c/sqllog.c) and on scans
  (`scan-cases/stage5b-logs.toml`: logging to files, `-L`, a log file
  renamed while the daemon runs, with and without a new file in its
  place, and a reload that names a new file; the clock moved 301 s with
  c/sqllog.c's `LL_TIME_OFFSET_FILE`). Identical to C, 84 of 84 runs; a
  candidate that never checks the file names fails the 3 cases that need
  it, and one whose reload does not pass the new name on fails the
  reload case.
  Step 4 (done): the ignore rules and modeguard's masks. update_ignore
  compares the new rules with the current ones: another number of rules
  cancels the update, a rule whose structure changed (node types,
  boolean or comparison operators, criteria) skips it, and otherwise each
  rule's values are updated in place (sizes, depths, dircounts,
  durations, types), with C's messages; names, paths, trees, fileclasses,
  owners, groups and xattrs are reported as not modifiable and keep their
  values. Modeguard takes its new masks whole and logs nothing. The scan
  threads read the rules, and the pipeline the masks, as the reload left
  them. Compared on 8 cases reloading before a scan (a size; depths,
  durations and types; a name with a size in one rule; a rule added; an
  operator changed; an owner, a tree and an xattr; nlink, below; the
  masks), by what the scan wrote and the reload's lines: identical to C,
  and a candidate whose scan keeps the old rules fails 3 of them, one
  whose pipeline keeps the old masks fails the masks case.
  5b is done on POSIX: what remains of
  stage 5 needs Lustre (the backup and lhsm status managers, GET_FID, the
  changelog reader).
- **5c, the changelog reader:** needs a real Lustre filesystem (decided
  2026-12-01, stage 3L). Until then, only what the stand-in can drive.
  Since 1.1.1 the stand-in (`c/fakelustre.c`) replays changelog records
  from a file, gives migrated entries new FIDs, and serves `.lustre/fid`
  paths and the link EA; `chglogtest.py` uses it to test the C daemon's
  handling of migrations (MIGRT), and the Rust reader can be compared
  with C on the same records.
- **5c.1, the Lustre scan (2026-12-08, in progress):** the Lustre build
  of the Rust engine scans by FID (from each entry's descriptor, else the
  pipeline's GET_FID; directories by path), leaves `.lustre` out, reads
  layouts (the directory's `IOC_MDC_GETFILESTRIPE` during the scan, by
  path in the pipeline; v1, v3 and composite layouts, the last
  initialised component kept, as C does), writes them to `STRIPE_INFO`
  and `STRIPE_ITEMS`, checks them by generation at each rescan, and gets
  Lustre project ids. The stand-in now gives layouts per file
  (`$LL_FAKE_STRIPES`, built with Lustre's own structures, so the Rust
  offsets are checked against the headers) and resolves
  `.lustre/fid/<FID>/<name>` and `readlink`. `scantest.py --lustre`
  compares the Lustre builds of both engines (`scan-cases-lustre/`,
  reference v1.2.0): identical, or the correct result for two C bugs
  (below). Next: the changelog reader.
- **5c.2a, the ChangeLog configuration (2026-12-08):** the `ChangeLog`
  block (the MDTs and their reader ids, the batching and commit
  parameters) and what a reload logs. Compared with the Lustre build's C
  modules (`cfgload`, v1.0.0, whose `chglog_reader_config.c` is v1.2.0's)
  on 26 edge cases and every template and test configuration, and fuzzed
  (30,000 mutants): identical, or the correct result for one C bug
  (below).
- **5c.2b, the changelog reader and its records in the pipeline
  (2026-12-08):** one reader thread per MDT (`--readlog[=<index>]
  --once` in the test daemon), with C's queue: records held for
  `queue_max_age`, duplicates dropped, renames split into an UNLINK of
  the target and a RENAME, acknowledgements batched and stored in
  `VARS` (`CL_*`). In the pipeline, a record decides what is read from
  the database and the filesystem (by FID), the removal of a name or of
  the entry, the move of a migrated entry to its new FID with its rows
  and its children's names, and the status managers' changelog
  callbacks (modeguard's; lhsm's and backup's come with their status
  managers, step 4). Tested two ways: `scantest.py --lustre` steps with
  a `changelog` (records the stand-in replays, made from the tree's FIDs
  before and after the step's change; creations, hard and symbolic
  links, attribute changes, removals, renames over a file; at MAJOR and
  at DEBUG, where every record and decision is logged) against C v1.2.0:
  identical, databases, logs and clears, or the correct result for two C
  bugs (below); and `chglogtest.py --cand` (the migrations, checked by
  their result): all 22 steps correct, and all fail with a reader that
  does nothing. The stand-in gained project ids (`$LL_FAKE_PROJIDS`).
- **5c.3a, the Lustre/HSM status manager (2026-12-08):** lhsm's status
  (from `llapi_hsm_state_get`: new, modified, archiving, retrieving,
  synchro, released; the archive id, `no_archive`, `no_release`, and the
  UUID from its xattr), its changelog callback (CREATE, HSM events,
  writes, last unlinks: SOFT_RM when Lustre says the archive has a copy)
  and its soft-removal filter, `smi_init_all`, and C's brief
  `print_attrs` (the SoftRemove DEBUG line). The stand-in gives HSM
  states (`$LL_FAKE_HSM`) at the `LL_IOC_HSM_STATE_GET` ioctl: C
  `dlopen()`s its modules with `RTLD_DEEPBIND`, so lhsm's calls reach
  liblustreapi and libc directly, past the preloaded functions; the
  case makes the `.lustre/fid/<FID>` paths real (hard links) for the
  UUID's `lgetxattr`. `scan-cases-lustre/stage5c-lhsm.toml`, at DEBUG
  (statuses at a scan, ten kinds of records, unlinks into SOFT_RM, a
  rescan): identical to C v1.2.0, or the correct result for the
  uninitialised status mask (5c.2b).
- **5c.3b, the backup status manager (2026-12-08):** backup (without
  shook, built with Lustre and FIDs as configure does): the status from
  the entry's copy in a POSIX backend (`<root>/<path>__<FID>`, compressed
  or not; files by mtime and size, symlinks by target; a running
  transfer; a copy of the wrong type moved to `.orphans`), its changelog
  callback and soft-removal filter, and its init (`check_fs_info` on the
  backend, now a function of its own). `stage5c-backup.toml`: each side
  has its own backend (the status changes it), on a tmpfs, since the
  stand-in reports the tree's mount as Lustre; identical to C v1.2.0, or
  the correct result for the uninitialised status mask. C's backup
  module reads libc's clock, not the test's (`RTLD_DEEPBIND`), so how
  long ago a transfer was active is normalized (scantest's
  `log_replace`), and no case times a transfer out (its age counts the
  ctime, which a test cannot set back).
- **5c.4, on a real Lustre (2026-12-08):** the Lustre build of the Rust
  test daemon against the installed C 1.3.3 daemon on the test node's
  Lustre 2.17 filesystem (4 MDTs, about 4,400 entries), each into its own
  test database (the production daemon and its database untouched):
  a scan and two rescans give identical databases (17,145 rows: FIDs,
  names, layouts, modeguard statuses, accounting) and the same logs, at
  DEBUG too. Changelogs: a reader id of their own (`cl3`, registered on
  each MDT for the test, never the production reader's), three rounds of
  changes (creations, hard and symbolic links, chmods, writes, renames,
  one over a file, unlinks, directory removals): the same records, the
  same decisions, identical databases, and the same clears (C read
  without clearing, through a test shim, then Rust cleared `cl3` for
  real); one difference, a C race (below).
- **5d, the daemon (2026-12-08):** the test daemon runs as C's does
  without `--once`: the scan and the changelog readers, alone or
  together, until a signal ends it. The scan starts at once, then again
  each time the scan interval is over (or the retry delay, after an
  incomplete scan), checked every `spooler_check_interval`; a running
  scan is watched for threads that hang (`scan_op_timeout`,
  `exit_on_timeout`). The readers poll the MDTs, as C's do by default
  (`force_polling`: Lustre's follow mode is not used; measured on the
  test node, C reopens each MDT's changelog every second). On SIGTERM the
  readers stop and are waited for, the scan threads stop, the pipeline
  is ended, and the records committed are acknowledged (cl_reader_done),
  in one-shot mode too; a reload (SIGHUP) now covers the changelog
  parameters, which the test daemon could not reload (it stopped on an
  unknown module). `--detach`, `--pid-file` and the statistics loop on
  the main thread, as C's main. The values a reload changes for the
  scan (the retry delay, `scan_op_timeout`, `exit_on_timeout`,
  `spooler_check_interval`) reach the starter thread. Compared with C
  v1.2.0 on the real clock (`scan-cases/stage5d-daemon.toml`,
  `scan-cases-lustre/stage5d-daemon.toml`: a scan and its rescans, a
  SIGTERM during a scan, records that arrive while the readers run then
  a SIGTERM (the last clear is the shutdown's), a reload while reading,
  the scan and the readers together, both in one-shot mode, and a scan
  thread that hangs (c/sqllog.c's `LL_SLOW_DIR` makes a directory's first
  reading slow), with and without `exit_on_timeout`): the log lines, the
  scan variables, the database's contents and the clears are identical,
  but for the C bug below; C against itself fails only that step. Not
  compared: `--detach` and `--pid-file` (checked by hand). One divergence
  on purpose: C cancelled a hung scan thread (pthread_cancel) and started
  another; a thread cannot be cancelled safely in the middle of a
  filesystem call or holding a lock, so the Rust daemon reports it once
  per task, counts it (`LastScanTimeouts`), and leaves it to finish (so
  that scan completes, where C's was incomplete);
  `exit_on_timeout` restarts a daemon whose scan is blocked. C also
  raised an alert there: the Rust daemon does not (alerting belongs to
  Checkmk).
- **5d on the test node's Lustre (2026-12-08):** the Rust daemon against
  the installed C 1.3.3 daemon, side by side, each into its own test
  database (production untouched). Scans: both daemons with a 10 s scan
  interval for 35 s scanned four times (a first scan, three rescans on
  the interval), ended on SIGTERM alike, and left identical databases
  (17,145 rows). Changelogs: both in follow mode at DEBUG, each with a
  changelog user of its own (`cl4`, `cl5`, registered for the test),
  through three rounds of changes made while they ran and a reload:
  the same 40 records, identical databases (17,389 rows), the same last
  clears on the four MDTs at shutdown; the logs differ only by C's two
  false reload lines (the bug above, seen on Lustre too) and the
  shutdown's thread counts (timing). Next: the policy runs.

## Stage 1: how the parser was made identical

The configuration parser (`rust/crates/lamplighter-config`) translates
Robinhood's flex/Bison parser rather than reinterpreting the grammar.
That matters, because the C parser has behaviour a rewrite would miss:
- **`and` and `or` have no precedence**, and group to the right:
  `a and b or c` means `a and (b or c)`.
- **The scanner is case-insensitive** (`flex -i`): `NOT` and `%INCLUDE`
  are keywords too.
- **`$VAR/x` stays literal**, while `$VAR` alone is expanded. Kept as
  compatibility: a command such as `"echo $HOME/x"` may mean the shell's
  variable, and expanding it at load time would change what existing
  configurations do.
- **Values stop at a NUL byte.**

Two C behaviours were bugs, fixed since (2026-12-08, "C bugs fixed in the
Rust code"): a comment on the last line of a file without a final newline
was a syntax error, and values were cut at 1023 bytes.

The design:
- **The scanner** emulates flex's rule selection: longest match, ties to
  the earliest rule, and trailing context counted. It runs on the rules
  of `conf_lex.l`, in order.
- **The parser** runs Bison's algorithm on Bison's own tables, copied
  from the committed `src/cfg_parsing/conf_yacc.c` (Bison 3.0.4) by
  `rust/tools/gen_parser_tables.py`. A check keeps the copy current.
  Because it reads lookahead tokens exactly when Bison does, it gives
  each item the same line number and each error the same message.

The evidence (`devenv.sh rust-test`):
- A C `cfgdump`, linked with the v1.0.0 parser, and the Rust one print
  every name, ID, value, argument, expression and line number,
  `rh_config_Print`'s output, the error message, warnings and exit code.
- They are identical on all 151 test-suite configurations, the 17
  template files, 39 hand-written edge cases and their 17 include
  files, plus the two development configurations, a missing file and a
  directory: 228 comparisons.
- Differential fuzzing compared them on 200,000 mutated configurations:
  byte edits, grammar tokens, splices, and nesting at the parser's
  10,000-entry stack limit. There were no differences. `rust-test` runs
  10,000 mutants each time; `FUZZ_ITERATIONS` raises that.

Stage 1 replaces no binary: the parser is a library, used from stage 2
by the Rust tools.

## Stage 2a: C behaviour kept on purpose

None left: the five entries this section had were bugs, fixed since
(2026-12-08, "C bugs fixed in the Rust code").

## Stage 2b: C behaviour kept on purpose

- **The read-only tools write two variables.** Before its queries,
  `lux-du` checks (CheckLastFS) that the filesystem path and root id
  recorded in `VARS` are this configuration's, and records them when they
  are missing. That is metadata about the filesystem, never entry data,
  and it is what the C tools do.
- **The report-only schema checks change nothing.** ListMgr_Init in
  report-only mode only warns about what `lamplighter --alter-db` would
  change; the Rust list manager has no code that alters the schema.
- **An `ENUM` column's values are not compared.** Not a bug: the type
  check strips the parenthesized part of `INT(...)` and `ENUM(...)` on
  purpose. Its offset of 3 is right for `INT(` only, so both ENUM types
  become `enu` instead of `ENUM`: the same answer.
- **Lustre builds** also check the `STRIPE_INFO` and `STRIPE_ITEMS` tables
  (stage 3L).

## Stage 3: C behaviour kept on purpose

- **Lustre builds** have `-ost`, `-pool`, `-projid`, `-lsost`, `%Ro` and
  `%Rp`, and FID arguments resolved to paths (stage 3L). In a POSIX build
  `%Ro` and `%Rp` print nothing, as in a POSIX C build.

## Stage 4: C behaviour kept on purpose

- **The changelog statistics** of `--activity` (Lustre builds) name the
  record types of Lustre 2.17, which the C reference is built against; C
  built against another Lustre version would list that version's types.

## Stage 4: undefined behaviour in the C code

- **`-u`, `-g`, `--dump-user`, `--dump-group` with an unknown name and
  `uid_gid_as_numbers`**: as in the configuration (stage 2a), C does not
  check getpwnam_r's "not found" and uses an uninitialised id. The Rust
  code reports `couldn't resolve uid for user '...'` and skips the report,
  as C intends.
- **`--top-dirs` sorted by child count** returns, among directories with
  the same count, whichever MariaDB returns first: C is not stable from
  one run to the next. The comparison cases use a database copy where the
  top counts are unique.

## Stage 5a: C behaviour kept on purpose

- **Soft removals take the clock from `time()`** when no removal time is
  given; the cases fix it (`LL_FAKE_TIME`).

## Stage 5b: C behaviour kept on purpose

- **The daemon's sleeps count seconds of `time()`** (rh_sleep): under
  the side-by-side tests' fixed clock, C's signal and statistics threads
  never wake, and the Rust ones do the same; the signal cases run on the
  real clock and compare what does not depend on timing (exit code,
  chosen log lines, the scan status).
- **What the threads' timing decides** is left out of the comparison:
  how many "Waiting for entry processor pipeline flush" lines the flush
  logs, and whether a worker's "Pipeline worker thread #n terminated"
  line comes out before the process exits (it logs after telling the
  flush it is done, in C and in Rust).

- **`lux-du` and `lux-find` set the log, report and alert files to
  stderr**, not `changelogs_file`: a Lustre build still opens (creates)
  that one.
- **Syslog lines are neither cut nor cleaned**: C hands the format and
  its arguments to vsyslog, with the tag in front; only lines written to
  a file or a terminal are cut at 2048 bytes and cleaned.
- **The text of an updated rule** is BoolExpr2str's: `name  =~  "*.tmp"`
  with op2str's spaces around `=~`, cut at 2047 bytes.

## C bugs fixed in the Rust code

Behaviour C defines but gets wrong, corrected in the Rust code (the rule
of 2026-12-07); each has a case that checks the correct result.

- **A command's last output line, when it has no newline, lost its last
  character** (cb_redirect_all, cb_stderr_to_log cut the last byte of
  every line, assuming it was the newline): `lux-find -exec` printed
  `noeo` for `noeol`, and a completion command's error `last` was logged
  as `las`. Now only a newline is removed. (`cases/stage3.toml`, the
  completion command cases.)
- **An ignore rule on `nlink` (or `rm_time`, `projid`, a status, a status
  manager attribute) made the daemon abort at any SIGHUP**, changed or
  not: update_boolexpr had no case for them, logged "Unsupported
  attribute" and hit RBH_BUG (abort). Now `nlink`, `rm_time` and `projid`
  update like the other numbers, and the others are reported as
  conditions that cannot change. (The reload case on nlink.)
- **`projid` conditions could not be printed** (print_condition had no
  case for them, so BoolExpr2str failed); they print as integers.
- **A boolean constant's update was logged backwards** ("Value updated:
  <new> -> <old>"); now old -> new.
- **CRIT lines were not flushed at once**: the log was flushed after
  every line of level MAJOR *or more verbose* (`level >= LVL_MAJOR`), so
  the most severe lines waited in the buffer while debug lines did not.
  Now CRIT and MAJOR lines are flushed at once, as C's comment intends.
  (A unit test in logs.rs.)
- **A reloaded `log_file` (and report, alert, changelog file) only took
  effect for a regular file, up to 5 minutes later**: C recorded the name
  and reopened a regular file at its next check of the names; a stream on
  stderr, stdout or syslog never switched, an alert or changelog file
  first set by a reload was never opened, and a reload to `stderr` from a
  file would have opened a file named `stderr`. Now the stream switches
  at the reload, to whatever the name designates. (The reload case from
  stderr to a log file.)
- **Every log line's thread number was 1** in the Rust code, where C
  numbers each thread as it first logs; now numbered as C does.
- **`lux-report --deferred-rm` listed nothing in a POSIX build**: C read
  each `SOFT_RM` key with the FID format, which a POSIX key never matches,
  so the listing stopped at the first row. POSIX keys are read as POSIX
  keys. (The `-R` cases.)
- **`lux-report --next-maintenance` after 2038 showed a date in 1963, "in
  the past"**: C read the stored time with `atoi`, which wraps. Read as a
  64-bit number, and stored without the 32-bit cast that would wrap it
  after 2106.
- **`lux-report --top-dirs --count-min` failed**: with no other filter, C
  built `SELECT (null).id FROM  LEFT JOIN ...`, which MariaDB rejects.
  The entries table is the base of the query, and ` AND ` is only written
  after another condition.
- **A failed `SOFT_RM` query logged 3 characters of MariaDB's message**
  (C passes `sizeof(1024)`, the size of an int, as the buffer size); the
  whole message is logged. (A case on a database without `SOFT_RM`.)
- **`lux-find -printf` reused one chunk while parsing**: a directive kept
  the fields it did not set from the previous one, so in
  `%RC{%d}|%TY` the `%TY` kept the strftime format `%d` and printed a
  literal `%Y` instead of the year. Each chunk starts empty.
- **`lux-find` with the root as its only argument had every condition
  twice in its SQL**: C built the filters again for the bulk request and
  appended to the first expression. Built once, from the options.
- **A soft removal without a filter always failed**: C sent
  `INSERT IGNORE INTO SOFT_RM(id,fullpath,...` with no `SELECT`, MariaDB
  rejected it and the transaction was rolled back. Every entry now goes to
  `SOFT_RM` as in a full scan's removal (its absolute path, the removal
  callback), then the tables are emptied.
- **A soft removal by path with another condition always failed**: the
  temporary table's path column had no name, and its `HAVING fullpath is
  NULL` drew "Unknown column 'fullpath'". The column is `AS fullpath`. (A
  partial scan of a filesystem whose policies keep removed entries, such
  as Lustre HSM, takes this path.)
- **ListMgr_SoftRemove_Discard removed nothing in a POSIX build**: it
  named the entry `<fs_key>/<inode>`, never a POSIX key. It uses the key.
- **ListMgr_TagEntry left its transaction open when it failed**, so later
  writes of the session joined it; it rolls back like the other writes.
- **ListMgr_CreateTag ignored `reset`** (a TODO in C): an existing tag
  table was always an error. With `reset` it is replaced.
- **ListMgr_GetNext read the entry after a vanished one with no
  attributes**: it reused the caller's attribute set, with the mask the
  failed read left. Each entry is read with the iterator's mask.
- **A variable was limited to 511 bytes when stored, 1023 when read** (a
  1024-byte buffer), so a filesystem path longer than 511 bytes could not
  be recorded; `VARS.value` is `TEXT`: up to 65,535 bytes.
- **A comment on the last line of a file without a final newline was a
  syntax error** (flex's `#.*$` needs the newline); it runs to the end of
  the file. The cases run C on a copy of the file with the newline added
  (`fix_input`), and so does the fuzzer.
- **Configuration values were cut at 1023 bytes, silently** (1024-byte
  buffers in the scanner and the parser, and for `$VAR` values); they keep
  their length. The fuzzer checks that Rust on the input with those values
  cut is C.
- **A fileclass that names itself** (`FileClass a { definition { a } }`)
  was accepted and matched nothing (C copied its own still-empty
  definition); it is an error, "FileClass 'a' refers to itself".
- **An invalid `modeguard_config` mask** (`set_mask = "77x"`) was
  reported, then the digits read before the error applied (077); the
  default stays, as C's "not set" message says.
- **Modeguard's default `set_mask`, setgid, was applied to files**
  (1.4.2). It is meant for directories, but a policy on files that only
  cleared bits (`clear_mask = "0002"`) made them setgid, and gave those
  without it the status `invalid`. The default is for directories only; a
  `set_mask` in the configuration applies to every type, as in C. The
  cases (stages 5b and 6d) run C with a `set_mask` of 0, on files.
- **A fileclass named twice as a target of one rule** was accepted (only
  the other rules were checked); it is an error, as for two rules.
- **A second status manager without attributes** (two `basic` policies,
  say) could not be loaded: C grew its attribute array with
  `realloc(ptr, 0)`, which frees it and returns NULL. Found by the fuzzer.
- **Fileclass and rule names longer than 127 bytes** were stored cut to
  127 but compared in full: duplicates went undetected, and such a class
  could not be named as a target. Names compare as stored.
- **`--class-info` and `--project-info` ignored `-F`** (C passed no
  options to that report). They take it now; it changes no output, since
  these groupings never read the accounting table.
- **A composite layout without components crashed the daemon** (stage
  5c). C set an empty stripe, then read component 0 anyway: in an empty
  layout its offset is the composite layout itself, so C recursed until
  the stack ran out (SIGSEGV, seen on the stand-in). The Rust code
  reports no stripe, as for a file without a layout.
- **A partial scan missed a changed layout** (stage 5c). The entries on a
  partial scan's path are read without their directory's descriptor; C
  asked their layout through it anyway (-1), failed with EBADF, logged a
  critical error, and the pipeline then kept the database's layout
  without checking its generation. The Rust code asks by path, so the
  new layout is stored. (The FID still comes through GET_FID, as in C:
  the result is the same.)
- **A changelog reader id of 16 to 31 bytes overflowed its buffer**
  (stage 5c). C checked `reader_id` against `MDT_NAME_MAX` (32) instead of
  `READER_ID_MAX` (16), and copied it past the end of its 16-byte buffer,
  into the next MDT's name, which then overwrote it (the fuzzer shows
  ids like `on_event_periodiMDT0001`). It is the error C's own message
  describes, "Client id '...' is too long (max length=16)".
- **New entries asked for random statuses** (stage 5c). For a changelog
  record about an entry not in the database, C added an uninitialised
  attribute mask's `status` and `sm_info` words to what it reads from
  the filesystem (`EntryProc_ProcessLogRec`: only `tmp.std` was set), so
  it read the statuses of whichever status managers the stack's garbage
  named. The changelog callbacks decide which statuses a record needs,
  and the Rust code reads those only. (On the stand-in the garbage named
  the alerter, which has no `get_status`: only the DEBUG log shows it.)
- **A missing project id was never read from a record** (stage 5c). C's
  test for reading a project id the database lacks was "the type is
  file *and* the type is dir", never true for a known type: the id was
  read only when the type was unknown, and the entry missed the
  fileclasses that use it. The Rust code reads it for files and
  directories, as C's comment says.
- **A scheduler list with spaces lost schedulers** (stage 6a). C split a
  policy's `schedulers` list with strtok_r and skipped only the spaces
  before each name: `"common.max_per_run , common.rate_limit"` named a
  scheduler `common.max_per_run ` that could not be loaded (an error
  with an empty message), and a name of spaces alone
  (`"common.max_per_run, ,common.rate_limit"`) ended the list there,
  silently dropping the schedulers after it. The Rust code trims each
  name and skips empty ones; the correct result is C's on the list
  written without those spaces (`cases/stage6a.toml`, and the fuzzer).
- **A scheduler that could not be loaded gave a stale error** (stage
  6a). C logs "Failed to load scheduler '...'" and returns EINVAL
  without a message of its own, so the error printed whatever an
  earlier scheduler left in the buffer: after `common.max_per_run`
  without its (optional) `max_per_run` block, "Missing configuration
  block 'max_per_run'", which is not the error. The Rust error has the
  empty message C intends (`cases/stage6a.toml`, and the fuzzer).
- **`--check-thresholds` with a `--target` ran the policy's actions**
  (stage 6b; the most serious found so far). C's targeted run honours the
  check-only flag only for a usage level (`--target-usage`) on the
  filesystem, an OST or a pool: for any other target (`all` without a
  level, a user, group, file or fileclass) it fell through to the real
  run, and the run loop never looks at the flag. Shown in the devenv:
  `lamplighter --check-thresholds=cleanup --target=all --once` executed
  `common.log` on every matching file ("2 successful actions"); with a
  purge policy it would have deleted them. In Rust a check never reaches
  an action: without a level, it says there is nothing to check
  (`scan-cases/stage6b-triggers.toml`, against C given a level, on which
  it is right).
- **"Current usage max" and `MaxUsage` were wrong** (stage 6b). For a
  filesystem trigger C kept the highest usage ever seen (`if (tmp_usage >
  last_usage)`, never reset), so after a purge brought the usage down a
  daemon went on reporting the old peak until restarted; for an OST or
  pool trigger it kept the usage of the last one checked, an OST under
  the threshold after those over it. The Rust check records the highest
  usage of the targets it checked this time (daemon case with a usage
  that drops; Lustre OST and pool cases).
- **User and group triggers on an entry percentage never fired** (stage
  6b). C read `*_threshold_cntpct` through the threshold union's count
  (the double's bits: about 4.6e18 entries), in the report's filter and
  its messages. It is a percentage of the filesystem's entries (statfs),
  as for the filesystem's trigger; the correct result is C's with the
  equivalent counts (`fix_replace`).
- **A low threshold over a user's or group's usage wrapped a counter**
  (stage 6b). With `low_threshold_*` above the usage (allowed by the
  configuration), C subtracted anyway: "18446744073709551613 files to be
  processed". Nothing is to be processed.
- **A warning lacked its newline** (stage 6b): "Duplicate arguments for
  --run and --check-thresholds ... Assuming --check-thresholds=..." had
  no final newline, and the next log line was glued to it.
- **A run on an OST could stop early, believing its target reached**
  (stage 6c). C computes a file's blocks on an OST (BlocksOnOST) with
  an unsigned subtraction of the OST's index in the file's layout from
  the file's full stripes: for a file with fewer full stripes than that
  index, it wrapped around (12297829382473033728 blocks for a 4-byte
  file striped over three OSTs), so a run targeting that OST counted the
  file as freeing more than any target and stopped, leaving the OST over
  its threshold. The OST holds none of such a file (or only its partial
  last stripe, when that falls on it). Lustre case with the file as the
  run's last candidate, so both sides act on the same entries.
- **The "could not reach the target" warning printed the wrong blocks**
  (stage 6c). For a target in blocks on the target devices (an OST or
  pool run), C's message gave the blocks done and the target's plain
  block count (0) instead: "104 blocks in target device/0 targeted". It
  gives the target devices' blocks done and targeted (Lustre cases).
- **`common.sendfile` failed, or not, as a stale errno said** (stage
  6e). C took sendfile()'s return value, the count of bytes copied, for an
  error code, and returned -errno: the action failed with whatever error
  an earlier call left ("Failed to sendfile(...): Resource temporarily
  unavailable"), or succeeded when errno happened to be 0 ("Failed to
  sendfile(...): Success"); a failed copy kept its data but got no owner,
  mode or times. It also made a single call (sendfile copies at most
  2 GiB) and asked fallocate() for 0 bytes for an empty file (EINVAL). The
  Rust copy loops until the whole file is copied. The correct result is
  C's `common.copy` (`scan-cases/stage6e-copies.toml`).
- **A compressed copy back always failed** (stage 6e). With `copyback`
  and `compress`, C flushed the zlib stream that reads the compressed
  source (gzflush on a read stream, which zlib refuses) after writing the
  data: "compression error", the action counted as failed. The stream is
  only closed (`scan-cases/stage6e-copies.toml`).
- **A backup archive overwrote a copy already in the backend** (stage
  6e). For a new entry, C's check found an existing copy where the new
  one goes and logged "ERROR: new entry ... already exists in the
  backend?! errno=0, Success", but returned -errno, 0: the archive went
  on and replaced that copy. The archive fails (EEXIST) and the copy is
  left as it was (`scan-cases-lustre/stage6e-backup.toml`).
- **Negative `archive_id`s were taken, or failed unlogged** (stage 6e).
  C's lhsm took `archive_id = -2` (its value is -ENOENT, "no archive_id")
  for no archive id and archived to archive 0, and gave other negative
  numbers back as the action's error, with no message. Every negative id
  is "Invalid archive_id '...': index expected"
  (`scan-cases-lustre/stage6e-lhsm.toml`).
- **A compressed copy was synced before its end was written** (stage
  6e, not visible in a test). C called fdatasync() on the target before
  closing the compression stream, which writes the stream's last data: a
  crash after the action could lose the end of an archived copy that was
  reported done. The stream is closed, then the target synced.
- **A status manager's attributes never reached an action's command**
  (stage 6d). C loads only the attributes of the standard placeholders
  (`{path}`, `{size}`... : params_mask) for a policy run, so a command
  naming a status manager's attribute (`{output}`, `{checksum.output}`)
  always got an empty value. The checksum policy's own command
  (`lamplighter-cksum.sh '{output}' '{path}'`) never received the
  previous checksum: without xattrs (`LAMPLIGHTER_CKSUM_XATTR=""`, or a
  filesystem without user xattrs) every check was "new cksum" and a
  corrupted file (same size and time, other contents) passed, its new
  checksum recorded. Rust reads those attributes for the run: an unchanged
  file is "cksum OK", a corrupted one fails, keeping its previous checksum
  (seen in the devenv). Cases: `act.sh` printing the values it receives,
  and the checksum script's messages (`scan-cases/stage6d-actions.toml`).
- **A policy sorted by `last_mdchange` never acted** (stage 6c). The
  configuration accepts `lru_sort_attr = last_mdchange`, but C's run
  cannot read that attribute when it checks an entry again ("Cannot
  determine if sort criteria value changed (missing attribute
  'last_mdchange'): skipping entry"), so every entry was skipped and
  counted as an error. Fixing it would make such policies start acting
  (deleting, for a purge) after the switch to Rust, so, by the
  maintainer's decision (2026-12-08), the Rust daemon refuses the run
  with a message naming the policy and the attributes to use instead.
  The correct result is C's without its run (`scan-cases/stage6c-dryrun.toml`).
- **A deletion acted on whatever the path named** (stage 6f; the
  maintainer's decision, 2026-12-08). C's `common.unlink`, `common.rmdir`
  and `common.move` act on the entry's path as the database or the last
  check had it: a file put in the place of the one the run selected
  (renamed over it), or a directory put in the place of one above it,
  was removed or moved instead (without a fresh check,
  `pre_sched_match`/`post_sched_match = cache_only`, the window is the
  whole run; with one, it is the time between the check and the action).
  The Rust actions open the entry's directory, check the entry's identity
  there (inode and filesystem key on POSIX, FID on Lustre) and remove or
  move it relative to that directory (`unlinkat`, `renameat`); another
  entry at the path is left alone, and the entry skipped and tagged
  invalid for the next scan or changelog record
  (`scan-cases/stage6f-delete.toml`, `scan-cases-lustre/stage6f-delete.toml`).
- **A failed unlink or rmdir was "command execution failed"** (stage
  6f). C's `common.unlink` and `common.rmdir` returned positive errnos,
  which the run takes for a command's exit status: "Error applying action
  on entry ...: command execution failed" for a directory not empty or a
  parent that is not a directory. The error is given
  (`scan-cases/stage6f-delete.toml`).
- **POSIX runs left the names of the entries they removed** (stage 6f).
  C's runs read the entries' names and parents in FID builds only, so in
  a POSIX build ListMgr_Remove could not remove the entry's name ("WARNING:
  missing attribute(s) to delete entry from NAMES: parent name"): each
  entry a policy removed left its row in NAMES, and removing one name of
  a hard link left both, until the next scan; and an update after a check
  left the name alone, with a warning, when the policy used the name
  ("missing attribute to update name information ... parent_id is not
  set", in many runs). The Rust run reads them, removes and updates the
  names; an alert's attributes then list the entry's parent in POSIX
  builds too (stage 6c to 6f cases: a `[fix_all]` table, and the 6f
  cases' corrections).
- **The checks of outstanding actions ran at every trigger pass** (stage
  6g). C's trigger loop never moved the time of its last check
  (`last_action_check`), so once the first `check_actions_interval` was
  over it checked the policy's outstanding actions (every entry in its
  `status_current`, read again from the filesystem) at every pass of the
  triggers, every second with a one-second trigger. The Rust loop checks
  once per interval (`scan-cases-lustre/stage6g-daemon.toml`).
- **A reload did not shorten the wait between trigger passes** (stage
  6g). C's `policy_run_cfg_reload` updates the triggers' check intervals
  but its call to `policy_module_update_check_interval` is commented out
  (a FIXME): the daemon went on waiting the old GCD of the intervals, so
  an interval cut from an hour to a second still waited out the hour.
  The Rust reload updates the wait of every running policy
  (`scan-cases/stage6g-daemon.toml`).

- **`--alter-db` added two missing columns in the wrong order** (stage
  7, the schema). ListMgr_Init remembered the column after which to add
  the next one before adding it, so two consecutive missing columns came
  in reverse order (the second before the first), and a later check found
  the table's layout different from the schema. The Rust code adds each
  after the one just added (`cases/stage6i-schema.toml`).
- **`--alter-db` said it set a new default in place of NULL, and did
  not** (stage 7). When a column's default changed, C logged the update
  of its NULL values to the new default but never ran it. The Rust code
  runs it (`cases/stage6i-schema.toml`).
- **`lamplighter-diff --apply=fs` removed whatever the path named**
  (stage 7). An entry the database does not know was unlinked by its
  path, whatever file had taken that name since the scan. The Rust code
  removes only the entry the scan saw, its identity checked in its
  directory, as the policies' deletions do (`scan-cases/stage7-diff.toml`).
- **`lamplighter-diff --from-backend` removed the entry it failed to
  bring back** (stage 7). C's recovery from a backend was never written
  (it always fails), and its cleanup then unlinked whatever was at the
  entry's path. The Rust code reports the failure and removes nothing
  (`scan-cases-lustre/stage7-diff.toml`).
- **A link recovered from a backup was stored empty in the database**
  (stage 7, `lamplighter-undelete`). backup_recover set the entry's link
  content from a variable `recov_symlink` never filled, and a later scan
  kept it so. The Rust code stores the link's content
  (`scan-cases-lustre/stage7-undelete.toml`).
- **A recovered directory that existed already, or a recovered striped
  file, got mode 0** (stage 7). backup_recover set those entries' mode
  from an uninitialized variable (0). The Rust code sets the entry's mode
  (the database's, else the backup copy's).
- **`lamplighter-rebind` lost the text values it was given** (stage 7).
  set_attr_value_from_strings kept a pointer to its own stack buffer, so
  `backup.backend_path=...` (or any text attribute) reached the status
  manager empty; the backup rebind then failed (moving `''` in the
  backend), printed "ERROR: unexpected status", and exited 0. The Rust
  code keeps the value, and a failed rebind is an error
  (`scan-cases-lustre/stage7-undelete.toml`).
- **lhsm's undelete wrote a UUID xattr of 36 bytes whatever the UUID's
  length** (stage 7): past the end of a shorter one. The Rust code writes
  the UUID's own bytes, at most 36.

## Stage 5b: undefined behaviour in the C code

- **Commands in the configuration** (`completion_command`, and the
  policies' `pre_run_command`, `post_run_command`, `rebind_cmd`):
  GetCommandParam passes an uninitialised `GError *` to
  `g_shell_parse_argv`, which requires NULL. When the stack holds
  garbage there, GLib refuses to parse (a GLib-CRITICAL assertion), and
  C reports "Cannot parse '...': (null)" for a valid command; otherwise it
  works. The Rust code parses the command. The configuration cases keep
  only an empty command, which C never parses; in the daemon, the stack
  happens to let C parse it, run after run, and the scan cases run
  completion commands.
- **A termination signal during a retried database operation**: C's
  callers then return `DB_RBH_SIG_SHUTDOWN`. In Rust the transaction
  steps (the pipeline's writes) do; the other callers return the
  operation's own error. Like the retries themselves, not tested: the
  cases cannot provoke a retryable error.
- **Status manager placeholders with no entry** (`{<policy>.status}`
  and the like in `completion_command`): C looks the value up in a NULL
  attribute set and crashes. Rust substitutes an empty value. Not tested.
- **A log file that cannot be opened again** at the check of the file
  names (its directory removed): C's `f_log` becomes NULL, then
  `fstat(fileno(NULL))` or, at the next check, `fclose(NULL)` crashes.
  The Rust code logs to stderr, as C does for a stream with no file, and
  tries again at the next check. Not tested.
- **The fake UNLINK of a rename's target had garbage flags** (stage 5c):
  `insert_flags` was never initialised before `create_fake_unlink_record`
  ORed into it, so random queue flags went with the record (how it is
  freed, whether it may be merged). Rust starts from none. Not testable:
  the stack decides.
- **`rm_record` recursed without end** (stage 5c): when the soft-removal
  filters say "remove from the database" (`PROC_ACT_RM_ALL`), C called
  `rm_record` again, which asked the filters again, until the stack ran
  out. It needs a policy that manages deleted entries (lhsm, backup), a
  last UNLINK that no changelog callback decides, and attributes to read
  for it: with lhsm, its callback decides every last unlink (even one
  outside its policies' scope, matched tolerantly without the type), so
  no case reaches it. The Rust code removes the entry.
- **A record of an unknown type was leaked** (stage 5c): C returned
  `EINVAL` without freeing it. Rust drops it. The stand-in cannot make
  one.
- **The LU-1331 message raced** (stage 5c, seen on the test node): C's
  reader threads (one per MDT) share `cl_reader_config` and check and
  set its `mds_has_lu543`/`mds_has_lu1331` flags without a lock, so when
  the first renames reach two MDTs' readers at once, both log "LU-1331 is
  fixed in this version of Lustre." The Rust flags are behind a lock: the
  line is logged once.
- **A reload reported changelog options the file had not changed**
  (stage 5d): cl_reader_reload_cfg compared the file's `mds_has_lu543`
  and `mds_has_lu1331` with the running values, which the readers set to
  true on the first records that show the fixes (a rename in one
  record): every reload after that logged both as "changed in config
  file, but cannot be modified dynamically". The Rust reload compares the
  file with its previous values. Tested (`stage5d-daemon.toml`).
- **The daemon's stop did not wait for the scan threads** (stage 5d):
  Robinhood_StopScanModule waits on the "scan finished" flag, meant for
  one-shot mode, which the scan threads also set whenever all of them
  are idle and nothing resets: in daemon mode, after the first such
  moment, a SIGTERM no longer waited for the threads' current
  directories before the pipeline was ended. The Rust stop waits until
  the threads are idle (they see the request between two entries). Not
  compared (timing).
- **A SIGTERM in one-shot `--readlog` joined the readers twice** (stage
  5d): the signal thread's cl_reader_terminate and the main thread's
  cl_reader_wait both pthread_join the same threads (undefined
  behaviour). The Rust readers hand themselves back once, and whichever
  thread ends the reading acknowledges the records once.
- **`cl_reader_start` kept its database connection** when a changelog
  could not be opened (stage 5c). The Rust reader closes it.
- **The lock taken twice by log_cfg_reload** (already noted for step 1):
  the second write lock fails, and the reload leaves the log's lock held
  until the signal thread's next line; other threads that log wait for
  it. The Rust streams have one lock, taken per line.

## Stage 3L: the Lustre build, without a Lustre filesystem

**Decided 2026-12-01 (maintainer):** prove the Lustre parts against the C
Lustre build now, with a stand-in for what needs a mounted Lustre, and run
them on a real Lustre system when one is available (before stage 5, the
changelog reader, which cannot be tested without one).

The Lustre flavour of the side-by-side tests (`rust/difftest/run.sh`,
`cases-lustre/`) runs in the same workbench container:
- `build_lustre.sh` builds Lustre 2.17.0's user space (liblustreapi and
  its headers, no kernel modules) from Whamcloud's source RPM into a
  private root; Whamcloud publishes no EL9 binaries for aarch64.
- `build_reference.sh v1.0.0 lustre` builds the C reference against it,
  with Lustre/HSM, FIDs and changelogs, as a site's Lustre build.
- `setup_lustre.sh` makes the Lustre test database: the C list manager
  creates the schema, the POSIX test entries are copied in with FIDs as
  ids, stripe layouts, OST pools and project ids are generated; and eight
  copies of the schema with a stripe-table defect each.
- `c/fakelustre.c`, preloaded on both sides, reports the test tree as a
  Lustre mount and answers `llapi_path2fid`, `llapi_fd2fid` and
  `llapi_fid2path` from inode numbers. Everything else is the real
  liblustreapi, the real libc and the real database.

What this proves: the Rust Lustre build does exactly what the C one does
with the same answers from Lustre (output, messages, exit codes, SQL).
What it does not: that those answers are a real Lustre's. That is the part
a real system will test: FIDs and paths of real files, fid2path on hard
links and removed entries, `llapi` error messages, project ids.

## Stage 3: undefined behaviour in the C code

- **`-printf` time directives without braces** (`%TY`, `%Ac`, `%RCs`)
  before any braced one: `prepare_printf_format()` never initialises its
  chunk structure, so C uses an uninitialised strftime format and prints
  stack garbage (`%Y`, stray bytes, even an error message). The Rust code
  starts with no strftime format, as the code intends: `%TY` prints the
  year.
- **Invalid `-printf` formats** (`%Q`, `abc%`, `\q`, an unknown
  `%Rm{...}` name): C prints the same error message, then crashes
  (SIGSEGV) freeing that uninitialised pointer. The Rust code exits with
  EINVAL (22), as the code intends.
- **`%TE`, `%TO` and similar after a braced time directive** make glibc
  read arguments that were never passed (a `double` for `%E`). Not
  compared.
- **FID arguments** in a POSIX build: C builds the children's paths from
  a NULL parent path and crashes. The Rust code prints `(null)` for that
  path, as `printf("%s", NULL)` would.

None of these is in the comparison cases (`cases/stage3.toml` lists
them).

## Stage 2a: undefined behaviour in the C code

Making the Rust loader identical means pinning down what the C code does
where its behaviour is undefined. Where the reference build shows one
stable result, the Rust code reproduces it; where it cannot be
reproduced, the Rust code does what the C code intends, and the case is
listed here:
- **Status manager attributes in conditions** (`last_check > 1d`): C reads
  the condition's flags past the end of `criteria_descr[]`. The reference
  build reads 0, and the Rust code uses 0.
- **Unknown user or group names with `uid_gid_as_numbers`**: C does not
  check getpwnam_r's "not found" result and uses an uninitialised uid or
  gid (whatever was on the stack). The Rust code fails, as C intends:
  `couldn't resolve uid for user '...'`. There is no comparison case for it,
  and the fuzzer counts such mutants as this known divergence.
  **Decided 2026-11-30 (maintainer): fail closed.** A rule must never act
  on an unidentified user's files, so loading the configuration stops; this
  holds for policy scopes, fileclasses and rules alike.
  **Decided 2026-11-30 (maintainer), for stage 2b on: read-only tools
  warn.** The loader takes a strict or lenient mode, chosen by each tool
  in code, never by configuration. Tools that never act on files
  (`lux-du`, `lux-find`, `lux-report`) load leniently: the
  condition is marked unresolved (never given a guessed id), a warning on
  stderr names the user or group and the rule or fileclass it disables,
  and the tool stops with a clear error only if it ever has to evaluate
  that condition. The daemon and everything that runs policy actions stay
  strict, with no way to change that.
- **A fileclass named in a `Filesets` section before its own block** (`Filesets { FileClass a { definition { b } } FileClass b { ... } }`):
  C has already allocated b's slot without initialising it, and compares
  its name with memory left by malloc. The reference build never matches,
  so the Rust code reports `FileClass 'b' is undefined`, as for any name
  not defined yet.
- **Buffer overflows on hostile input** (a module name prefix of 128 bytes
  or more in `<module>.<action>`; a `tree`/`path` condition whose `?`
  wildcards grow it past 1023 or 4095 bytes): C overwrites its stack. The
  Rust code handles them as ordinary values.

